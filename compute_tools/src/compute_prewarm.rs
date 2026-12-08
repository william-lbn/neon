use crate::compute::ComputeNode;
use anyhow::{Context, Result, bail};
use async_compression::tokio::bufread::ZstdEncoder;
use compute_api::dsg_control::{DsgOperationKey, prewarm_provider_operation_digest};
use compute_api::responses::LfcOffloadState;
use compute_api::responses::LfcPrewarmState;
use http::StatusCode;
use reqwest::Client;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tokio::{io::AsyncReadExt, select, spawn};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use uuid::Uuid;

mod budget;
mod managed;
mod metadata;
mod provider;
mod task;

pub(crate) use managed::{ManagedPrewarm, State as ManagedPrewarmState};
pub(crate) use provider::{ProviderCredentials, ScopedPageServiceEndpoint};

pub(crate) enum ManagedPrewarmStart {
    Accepted(ManagedPrewarmState),
    Stale,
    Busy,
}

#[cfg(test)]
mod lifecycle_tests;

/// A pair of url and a token to query endpoint storage for LFC prewarm-related tasks
struct EndpointStoragePair {
    url: String,
    token: String,
    managed: Option<budget::Identity>,
}

const KEY: &str = "lfc_state";
const LFC_CONTROL_TIMEOUT: Duration = Duration::from_secs(5);

enum OriginalPrewarmProof {
    Reservation(task::Ticket),
    Task(task::Ticket),
}

struct OriginalPrewarmWitness {
    proof: OriginalPrewarmProof,
    connection: tokio_postgres::Config,
}

#[derive(Clone)]
enum PendingPrewarmExit {
    Reservation,
    Ticket {
        witness: Arc<OriginalPrewarmWitness>,
        last_observation: Option<Instant>,
        observing: bool,
    },
}

#[derive(Clone, Default)]
pub(crate) struct OriginalPrewarmExit(Option<PendingPrewarmExit>);

impl std::fmt::Debug for OriginalPrewarmExit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match &self.0 {
            None => "NoPendingPrewarmExit",
            Some(PendingPrewarmExit::Reservation) => "PendingPrewarmReservation",
            Some(PendingPrewarmExit::Ticket { .. }) => "PendingPrewarmTicket",
        })
    }
}

impl OriginalPrewarmExit {
    pub(crate) fn unconfirmed_reservation() -> Self {
        Self(Some(PendingPrewarmExit::Reservation))
    }

    fn with_witness(witness: Arc<OriginalPrewarmWitness>) -> Self {
        Self(Some(PendingPrewarmExit::Ticket {
            witness,
            last_observation: None,
            observing: false,
        }))
    }

    pub(crate) fn is_unconfirmed(&self) -> bool {
        self.0.is_some()
    }

    fn begin_observation(&mut self, now: Instant) -> Option<Arc<OriginalPrewarmWitness>> {
        let Some(PendingPrewarmExit::Ticket {
            witness,
            last_observation,
            observing,
        }) = &mut self.0
        else {
            return None;
        };
        if *observing
            || last_observation.is_some_and(|last| {
                now.saturating_duration_since(last) < LFC_CONTROL_TIMEOUT
            })
        {
            return None;
        }
        *last_observation = Some(now);
        *observing = true;
        Some(witness.clone())
    }

    fn finish_observation(&mut self, owner: &Arc<OriginalPrewarmWitness>, quiescent: bool) -> bool {
        let Some(PendingPrewarmExit::Ticket { witness, observing, .. }) = &mut self.0 else {
            return false;
        };
        if !*observing || !Arc::ptr_eq(owner, witness) {
            return false;
        }
        if quiescent {
            self.0 = None;
        } else {
            *observing = false;
        }
        quiescent
    }
}

async fn observe_original_prewarm_exit(witness: &OriginalPrewarmWitness) -> Result<()> {
    let mut config = witness.connection.clone();
    config.application_name("compute_ctl:lfc_prewarm_observe");
    let (client, connection) = tokio::time::timeout(
        LFC_CONTROL_TIMEOUT,
        config.connect(tokio_postgres::NoTls),
    )
    .await
    .context("waiting to open the original LFC observation connection")?
    .context("opening the original LFC observation connection")?;
    let driver = spawn(connection);
    let outcome = async {
        match &witness.proof {
            OriginalPrewarmProof::Reservation(guard) => {
                let row = tokio::time::timeout(
                    LFC_CONTROL_TIMEOUT,
                    client.query_one(
                        "SELECT neon.observe_prewarm_reservation_exit($1)",
                        &[&guard.as_str()],
                    ),
                )
                .await
                .context("waiting for the original LFC reservation Backend")??;
                anyhow::ensure!(row.try_get::<_, bool>(0)?, "original LFC Backend remains active");
                Ok(())
            }
            OriginalPrewarmProof::Task(ticket) => {
                let row = tokio::time::timeout(
                    LFC_CONTROL_TIMEOUT,
                    client.query_one(
                        "SELECT neon.get_prewarm_task($1)::text",
                        &[&ticket.as_str()],
                    ),
                )
                .await
                .context("waiting for original LFC exit evidence")?
                .context("reading original LFC exit evidence")?;
                task::Receipt::parse(row.try_get::<_, &str>(0)?, ticket)?.require_quiescent()
            }
        }
    }
    .await;
    finish_lfc_query(client, driver, outcome).await
}

