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

/// A pair of url and a token to query endpoint storage for LFC prewarm-related tasks
struct EndpointStoragePair {
    url: String,
    token: String,
}

const KEY: &str = "lfc_state";

// 正常结束与取消共用退出判据；NULL、未知和未退出均不能授予终态。
fn require_stopped_prewarm_workers(active: Option<i32>) -> Result<()> {
    if active != Some(0) {
        bail!("original LFC prewarm worker exit remains unconfirmed");
    }
    Ok(())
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

impl ComputeNode {
    pub async fn lfc_prewarm_state(&self) -> LfcPrewarmState {
        self.state.lock().unwrap().lfc_prewarm_state.clone()
    }

    pub fn lfc_offload_state(&self) -> LfcOffloadState {
        self.state.lock().unwrap().lfc_offload_state.clone()
    }

    /// If there is a prewarm request ongoing, return `false`, `true` otherwise.
    /// Has a failpoint "compute-prewarm"
    pub fn prewarm_lfc(self: &Arc<Self>, from_endpoint: Option<String>) -> bool {
        let token = {
            let state = &mut self.state.lock().unwrap();
            if matches!(state.lfc_prewarm_state, LfcPrewarmState::Prewarming) {
                return false;
            }
            state.lfc_prewarm_state = LfcPrewarmState::Prewarming;
            state.lfc_prewarm_token = CancellationToken::new();
            state.lfc_prewarm_token.clone()
        };
        crate::metrics::LFC_PREWARMS.inc();

        let this = self.clone();
        spawn(async move {
            let prewarm_state = match this.prewarm_impl(from_endpoint, token).await {
                Ok(state) => state,
                Err(err) => {
                    crate::metrics::LFC_PREWARM_ERRORS.inc();
                    error!(%err, "could not prewarm LFC");
                    let error = format!("{err:#}");
                    LfcPrewarmState::Failed { error }
                }
            };

            this.state.lock().unwrap().lfc_prewarm_state = prewarm_state;
        });
        true
    }

    /// from_endpoint: None for endpoint managed by this compute_ctl
    fn endpoint_storage_pair(&self, from_endpoint: Option<String>) -> Result<EndpointStoragePair> {
        let state = self.state.lock().unwrap();
        EndpointStoragePair::from_spec_and_endpoint(state.pspec.as_ref().unwrap(), from_endpoint)
    }

    /// Request LFC state from endpoint storage and load corresponding pages into Postgres.
    async fn prewarm_impl(
        &self,
        from_endpoint: Option<String>,
        token: CancellationToken,
    ) -> Result<LfcPrewarmState> {
        let EndpointStoragePair {
            url,
            token: storage_token,
        } = self.endpoint_storage_pair(from_endpoint)?;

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
            statement = client.prepare("select neon.prewarm_local_cache($1)") => statement,
        }
        .context("preparing neon.prewarm_local_cache()")?;
        let pg_token = client.cancel_token();
        let params: &[&(dyn postgres_types::ToSql + Sync)] = &[&uncompressed];
        if token.is_cancelled() {
            return Ok(LfcPrewarmState::Cancelled);
        }

        // BindComplete can stay buffered until Execute ends. Poll the original
        // query while dispatching CancelRequest on this dedicated connection.
        // A first request sent before Execute can be ignored by PostgreSQL.
        let query = client.query_one(&statement, params);
        tokio::pin!(query);
        select! {
            biased;
            result = &mut query => {
                result.context("loading LFC state into postgres")?;
            }
            _ = token.cancelled() => {
                let deadline = tokio::time::sleep(Duration::from_secs(5));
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
                                warn!("LFC cancellation dispatch unconfirmed, waiting for original query");
                            }
                            break query.await;
                        }
                        dispatch = async {
                            retry.tick().await;
                            pg_token.cancel_query(postgres::NoTls).await
                        } => sent |= dispatch.is_ok(),
                    }
                };
                // 原生取消有界收尾；若 worker/注册结果仍未知，保留原任务并拒绝
                // 将 CancelRequest 或 QUERY_CANCELED 单独作为“已完全取消”。
                let cancelled = match result {
                    Ok(_) if sent => true,
                    Err(err) if err.code() == Some(&tokio_postgres::error::SqlState::QUERY_CANCELED) => {
                        true
                    }
                    other => {
                        other.context("waiting for original LFC prewarm after cancellation")?;
                        false
                    }
                };
                if cancelled {
                    let row = tokio::time::timeout(
                        Duration::from_secs(5),
                        client.query_one("SELECT active_workers FROM neon.get_prewarm_info()", &[]),
                    )
                    .await
                    .context("waiting for original LFC worker exit observation")?
                    .context("reading original LFC worker exit observation")?;
                    let active: Option<i32> = row.try_get(0).context("reading active LFC workers")?;
                    require_stopped_prewarm_workers(active)?;
                    return Ok(LfcPrewarmState::Cancelled);
                }
            }
        }
        let prewarm_time_ms = now.elapsed().as_millis() as u32;

        let row = client
            .query_one("select * from neon.get_prewarm_info()", &[])
            .await
            .context("querying prewarm info")?;
        require_stopped_prewarm_workers(row.try_get("active_workers")?)?;
        let total = row.try_get(0).context("reading total LFC pages")?;
        let prewarmed = row.try_get(1).context("reading prewarmed LFC pages")?;
        let skipped = row.try_get(2).context("reading skipped LFC pages")?;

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
