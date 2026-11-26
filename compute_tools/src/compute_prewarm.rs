use crate::compute::ComputeNode;
use anyhow::{Context, Result, bail};
use async_compression::tokio::bufread::ZstdEncoder;
use compute_api::responses::LfcOffloadState;
use compute_api::responses::LfcPrewarmState;
use http::StatusCode;
use reqwest::Client;
use std::mem::replace;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::{io::AsyncReadExt, select, spawn};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

mod metadata;
mod task;

#[cfg(test)]
mod lifecycle_tests;

/// A pair of url and a token to query endpoint storage for LFC prewarm-related tasks
struct EndpointStoragePair {
    url: String,
    token: String,
}

const KEY: &str = "lfc_state";

// 只撤销尚未开始资源的原预约；已运行/未知任务由原管理器收尾。
async fn abandon_original_prewarm(
    client: &tokio_postgres::Client,
    ticket: &task::Ticket,
) -> Result<task::Receipt> {
    let row = tokio::time::timeout(
        Duration::from_secs(5),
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
        Ok(EndpointStoragePair { url, token })
    }
}

// 同一状态锁内冻结数据来源与取消令牌。配置替换只能取消原任务，不能
// 让尚未调度的 future 从新 spec 借 endpoint、tenant/timeline 或存储凭据。
fn begin_original_prewarm(
    state: &mut crate::compute::ComputeState,
    from_endpoint: Option<String>,
) -> Result<Option<(EndpointStoragePair, CancellationToken)>> {
    anyhow::ensure!(
        state.status == compute_api::responses::ComputeStatus::Running,
        "compute is not running for LFC prewarm"
    );
    if matches!(state.lfc_prewarm_state, LfcPrewarmState::Prewarming) {
        return Ok(None);
    }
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

impl ComputeNode {
    pub async fn lfc_prewarm_state(&self) -> LfcPrewarmState {
        self.state.lock().unwrap().lfc_prewarm_state.clone()
    }

    pub fn lfc_offload_state(&self) -> LfcOffloadState {
        self.state.lock().unwrap().lfc_offload_state.clone()
    }

    /// If there is a prewarm request ongoing, return `false`, `true` otherwise.
    /// Has a failpoint "compute-prewarm"
    pub fn prewarm_lfc(self: &Arc<Self>, from_endpoint: Option<String>) -> Result<bool> {
        let original = begin_original_prewarm(&mut self.state.lock().unwrap(), from_endpoint)?;
        let Some((source, token)) = original else {
            return Ok(false);
        };
        crate::metrics::LFC_PREWARMS.inc();

        let this = self.clone();
        spawn(async move {
            let prewarm_state = match this.prewarm_impl(source, token).await {
                Ok(state) => state,
                Err(err) => {
                    crate::metrics::LFC_PREWARM_ERRORS.inc();
                    error!(%err, "could not prewarm LFC");
                    let error = format!("{err:#}");
                    LfcPrewarmState::Failed { error }
                }
            };

            finish_original_prewarm(&mut this.state.lock().unwrap(), prewarm_state);
        });
        Ok(true)
    }

    /// from_endpoint: None for endpoint managed by this compute_ctl
    fn endpoint_storage_pair(&self, from_endpoint: Option<String>) -> Result<EndpointStoragePair> {
        let state = self.state.lock().unwrap();
        EndpointStoragePair::from_spec_and_endpoint(state.pspec.as_ref().unwrap(), from_endpoint)
    }

    /// Request LFC state from endpoint storage and load corresponding pages into Postgres.
    async fn prewarm_impl(
        &self,
        source: EndpointStoragePair,
        token: CancellationToken,
    ) -> Result<LfcPrewarmState> {
        let EndpointStoragePair {
            url,
            token: storage_token,
        } = source;

        #[cfg(feature = "testing")]
        fail::fail_point!("compute-prewarm", |_| bail!("compute-prewarm failpoint"));

        // 先从原维护连接读取原生格式/启动缓存包络，不能让未限额清单先进入
        // Compute内存。旧扩展没有该统计时只跳过可选预热，不试探无限旧路径。
        // 后续使用同一PG连接；原SQL仍负责格式、容量和合法页面读取的校验。
        let client = select! {
            _ = token.cancelled() => return Ok(LfcPrewarmState::Cancelled),
            client = ComputeNode::get_maintenance_client(&self.tokio_conn_conf) => client,
        }
        .context("connecting to postgres for LFC metadata bound")?;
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

        let statement = select! {
            _ = token.cancelled() => return Ok(LfcPrewarmState::Cancelled),
            statement = client.prepare("SELECT neon.prewarm_local_cache_task($1, $2)::text") => statement,
        }
        .context("preparing original LFC prewarm task")?;
        let pg_token = client.cancel_token();
        if token.is_cancelled() {
            return Ok(LfcPrewarmState::Cancelled);
        }

        let reservation = tokio::time::timeout(
            Duration::from_secs(5),
            client.query_one("SELECT neon.begin_prewarm_task()", &[]),
        )
        .await
        .context("waiting for original LFC task reservation")?
        .context("reserving original LFC prewarm task")?;
        let ticket = task::Ticket::parse(reservation.try_get(0)?)?;
        if token.is_cancelled() {
            abandon_original_prewarm(&client, &ticket)
                .await?
                .require_quiescent()?;
            return Ok(LfcPrewarmState::Cancelled);
        }
        let params: &[&(dyn postgres_types::ToSql + Sync)] = &[&uncompressed, &ticket.as_str()];

        // BindComplete can stay buffered until Execute ends. Poll the original
        // query while dispatching CancelRequest on this dedicated connection.
        // A first request sent before Execute can be ignored by PostgreSQL.
        let query = client.query_one(&statement, params);
        tokio::pin!(query);
        let receipt = select! {
            biased;
            result = &mut query => {
                let row = result.context("loading original LFC state into postgres")?;
                task::Receipt::parse(row.try_get::<_, &str>(0)?, &ticket)?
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
                        task::Receipt::parse(row.try_get::<_, &str>(0)?, &ticket)?.require_quiescent()?;
                    }
                    Err(err) if err.code() == Some(&tokio_postgres::error::SqlState::QUERY_CANCELED) => {
                        abandon_original_prewarm(&client, &ticket).await?.require_quiescent()?;
                    }
                    Err(err) => {
                        return Err(err).context("waiting for original LFC prewarm after cancellation");
                    }
                }
                return Ok(LfcPrewarmState::Cancelled);
            }
        };
        let prewarm_time_ms = now.elapsed().as_millis() as u32;
        // 原查询与配置取消可以同时就绪。只能在原回执已确认退出后报告取消，
        // 不能把旧配置的 Completed 发布为新配置的预热结果。
        if token.is_cancelled() {
            receipt.require_quiescent()?;
            return Ok(LfcPrewarmState::Cancelled);
        }
        let Some((total, prewarmed, skipped)) = receipt.completion()? else {
            return Ok(LfcPrewarmState::Skipped);
        };

        Ok(LfcPrewarmState::Completed {
            total,
            prewarmed,
            skipped,
            state_download_time_ms,
            uncompress_time_ms,
            prewarm_time_ms,
        })
    }

    /// If offload request is ongoing, return false, true otherwise
    pub fn offload_lfc(self: &Arc<Self>) -> bool {
        {
            let state = &mut self.state.lock().unwrap().lfc_offload_state;
            if matches!(
                replace(state, LfcOffloadState::Offloading),
                LfcOffloadState::Offloading
            ) {
                return false;
            }
        }
        let cloned = self.clone();
        spawn(async move { cloned.offload_lfc_with_state_update().await });
        true
    }

    pub async fn offload_lfc_async(self: &Arc<Self>) {
        {
            let state = &mut self.state.lock().unwrap().lfc_offload_state;
            if matches!(
                replace(state, LfcOffloadState::Offloading),
                LfcOffloadState::Offloading
            ) {
                return;
            }
        }
        self.offload_lfc_with_state_update().await
    }

    async fn offload_lfc_with_state_update(&self) {
        crate::metrics::LFC_OFFLOADS.inc();
        let state = match self.offload_lfc_impl().await {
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

    async fn offload_lfc_impl(&self) -> Result<LfcOffloadState> {
        let EndpointStoragePair { url, token } = self.endpoint_storage_pair(None)?;
        info!(%url, "requesting LFC state from Postgres");

        let mut now = Instant::now();
        let row = ComputeNode::get_maintenance_client(&self.tokio_conn_conf)
            .await
            .context("connecting to postgres")?
            .query_one("select neon.get_local_cache_state()", &[])
            .await
            .context("querying LFC state")?;
        let state = row
            .try_get::<usize, Option<&[u8]>>(0)
            .context("deserializing LFC state")?;
        let Some(state) = state else {
            info!(%url, "empty LFC state, not exporting");
            return Ok(LfcOffloadState::Skipped);
        };
        let state_query_time_ms = now.elapsed().as_millis() as u32;
        now = Instant::now();

        let mut compressed = Vec::new();
        ZstdEncoder::new(state)
            .read_to_end(&mut compressed)
            .await
            .context("compressing LFC state")?;
        let compress_time_ms = now.elapsed().as_millis() as u32;
        now = Instant::now();

        let compressed_len = compressed.len();
        info!(%url, "downloaded LFC state, compressed size {compressed_len}");

        let request = Client::new().put(url).bearer_auth(token).body(compressed);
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
        if matches!(state.lfc_prewarm_state, LfcPrewarmState::Prewarming) {
            state.lfc_prewarm_token.cancel();
        }
    }
}