async fn get_original_reservation_guard(client: &tokio_postgres::Client) -> Result<Option<task::Ticket>> {
    match tokio::time::timeout(
        LFC_CONTROL_TIMEOUT,
        client.query_one("SELECT neon.get_prewarm_reservation_guard()", &[]),
    )
    .await
    .context("waiting for the original LFC reservation guard")?
    {
        Ok(row) => Ok(Some(task::Ticket::parse(row.try_get(0)?)?)),
        Err(error) if error.code() == Some(&tokio_postgres::error::SqlState::UNDEFINED_FUNCTION) => {
            Ok(None)
        }
        Err(error) => Err(error).context("reading the original LFC reservation guard"),
    }
}

// 只撤销尚未开始资源的原预约；已运行/未知任务由原管理器收尾。
async fn abandon_original_prewarm(
    client: &tokio_postgres::Client,
    ticket: &task::Ticket,
) -> Result<task::Receipt> {
    let row = tokio::time::timeout(
        LFC_CONTROL_TIMEOUT,
        client.query_one(
            "SELECT neon.abandon_prewarm_task($1)::text",
            &[&ticket.as_str()],
        ),
    )
    .await
    .context("waiting for original LFC task exit observation")?
    .context("reading original LFC task exit observation")?;
    task::Receipt::parse(row.try_get::<_, &str>(0)?, ticket)
}

async fn read_original_page_responses(
    client: &tokio_postgres::Client,
    ticket: &task::Ticket,
    total: u32,
) -> Result<Option<u32>> {
    let result = tokio::time::timeout(
        LFC_CONTROL_TIMEOUT,
        client.query_one(
            "SELECT neon.get_prewarm_task_readback($1)::text",
            &[&ticket.as_str()],
        ),
    )
    .await
    .context("waiting for original LFC page responses")?;
    match result {
        Ok(row) => task::parse_page_responses(row.try_get::<_, &str>(0)?, ticket, total),
        // A mixed-version Compute may run with a pre-1.22 Neon extension.
        Err(error)
            if error.code() == Some(&tokio_postgres::error::SqlState::UNDEFINED_FUNCTION) =>
        {
            Ok(None)
        }
        Err(error) => Err(error).context("reading original LFC page responses"),
    }
}

async fn finish_lfc_connection(
    mut driver: JoinHandle<std::result::Result<(), tokio_postgres::Error>>,
    close_timeout: Duration,
) -> Result<()> {
    match tokio::time::timeout(close_timeout, &mut driver).await {
        Ok(outcome) => outcome
            .context("joining original LFC connection driver")?
            .context("closing original LFC connection"),
        Err(_) => {
            driver.abort();
            let _ = driver.await;
            bail!("original LFC connection did not close before its deadline");
        }
    }
}

async fn finish_lfc_query<T>(
    client: tokio_postgres::Client,
    driver: JoinHandle<std::result::Result<(), tokio_postgres::Error>>,
    outcome: Result<T>,
) -> Result<T> {
    drop(client);
    let close = finish_lfc_connection(driver, LFC_CONTROL_TIMEOUT).await;
    match (outcome, close) {
        (outcome, Ok(())) => outcome,
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(close_error)) => Err(error.context(format!("{close_error:#}"))),
    }
}

pub(crate) fn lfc_task_in_flight(state: &crate::compute::ComputeState) -> bool {
    matches!(state.lfc_prewarm_state, LfcPrewarmState::Prewarming)
        || matches!(state.lfc_offload_state, LfcOffloadState::Offloading)
}

impl EndpointStoragePair {
    /// endpoint_id is set to None while prewarming from other endpoint, see compute_promote.rs
    /// If not None, takes precedence over pspec.spec.endpoint_id
    fn from_spec_and_endpoint(
        pspec: &crate::compute::ParsedSpec,
        endpoint_id: Option<String>,
    ) -> Result<Self> {
        let endpoint_id = endpoint_id.as_ref().or(pspec.spec.endpoint_id.as_ref());
        let Some(ref endpoint_id) = endpoint_id else {
            bail!("pspec.endpoint_id missing, other endpoint_id not provided")
        };
        let Some(ref base_uri) = pspec.endpoint_storage_addr else {
            bail!("pspec.endpoint_storage_addr missing")
        };
        let tenant_id = pspec.tenant_id;
        let timeline_id = pspec.timeline_id;

        let url = format!("http://{base_uri}/{tenant_id}/{timeline_id}/{endpoint_id}/{KEY}");
        let Some(ref token) = pspec.endpoint_storage_token else {
            bail!("pspec.endpoint_storage_token missing")
        };
        let token = token.clone();
        let managed = pspec.spec.dynamic_shared_buffers.as_ref().map(|original| budget::Identity {
            vm_uid: original.vm_uid.clone(),
            compute_id: original.compute_instance_id.clone(),
        });
        Ok(EndpointStoragePair { url, token, managed })
    }
}

// 同一状态锁内冻结数据来源与取消令牌。配置替换只能取消原任务，不能
// 让尚未调度的 future 从新 spec 借 endpoint、tenant/timeline 或存储凭据。
fn begin_original_prewarm(
    state: &mut crate::compute::ComputeState,
    from_endpoint: Option<String>,
) -> Result<Option<(EndpointStoragePair, CancellationToken)>> {
    if lfc_task_in_flight(state) || state.promotion_blocks_cache_tasks() {
        return Ok(None);
    }
    anyhow::ensure!(
        state.status == compute_api::responses::ComputeStatus::Running,
        "compute is not running for LFC prewarm"
    );
    anyhow::ensure!(
        !state.lfc_prewarm_exit.is_unconfirmed(),
        "original LFC prewarm task exit remains unconfirmed"
    );
    let spec = state
        .pspec
        .as_ref()
        .context("original compute spec is missing")?;
    let source = match EndpointStoragePair::from_spec_and_endpoint(spec, from_endpoint) {
        Ok(source) => source,
        Err(error) => {
            // 保持原自动预热失败后不覆盖 endpoint 清单的行为。
            state.lfc_prewarm_state = LfcPrewarmState::Failed {
                error: format!("{error:#}"),
            };
            return Err(error);
        }
    };
    let token = CancellationToken::new();
    state.lfc_prewarm_state = LfcPrewarmState::Prewarming;
    state.lfc_prewarm_token = token.clone();
    Ok(Some((source, token)))
}

// 原 spec 取消与终态发布共用同一 Compute 状态锁。检查后再单独加锁发布
// 会留下窗口，把旧配置的成功误归给新配置。只归一化已确认退出的成功/跳过；
// Failed 可能含原 Worker 退出未知，绝不能因发过取消而改成 Cancelled。
fn finish_original_prewarm(state: &mut crate::compute::ComputeState, result: LfcPrewarmState) {
    state.lfc_prewarm_state = if state.lfc_prewarm_token.is_cancelled()
        && matches!(
            result,
            LfcPrewarmState::Completed { .. } | LfcPrewarmState::Skipped
        ) {
        LfcPrewarmState::Cancelled
    } else {
        result
    };
}

#[derive(PartialEq)]
enum OffloadRequest {
    Manual,
    Periodic,
}

fn begin_original_offload(
    state: &mut crate::compute::ComputeState,
    request: OffloadRequest,
) -> Result<Option<(EndpointStoragePair, CancellationToken)>> {
    if lfc_task_in_flight(state) || state.promotion_blocks_cache_tasks() {
        return Ok(None);
    }
    let running = state.status == compute_api::responses::ComputeStatus::Running;
    if request == OffloadRequest::Periodic
        && (!running
            || state.lfc_prewarm_exit.is_unconfirmed()
            || !matches!(
                state.lfc_prewarm_state,
                LfcPrewarmState::NotPrewarmed
                    | LfcPrewarmState::Completed { .. }
                    | LfcPrewarmState::Skipped
            ))
    {
        return Ok(None);
    }
    anyhow::ensure!(running, "compute is not running for LFC offload");
    anyhow::ensure!(
        !state.lfc_prewarm_exit.is_unconfirmed(),
        "original LFC prewarm task exit remains unconfirmed"
    );
    let spec = state.pspec.as_ref().context("original compute spec is missing")?;
    let source = EndpointStoragePair::from_spec_and_endpoint(spec, None)?;
    let token = CancellationToken::new();
    state.lfc_offload_token = token.clone();
    state.lfc_offload_state = LfcOffloadState::Offloading;
    Ok(Some((source, token)))
}

impl ComputeNode {
    pub fn lfc_prewarm_state(self: &Arc<Self>) -> LfcPrewarmState {
        self.schedule_original_prewarm_observation();
        self.state.lock().unwrap().lfc_prewarm_state.clone()
    }

    pub fn lfc_offload_state(&self) -> LfcOffloadState {
        self.state.lock().unwrap().lfc_offload_state.clone()
    }

    /// Returns false if another LFC operation is in flight.
    /// Has a failpoint "compute-prewarm"
    pub fn prewarm_lfc(self: &Arc<Self>, from_endpoint: Option<String>) -> Result<bool> {
        self.schedule_original_prewarm_observation();
        let (source, token, connection_config) = {
            let mut state = self.state.lock().unwrap();
            let Some((source, token)) = begin_original_prewarm(&mut state, from_endpoint)? else {
                return Ok(false);
            };
            // Capture the original connection configuration before the task is scheduled.
            let connection_config = self.get_tokio_conn_conf(Some("compute_ctl:lfc_prewarm"));
            (source, token, connection_config)
        };
        self.spawn_original_prewarm(source, token, connection_config, None, None);
        Ok(true)
    }

    pub(crate) fn managed_prewarm_origin(&self) -> Uuid {
        self.state.lock().unwrap().lfc_prewarm_origin
    }

    pub(crate) fn start_managed_prewarm(
        self: &Arc<Self>,
        origin: Uuid,
        key: DsgOperationKey,
        provider: Option<ProviderCredentials>,
    ) -> Result<ManagedPrewarmStart> {
        self.schedule_original_prewarm_observation();
        let (source, token, connection_config) = {
            let mut state = self.state.lock().unwrap();
            if state.lfc_prewarm_origin != origin {
                return Ok(ManagedPrewarmStart::Stale);
            }
            if let Some(provider) = &provider {
                let spec = state.pspec.as_ref().context("original prewarm compute scope unavailable")?;
                let storage = &spec.pageserver_conninfo;
                let mut shards: Vec<_> = storage.shards.keys().copied().collect();
                shards.sort_unstable();
                let digest = prewarm_provider_operation_digest(
                    &key, origin.as_bytes(), spec.tenant_id, spec.timeline_id,
                    storage.shard_count, storage.stripe_size, &shards,
                )?;
                anyhow::ensure!(provider.matches(&digest, shards.len()), "original prewarm authorization differs from current plan");
            }
            let revision = managed::Revision(key.issuer_epoch.get(), key.revision.get());
            let provider_scoped = provider.is_some();
            match state.lfc_managed_prewarm.admit(revision, &key, provider_scoped) {
                managed::Admission::Replay(result) => return Ok(ManagedPrewarmStart::Accepted(result)),
                managed::Admission::Stale => return Ok(ManagedPrewarmStart::Stale),
                managed::Admission::Busy => return Ok(ManagedPrewarmStart::Busy),
                managed::Admission::New => {}
            }
            // The initial operation may consume only this endpoint's own metadata.
            let Some((source, token)) = begin_original_prewarm(&mut state, None)? else {
                return Ok(ManagedPrewarmStart::Busy);
            };
            let connection = self.get_tokio_conn_conf(Some("compute_ctl:lfc_prewarm"));
            state.lfc_managed_prewarm.begin(revision, key.clone(), provider_scoped);
            (source, token, connection)
        };
        self.spawn_original_prewarm(source, token, connection_config, Some(key), provider);
        Ok(ManagedPrewarmStart::Accepted(ManagedPrewarmState::Admitted))
    }

    pub(crate) fn observe_managed_prewarm(
        self: &Arc<Self>,
        origin: Uuid,
        key: &DsgOperationKey,
        cancel: bool,
    ) -> ManagedPrewarmState {
        let result = {
            let mut state = self.state.lock().unwrap();
            if state.lfc_prewarm_origin != origin || !state.lfc_managed_prewarm.tracks(key) {
                return ManagedPrewarmState::Unknown;
            }
            if cancel && state.lfc_managed_prewarm.request_stop(key) {
                state.lfc_prewarm_token.cancel();
            }
            state.lfc_managed_prewarm.state(key)
        };
        self.schedule_original_prewarm_observation();
        result
    }

    fn spawn_original_prewarm(
        self: &Arc<Self>,
        source: EndpointStoragePair,
        token: CancellationToken,
        connection_config: tokio_postgres::Config,
        managed: Option<DsgOperationKey>,
        provider: Option<ProviderCredentials>,
    ) {
        crate::metrics::LFC_PREWARMS.inc();

        let this = self.clone();
        spawn(async move {
            // Suspension cannot overtake admitted managed I/O. An explicit keyed cancel
            // can still run without this lock while suspension is waiting for local exit.
            let _lifecycle = if managed.is_some() {
                let lifecycle = this.dsg_suspension.read().await;
                if *lifecycle {
                    token.cancel();
                }
                Some(lifecycle)
            } else {
                None
            };
            let mut exit = OriginalPrewarmExit::default();
            let prewarm_state = match this.prewarm_impl(source, token, connection_config, &mut exit, managed.as_ref(), provider.as_ref()).await
            {
                Ok(state) => state,
                Err(err) => {
                    crate::metrics::LFC_PREWARM_ERRORS.inc();
                    error!(%err, "could not prewarm LFC");
                    let error = format!("{err:#}");
                    LfcPrewarmState::Failed { error }
                }
            };

            {
                let mut state = this.state.lock().unwrap();
                if let Some(key) = &managed {
                    state.lfc_managed_prewarm.worker_finished(key, !exit.is_unconfirmed());
                }
                state.lfc_prewarm_exit = exit;
                finish_original_prewarm(&mut state, prewarm_state);
            }
            this.schedule_original_prewarm_observation();
        });
    }

    pub(crate) fn schedule_original_prewarm_observation(self: &Arc<Self>) {
        let witness = self.state.lock().unwrap().lfc_prewarm_exit.begin_observation(Instant::now());
        let Some(witness) = witness else { return };
        let this = self.clone();
        spawn(async move {
            let quiescent = observe_original_prewarm_exit(&witness).await.is_ok();
            let mut state = this.state.lock().unwrap();
            let reconciled = state.lfc_prewarm_exit.finish_observation(&witness, quiescent);
            if reconciled {
                state.lfc_managed_prewarm.confirm_observed_exit();
                info!("confirmed exit of the original LFC prewarm task");
            }
        });
    }

    /// Request LFC state from endpoint storage and load corresponding pages into Postgres.
    async fn prewarm_impl(
        &self,
        source: EndpointStoragePair,
        token: CancellationToken,
        connection_config: tokio_postgres::Config,
        exit: &mut OriginalPrewarmExit,
        managed: Option<&DsgOperationKey>,
        provider: Option<&ProviderCredentials>,
    ) -> Result<LfcPrewarmState> {
        #[cfg(feature = "testing")]
        fail::fail_point!("compute-prewarm", |_| bail!("compute-prewarm failpoint"));

        // Optional prewarm uses the original compute connection and its own driver.
        let (client, connection) = select! {
            biased;
            _ = token.cancelled() => return Ok(LfcPrewarmState::Cancelled),
            connection = connection_config.connect(tokio_postgres::NoTls) => connection,
        }
        .context("connecting to postgres for original LFC prewarm")?;
        let driver = spawn(connection);
        let outcome = async {
            let policy = select! {
                _ = token.cancelled() => return Ok(LfcPrewarmState::Cancelled),
                read = tokio::time::timeout(LFC_CONTROL_TIMEOUT, budget::read(&client, source.managed.as_ref(), false)) => read??,
            };
            if matches!(policy, budget::Policy::Disabled) { return Ok(LfcPrewarmState::Skipped) }
            if let Some(key) = managed {
                let expected = key.instance.pg_boot_id.get();
                anyhow::ensure!(
                    matches!(policy, budget::Policy::Managed { pg_boot_id, .. } if pg_boot_id == expected),
                    "managed prewarm does not match the original PostgreSQL boot"
                );
                self.state.lock().unwrap().lfc_managed_prewarm.worker_started(key);
            }
            let operation = Self::prewarm_with_client(&client, source, token.clone(), connection_config, exit, policy, managed, provider);
            budget::run(policy, &token, operation).await
        }.await;
        finish_lfc_query(client, driver, outcome).await
    }

    async fn prewarm_with_client(
        client: &tokio_postgres::Client,
        source: EndpointStoragePair,
        token: CancellationToken,
        connection_config: tokio_postgres::Config,
        exit: &mut OriginalPrewarmExit,
        policy: budget::Policy,
        managed: Option<&DsgOperationKey>,
        provider: Option<&ProviderCredentials>,
    ) -> Result<LfcPrewarmState> {
        let EndpointStoragePair {
            url,
            token: storage_token,
            ..
        } = source;

        // 先从原维护连接读取原生格式/启动缓存包络，不能让未限额清单先进入
        // Compute内存。旧扩展没有该统计时只跳过可选预热，不试探无限旧路径。
        // 后续使用同一PG连接；原SQL仍负责格式、容量和合法页面读取的校验。
        let rows = select! {
            _ = token.cancelled() => return Ok(LfcPrewarmState::Cancelled),
            rows = client.query(
                "SELECT lfc_value FROM neon.neon_get_lfc_stats() AS stats(lfc_key text, lfc_value bigint) WHERE lfc_key = 'file_cache_prewarm_state_max_bytes'",
                &[],
            ) => rows,
        }
        .context("reading native LFC metadata bound")?;
        let raw_limit = match rows.as_slice() {
            [] => None,
            [row] => row
                .try_get::<_, Option<i64>>(0)
                .context("reading native LFC metadata limit")?,
            _ => bail!("duplicate native LFC metadata bound"),
        };
        let Some(limit) = metadata::Limit::from_native(raw_limit)? else {
            info!("skipping optional LFC prewarm: native metadata bound unavailable or disabled");
            return Ok(LfcPrewarmState::Skipped);
        };

        let limit = match policy {
            budget::Policy::Managed {limit: original, ..} => limit.intersect(original),
            budget::Policy::Legacy => limit,
            budget::Policy::Disabled => return Ok(LfcPrewarmState::Skipped),
        };

        // 原生二进制与本数据库目录分别确认。旧 Reader 目录没有新 SQL 时
        // 跳过可选预热，不退回无原任务身份的全局统计路径。
        let protocols = select! {
            _ = token.cancelled() => return Ok(LfcPrewarmState::Cancelled),
            rows = client.query(
                "SELECT lfc_value FROM neon.neon_get_lfc_stats() AS stats(lfc_key text, lfc_value bigint) \
                 WHERE lfc_key = 'file_cache_prewarm_task_protocol' \
                 AND pg_catalog.to_regprocedure('neon.begin_prewarm_task()') IS NOT NULL \
                 AND pg_catalog.to_regprocedure('neon.prewarm_local_cache_task(bytea,text,integer)') IS NOT NULL \
                 AND pg_catalog.to_regprocedure('neon.get_prewarm_task(text)') IS NOT NULL \
                 AND pg_catalog.to_regprocedure('neon.abandon_prewarm_task(text)') IS NOT NULL",
                &[],
            ) => rows,
        }
        .context("reading original native LFC task protocol")?;
        match protocols.as_slice() {
            [row] if row.try_get::<_, Option<i64>>(0)? == Some(2) => {}
            [] => {
                info!("skipping optional LFC prewarm: original native task protocol unavailable");
                return Ok(LfcPrewarmState::Skipped);
            }
            [row]
                if row
                    .try_get::<_, Option<i64>>(0)?
                    .is_none_or(|value| value == 0) =>
            {
                return Ok(LfcPrewarmState::Skipped);
            }
            _ => bail!("invalid or duplicate native LFC task protocol"),
        }

        info!(%url, "requesting LFC state from endpoint storage");
        let mut now = Instant::now();
        let request = Client::new().get(&url).bearer_auth(storage_token);
        let response = select! {
            _ = token.cancelled() => return Ok(LfcPrewarmState::Cancelled),
            response = request.send() => response
        }
        .context("querying endpoint storage")?;

        match response.status() {
            StatusCode::OK => (),
            StatusCode::NOT_FOUND => return Ok(LfcPrewarmState::Skipped),
            status => bail!("{status} querying endpoint storage"),
        }
        let lfc_state = match metadata::response(response, limit, &token).await? {
            metadata::Read::Ready(bytes) => bytes,
            metadata::Read::Cancelled => return Ok(LfcPrewarmState::Cancelled),
            metadata::Read::TooLarge => {
                info!("skipping optional LFC prewarm: compressed metadata exceeds native envelope");
                return Ok(LfcPrewarmState::Skipped);
            }
        };
        let state_download_time_ms = now.elapsed().as_millis() as u32;
        now = Instant::now();
        let uncompressed = match metadata::decode(&lfc_state, limit, &token).await? {
            metadata::Read::Ready(bytes) => bytes,
            metadata::Read::Cancelled => return Ok(LfcPrewarmState::Cancelled),
            metadata::Read::TooLarge => {
                info!("skipping optional LFC prewarm: decoded metadata exceeds native envelope");
                return Ok(LfcPrewarmState::Skipped);
            }
        };
        drop(lfc_state);
        let uncompress_time_ms = now.elapsed().as_millis() as u32;
        now = Instant::now();

        let uncompressed_len = uncompressed.len();
        info!(%url, "downloaded LFC state, uncompressed size {uncompressed_len}");

        let sql = if provider.is_some() {
            // This connection exclusively owns the original optional prewarm task.
            // Disable bind values before any Pageserver credential is sent to PG.
            client.batch_execute("SET log_parameter_max_length TO 0; SET log_parameter_max_length_on_error TO 0")
                .await.context("preparing private original prewarm connection")?;
            "SELECT neon.prewarm_local_cache_provider_task($1, $2, $3, $4)::text"
        } else {
            "SELECT neon.prewarm_local_cache_task($1, $2)::text"
        };
        let statement = select! {
            _ = token.cancelled() => return Ok(LfcPrewarmState::Cancelled),
            statement = client.prepare(sql) => statement,
        }
        .context("preparing original LFC prewarm task")?;
        let pg_token = client.cancel_token();
        if token.is_cancelled() {
            return Ok(LfcPrewarmState::Cancelled);
        }

        let guard = select! {
            biased;
            _ = token.cancelled() => return Ok(LfcPrewarmState::Cancelled),
            result = get_original_reservation_guard(client) => result?,
        };
        if token.is_cancelled() {
            return Ok(LfcPrewarmState::Cancelled);
        }

        if let Some(key) = managed {
            let snapshot = select! {
                biased;
                _ = token.cancelled() => return Ok(LfcPrewarmState::Cancelled),
                read = tokio::time::timeout(LFC_CONTROL_TIMEOUT, client.query_one(
                    "SELECT neon.neon_dsg_memory_status()::text", &[],
                )) => read??,
            };
            let fact: compute_api::dsg_state::DsgMemoryResponse = serde_json::from_str(snapshot.try_get(0)?)?;
            fact.validate_for(&key.instance)?;
            anyhow::ensure!(fact.observed.issuer_floor_epoch == key.issuer_epoch, "original prewarm owner changed");
        }

        // A lost reply is observable on current extensions. Retain the
        // conservative hold on earlier PostgreSQL extension versions.
        *exit = if let Some(guard) = guard {
            OriginalPrewarmExit::with_witness(Arc::new(OriginalPrewarmWitness {
                proof: OriginalPrewarmProof::Reservation(guard),
                connection: connection_config.clone(),
            }))
        } else {
            OriginalPrewarmExit::unconfirmed_reservation()
        };
        let reservation = tokio::time::timeout(
            LFC_CONTROL_TIMEOUT,
            client.query_one("SELECT neon.begin_prewarm_task()", &[]),
        )
        .await
        .context("waiting for original LFC task reservation")?
        .context("reserving original LFC prewarm task")?;
        let ticket = task::Ticket::parse(reservation.try_get(0)?)?;
        *exit = OriginalPrewarmExit::with_witness(Arc::new(OriginalPrewarmWitness {
            proof: OriginalPrewarmProof::Task(ticket.clone()),
            connection: connection_config,
        }));
        let ticket = &ticket;
        if token.is_cancelled() {
            abandon_original_prewarm(client, ticket)
                .await?
                .require_quiescent()?;
            *exit = OriginalPrewarmExit::default();
            return Ok(LfcPrewarmState::Cancelled);
        }
        let worker_count = provider.map(ProviderCredentials::workers).unwrap_or(0);
        let provider_wire = provider.map(ProviderCredentials::wire).unwrap_or_default();
        let ticket_text = ticket.as_str();
        let params: &[&(dyn postgres_types::ToSql + Sync)] = if provider.is_some() {
            &[&uncompressed, &ticket_text, &worker_count, &provider_wire]
        } else {
            &[&uncompressed, &ticket_text]
        };

        // BindComplete can stay buffered until Execute ends. Poll the original
        // query while dispatching CancelRequest on this dedicated connection.
        // A first request sent before Execute can be ignored by PostgreSQL.
        let query = client.query_one(&statement, params);
        tokio::pin!(query);
        let receipt = select! {
            biased;
            result = &mut query => {
                let row = result.context("loading original LFC state into postgres")?;
                task::Receipt::parse(row.try_get::<_, &str>(0)?, ticket)?
            }
            _ = token.cancelled() => {
                let deadline = tokio::time::sleep(Duration::from_secs(10));
                tokio::pin!(deadline);
                let mut retry = tokio::time::interval(Duration::from_millis(250));
                retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                let mut sent = false;
                let result = loop {
                    select! {
                        biased;
                        result = &mut query => break result,
                        _ = &mut deadline => {
                            if !sent {
                                warn!("LFC cancellation dispatch remained unconfirmed");
                            }
                            bail!("original LFC prewarm cancellation and task exit remain unconfirmed");
                        }
                        dispatch = async {
                            retry.tick().await;
                            pg_token.cancel_query(postgres::NoTls).await
                        } => sent |= dispatch.is_ok(),
                    }
                };
                // 原生取消有界收尾；若 worker/注册结果仍未知，保留原任务并拒绝
                // 将 CancelRequest 或 QUERY_CANCELED 单独作为“已完全取消”。
                match result {
                    Ok(row) => {
                        task::Receipt::parse(row.try_get::<_, &str>(0)?, ticket)?.require_quiescent()?;
                    }
                    Err(err) if err.code() == Some(&tokio_postgres::error::SqlState::QUERY_CANCELED) => {
                        abandon_original_prewarm(client, ticket).await?.require_quiescent()?;
                    }
                    Err(err) => {
                        return Err(err).context("waiting for original LFC prewarm after cancellation");
                    }
                }
                *exit = OriginalPrewarmExit::default();
                return Ok(LfcPrewarmState::Cancelled);
            }
        };
        let prewarm_time_ms = now.elapsed().as_millis() as u32;
        receipt.require_quiescent()?;
        *exit = OriginalPrewarmExit::default();
        // 原查询与配置取消可以同时就绪。只能在原回执已确认退出后报告取消，
        // 不能把旧配置的 Completed 发布为新配置的预热结果。
        if token.is_cancelled() {
            return Ok(LfcPrewarmState::Cancelled);
        }
        let Some((total, prewarmed, skipped)) = receipt.completion()? else {
            return Ok(LfcPrewarmState::Skipped);
        };

        let pageserver_acknowledged_pages = select! {
            biased;
            _ = token.cancelled() => return Ok(LfcPrewarmState::Cancelled),
            result = read_original_page_responses(client, ticket, total.try_into()?) => {
                match result {
                    Ok(pages) => pages,
                    Err(_) => {
                        warn!("original LFC page response evidence remains unconfirmed");
                        None
                    }
                }
            }
        };
        if token.is_cancelled() {
            return Ok(LfcPrewarmState::Cancelled);
        }

        Ok(LfcPrewarmState::Completed {
            total,
            prewarmed,
            skipped,
            state_download_time_ms,
            uncompress_time_ms,
            prewarm_time_ms,
            pageserver_acknowledged_pages,
        })
    }

    /// Returns false if another LFC operation is in flight.
    pub fn offload_lfc(self: &Arc<Self>) -> Result<bool> {
        self.schedule_lfc_offload(OffloadRequest::Manual)
    }

    pub(crate) fn offload_lfc_periodic(self: &Arc<Self>) {
        if let Err(error) = self.schedule_lfc_offload(OffloadRequest::Periodic) {
            warn!(%error, "could not schedule periodic LFC offload");
        }
    }

    fn schedule_lfc_offload(self: &Arc<Self>, request: OffloadRequest) -> Result<bool> {
        self.schedule_original_prewarm_observation();
        let (source, token, connection_config) = {
            let mut state = self.state.lock().unwrap();
            let Some((source, token)) = begin_original_offload(&mut state, request)? else {
                return Ok(false);
            };
            let connection_config = self.get_tokio_conn_conf(Some("compute_ctl:lfc_offload"));
            (source, token, connection_config)
        };
        let node = self.clone();
        spawn(async move {
            node.offload_lfc_with_state_update(source, token, connection_config)
                .await;
        });
        Ok(true)
    }

    async fn offload_lfc_with_state_update(
        &self,
        source: EndpointStoragePair,
        token: CancellationToken,
        connection_config: tokio_postgres::Config,
    ) {
        crate::metrics::LFC_OFFLOADS.inc();
        let state = match Self::offload_lfc_impl(source, token, connection_config).await {
            Ok(state) => state,
            Err(err) => {
                crate::metrics::LFC_OFFLOAD_ERRORS.inc();
                error!(%err, "could not offload LFC");
                let error = format!("{err:#}");
                LfcOffloadState::Failed { error }
            }
        };
        self.state.lock().unwrap().lfc_offload_state = state;
    }

    async fn offload_lfc_impl(
        source: EndpointStoragePair,
        token: CancellationToken,
        connection_config: tokio_postgres::Config,
    ) -> Result<LfcOffloadState> {
        let (client, connection) = select! {
            biased;
            _ = token.cancelled() => return Ok(LfcOffloadState::Skipped),
            connection = connection_config.connect(tokio_postgres::NoTls) => connection,
        }
        .context("connecting to postgres for original LFC offload")?;
        let driver = spawn(connection);
        let policy = select! {
            _ = token.cancelled() => Ok(budget::Policy::Disabled),
            read = tokio::time::timeout(LFC_CONTROL_TIMEOUT, budget::read(&client, source.managed.as_ref(), true)) =>
                read.context("reading original export budget").and_then(|r| r),
        };
        let policy = match policy {
            Ok(budget::Policy::Disabled) => return finish_lfc_query(client, driver, Ok(LfcOffloadState::Skipped)).await,
            Err(error) => return finish_lfc_query(client, driver, Err(error)).await,
            Ok(policy) => policy,
        };
        let operation = Self::offload_with_client(source, token.clone(), client, driver, policy);
        budget::run(policy, &token, operation).await
    }

    async fn offload_with_client(
        source: EndpointStoragePair, token: CancellationToken, client: tokio_postgres::Client,
        driver: JoinHandle<std::result::Result<(), tokio_postgres::Error>>, policy: budget::Policy,
    ) -> Result<LfcOffloadState> {
        let EndpointStoragePair {url, token:storage_token, ..} = source;
        info!(%url, "requesting LFC state from Postgres");
        let mut now = Instant::now();
        let outcome = if token.is_cancelled() {
            Ok(None)
        } else {
            // PostgreSQL holds the native heavy window through backend cleanup.
            // Keep the dispatched export query attached through configuration changes.
            client
                .query_one("select neon.get_local_cache_state()", &[])
                .await
                .context("querying original LFC state")
                .map(Some)
        };
        let Some(row) = finish_lfc_query(client, driver, outcome).await? else {
            return Ok(LfcOffloadState::Skipped);
        };
        let state = row
            .try_get::<usize, Option<&[u8]>>(0)
            .context("deserializing LFC state")?;
        let Some(state) = state else {
            info!(%url, "empty LFC state, not exporting");
            return Ok(LfcOffloadState::Skipped);
        };
        let state_query_time_ms = now.elapsed().as_millis() as u32;
        now = Instant::now();

        let compressed = match policy {
            budget::Policy::Managed {limit, ..} => match metadata::encode(state, limit, &token).await? {
                metadata::Read::Ready(bytes) => bytes,
                metadata::Read::Cancelled | metadata::Read::TooLarge => return Ok(LfcOffloadState::Skipped),
            },
            budget::Policy::Disabled => return Ok(LfcOffloadState::Skipped),
            budget::Policy::Legacy => {
                let mut output = Vec::new();
                let mut encoder = ZstdEncoder::new(state);
                select! {
                    biased;
                    _ = token.cancelled() => return Ok(LfcOffloadState::Skipped),
                    result = encoder.read_to_end(&mut output) => result.context("compressing LFC state")?,
                };
                output
            }
        };
        let compress_time_ms = now.elapsed().as_millis() as u32;
        now = Instant::now();

        let compressed_len = compressed.len();
        info!(%url, "downloaded LFC state, compressed size {compressed_len}");

        if token.is_cancelled() {
            return Ok(LfcOffloadState::Skipped);
        }
        // Keep ownership through the original PUT outcome once publication is admitted.
        let request = Client::new().put(url).bearer_auth(storage_token).body(compressed);
        let response = request
            .send()
            .await
            .context("writing to endpoint storage")?;
        let state_upload_time_ms = now.elapsed().as_millis() as u32;
        let status = response.status();
        if status != StatusCode::OK {
            bail!("request to endpoint storage failed: {status}");
        }

        Ok(LfcOffloadState::Completed {
            compress_time_ms,
            state_query_time_ms,
            state_upload_time_ms,
        })
    }

    pub fn cancel_prewarm(self: &Arc<Self>) {
        let state = self.state.lock().unwrap();
        if !state.lfc_managed_prewarm.owns_active_worker()
            && matches!(state.lfc_prewarm_state, LfcPrewarmState::Prewarming)
        {
            state.lfc_prewarm_token.cancel();
        }
    }
}
