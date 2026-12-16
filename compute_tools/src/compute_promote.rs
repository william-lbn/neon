use crate::compute::{ComputeNode, ComputeState, ParsedSpec};
use crate::compute_prewarm::lfc_task_in_flight;
use anyhow::{Context, bail};
use compute_api::responses::{ComputeStatus, PromoteState};
use compute_api::spec::ComputeMode;
use ring::digest::{Digest, SHA256, digest};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Instant;
use tokio::sync::watch;
use tracing::info;
use utils::lsn::Lsn;

#[derive(Clone, Debug)]
pub(crate) struct PromotionTask {
    request: Digest,
    outcome: watch::Receiver<PromoteState>,
}

impl ComputeState {
    // pg_promote 可先于 SHOW 和 replace_spec 成功。任务失败、尚未终结或
    // 发布者消失时，旧 Replica 配置无法证明原 PG 仍是只读库。
    pub(crate) fn verify_shutdown_role(
        &self,
        launched: ComputeMode,
        configured: ComputeMode,
    ) -> anyhow::Result<()> {
        let expected = match &self.promote_state {
            None => launched,
            Some(task)
                if launched == ComputeMode::Replica
                    && matches!(&*task.outcome.borrow(), PromoteState::Completed { .. }) =>
            {
                ComputeMode::Primary
            }
            Some(_) => bail!("shutdown promotion unconfirmed"),
        };
        anyhow::ensure!(configured == expected, "shutdown role unconfirmed");
        Ok(())
    }

    pub(crate) fn promotion_blocks_cache_tasks(&self) -> bool {
        self.promote_state.as_ref().is_some_and(|task| {
            matches!(
                &*task.outcome.borrow(),
                PromoteState::NotPromoted | PromoteState::Failed { .. }
            )
        })
    }
}

fn validate_promotion_admission(
    state: &ComputeState,
    spec: &ParsedSpec,
) -> Result<(), &'static str> {
    let Some(current) = state.pspec.as_ref() else {
        return Err("compute has no current replica spec");
    };
    if state.status != ComputeStatus::Running || current.spec.mode != ComputeMode::Replica {
        return Err("compute is not a running replica");
    }
    if current.tenant_id != spec.tenant_id || current.timeline_id != spec.timeline_id {
        return Err("promotion spec must use the original tenant and timeline");
    }
    if lfc_task_in_flight(state) {
        return Err("a cache task is still active");
    }
    if state.lfc_prewarm_exit.is_unconfirmed() {
        return Err("original cache task exit is still unconfirmed");
    }
    Ok(())
}

fn order_request_keys(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            let ordered: BTreeMap<_, _> = std::mem::take(fields).into_iter().collect();
            for (name, mut value) in ordered {
                order_request_keys(&mut value);
                fields.insert(name, value);
            }
        }
        Value::Array(entries) => entries.iter_mut().for_each(order_request_keys),
        _ => {}
    }
}

fn promotion_request(spec: &ParsedSpec, lsn: Lsn) -> Result<Digest, serde_json::Error> {
    let mut value = serde_json::to_value((&spec.spec, lsn))?;
    order_request_keys(&mut value);
    Ok(digest(&SHA256, &serde_json::to_vec(&value)?))
}

impl ComputeNode {
    /// Once admitted, promotion survives HTTP disconnects and publishes one outcome.
    /// Called by control plane on secondary after primary endpoint is terminated
    /// Has a failpoint "compute-promotion"
    pub(crate) async fn promote(
        self: &std::sync::Arc<Self>,
        new_pspec: ParsedSpec,
        primary_lsn: Lsn,
    ) -> Result<PromoteState, &'static str> {
        let request = promotion_request(&new_pspec, primary_lsn)
            .map_err(|_| "could not identify the promotion request")?;
        self.schedule_original_prewarm_observation();
        let mut task = {
            let mut state = self.state.lock().unwrap();
            if let Some(task) = &state.promote_state {
                if task.request.as_ref() != request.as_ref() {
                    return Err("another promotion request already owns this compute");
                }
                task.outcome.clone()
            } else {
                validate_promotion_admission(&state, &new_pspec)?;
                let (tx, rx) = watch::channel(PromoteState::NotPromoted);
                state.promote_state = Some(PromotionTask { request, outcome: rx.clone() });
                let this = self.clone();
                tokio::spawn(async move {
                    let outcome = match this.promote_impl(new_pspec, primary_lsn).await {
                        Ok(state) => state,
                        Err(err) => {
                            tracing::error!(%err, "promoting replica");
                            PromoteState::Failed { error: format!("{err:#}") }
                        }
                    };
                    tx.send_replace(outcome);
                });
                rx
            }
        };
        loop {
            let current = task.borrow_and_update().clone();
            if !matches!(current, PromoteState::NotPromoted) {
                return Ok(current);
            }
            if task.changed().await.is_err() {
                return Ok(PromoteState::Failed { error: "promote sender dropped".to_string() });
            }
        }
    }

    async fn promote_impl(
        &self,
        #[allow(unused_mut)] mut new_pspec: ParsedSpec,
        primary_lsn: Lsn,
    ) -> anyhow::Result<PromoteState> {
        {
            let state = self.state.lock().unwrap();
            validate_promotion_admission(&state, &new_pspec).map_err(anyhow::Error::msg)?;
        }
        let config = self.get_tokio_conn_conf(Some("compute_ctl:promote"));
        let client = ComputeNode::get_maintenance_client(&config)
            .await
            .context("connecting to postgres")?;
        let mut now = Instant::now();

        let mut standby_lsn = utils::lsn::Lsn::INVALID;
        const RETRIES: i32 = 20;
        for i in 0..=RETRIES {
            let row = client
                .query_one("SELECT pg_catalog.pg_last_wal_replay_lsn()", &[])
                .await
                .context("getting last replay lsn")?;
            let replay = row.try_get::<_, Option<postgres_types::PgLsn>>(0)?;
            standby_lsn = replay.map_or(Lsn::INVALID, |lsn| Lsn(lsn.into()));
            if standby_lsn >= primary_lsn {
                break;
            }
            info!(%standby_lsn, %primary_lsn, "catching up, try {i}");
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        if standby_lsn < primary_lsn {
            bail!("didn't catch up with primary in {RETRIES} retries");
        }
        let lsn_wait_time_ms = now.elapsed().as_millis() as u32;
        now = Instant::now();

        // using $1 doesn't work with ALTER SYSTEM SET
        let safekeepers_sql = format!(
            "ALTER SYSTEM SET neon.safekeepers='{}'",
            new_pspec.spec.safekeeper_connstrings.join(",")
        );
        client
            .query(&safekeepers_sql, &[])
            .await
            .context("setting safekeepers")?;
        client
            .query(
                "ALTER SYSTEM SET synchronous_standby_names=walproposer",
                &[],
            )
            .await
            .context("setting synchronous_standby_names")?;
        client
            .query("SELECT pg_catalog.pg_reload_conf()", &[])
            .await
            .context("reloading postgres config")?;

        #[cfg(feature = "testing")]
        fail::fail_point!("compute-promotion", |_| bail!(
            "compute-promotion failpoint"
        ));

        let row = client
            .query_one("SELECT * FROM pg_catalog.pg_promote()", &[])
            .await
            .context("pg_promote")?;
        if !row.get::<usize, bool>(0) {
            bail!("pg_promote() failed");
        }
        let pg_promote_time_ms = now.elapsed().as_millis() as u32;
        let now = Instant::now();

        let row = client
            .query_one("SHOW transaction_read_only", &[])
            .await
            .context("getting transaction_read_only")?;
        if row.get::<usize, &str>(0) == "on" {
            bail!("replica in read only mode after promotion");
        }

        {
            let mut state = self.state.lock().unwrap();

            // Local setup has different ports for pg process (port=) for primary and secondary.
            // Primary is stopped so we need secondary's "port" value
            #[cfg(feature = "testing")]
            {
                let old_spec = &state.pspec.as_ref().unwrap().spec;
                let Some(old_conf) = old_spec.cluster.postgresql_conf.as_ref() else {
                    bail!("pspec.spec.cluster.postgresql_conf missing for endpoint");
                };
                let set: std::collections::HashMap<&str, &str> = old_conf
                    .split_terminator('\n')
                    .map(|e| e.split_once("=").expect("invalid item"))
                    .collect();

                let Some(new_conf) = new_pspec.spec.cluster.postgresql_conf.as_mut() else {
                    bail!("pspec.spec.cluster.postgresql_conf missing for supplied config");
                };
                new_conf.push_str(&format!("port={}\n", set["port"]));
            }

            tracing::debug!("applied spec: {:#?}", new_pspec.spec);
            if self.params.lakebase_mode {
                ComputeNode::set_spec(&self.params, &mut state, new_pspec);
            } else {
                state.replace_spec(new_pspec);
            }
        }

        info!("applied new spec, reconfiguring as primary");
        self.reconfigure()?;
        let reconfigure_time_ms = now.elapsed().as_millis() as u32;

        Ok(PromoteState::Completed {
            lsn_wait_time_ms,
            pg_promote_time_ms,
            reconfigure_time_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use compute_api::responses::{LfcOffloadState, LfcPrewarmState};

    fn replica() -> (ComputeState, ParsedSpec) {
        let mut primary = ParsedSpec::try_from(crate::dsg_roles::tests::fixture()).unwrap();
        primary.spec.mode = ComputeMode::Primary;
        let mut current = primary.clone();
        current.spec.mode = ComputeMode::Replica;
        let mut state = ComputeState::new();
        state.replace_spec(current);
        state.status = ComputeStatus::Running;
        (state, primary)
    }

    #[test]
    fn cold_or_terminal_cache_does_not_prevent_promotion() {
        let (mut state, spec) = replica();
        validate_promotion_admission(&state, &spec).unwrap();
        state.lfc_prewarm_state = LfcPrewarmState::Failed {
            error: "invalid cache metadata".into(),
        };
        validate_promotion_admission(&state, &spec).unwrap();
    }

    #[test]
    fn cache_conflicts_do_not_spend_promotion_admission() {
        let (mut state, spec) = replica();
        state.lfc_prewarm_state = LfcPrewarmState::Prewarming;
        assert!(validate_promotion_admission(&state, &spec).is_err());
        state.lfc_prewarm_state = LfcPrewarmState::Cancelled;
        state.lfc_offload_state = LfcOffloadState::Offloading;
        assert!(validate_promotion_admission(&state, &spec).is_err());
        state.lfc_offload_state = LfcOffloadState::Skipped;
        state.lfc_prewarm_exit = crate::compute_prewarm::OriginalPrewarmExit::unconfirmed_reservation();
        assert!(validate_promotion_admission(&state, &spec).is_err());
        assert!(state.promote_state.is_none());
        state.lfc_prewarm_exit = crate::compute_prewarm::OriginalPrewarmExit::default();
        validate_promotion_admission(&state, &spec).unwrap();
    }

    #[test]
    fn original_scope_and_request_identity_are_bound() {
        let (state, spec) = replica();
        let initial = promotion_request(&spec, Lsn(8)).unwrap();
        let replay = promotion_request(&spec, Lsn(8)).unwrap();
        assert_eq!(initial.as_ref(), replay.as_ref());
        assert_ne!(initial.as_ref(), promotion_request(&spec, Lsn(16)).unwrap().as_ref());

        let mut mismatched = spec.clone();
        mismatched.spec.endpoint_id = Some("another-endpoint".into());
        assert_ne!(initial.as_ref(), promotion_request(&mismatched, Lsn(8)).unwrap().as_ref());
        mismatched.timeline_id = "ffffffffffffffffffffffffffffffff".parse().unwrap();
        assert!(validate_promotion_admission(&state, &mismatched).is_err());
    }

    #[test]
    fn promotion_request_orders_nested_keys_and_keeps_array_order() {
        let mut value: Value = serde_json::from_str(r#"{"z":0,"a":[{"q":1,"b":2},3,1]}"#).unwrap();
        order_request_keys(&mut value);
        assert_eq!(value.to_string(), r#"{"a":[{"b":2,"q":1},3,1],"z":0}"#);
    }

    #[test]
    fn admitted_promotion_blocks_cache_until_a_successful_terminal_result() {
        let (mut state, spec) = replica();
        let (tx, outcome) = watch::channel(PromoteState::NotPromoted);
        state.promote_state = Some(PromotionTask {
            request: promotion_request(&spec, Lsn(8)).unwrap(),
            outcome,
        });
        assert!(state.promotion_blocks_cache_tasks());
        tx.send_replace(PromoteState::Failed { error: "original state unknown".into() });
        assert!(state.promotion_blocks_cache_tasks());
        tx.send_replace(PromoteState::Completed {
            lsn_wait_time_ms: 1,
            pg_promote_time_ms: 1,
            reconfigure_time_ms: 1,
        });
        assert!(!state.promotion_blocks_cache_tasks());
    }

    #[test]
    fn shutdown_requires_the_original_role_or_confirmed_promotion() {
        use ComputeMode::{Primary, Replica, Static};

        let (mut state, spec) = replica();
        let modes = [Primary, Replica, Static(Lsn(8)), Static(Lsn(16))];
        for launched in modes {
            for configured in modes {
                assert_eq!(
                    state.verify_shutdown_role(launched, configured).is_ok(),
                    launched == configured
                );
            }
        }
        let (tx, outcome) = watch::channel(PromoteState::Completed {
            lsn_wait_time_ms: 1,
            pg_promote_time_ms: 1,
            reconfigure_time_ms: 1,
        });
        state.promote_state = Some(PromotionTask {
            request: promotion_request(&spec, Lsn(8)).unwrap(),
            outcome,
        });
        drop(tx); // 已发布的成功结果在原任务退出后仍然有效。
        for launched in modes {
            for configured in modes {
                assert_eq!(
                    state.verify_shutdown_role(launched, configured).is_ok(),
                    launched == Replica && configured == Primary
                );
            }
        }
    }

    #[test]
    fn shutdown_cannot_infer_a_role_from_an_unconfirmed_promotion() {
        let (mut state, spec) = replica();
        for failed in [false, true] {
            let (tx, outcome) = watch::channel(PromoteState::NotPromoted);
            state.promote_state = Some(PromotionTask {
                request: promotion_request(&spec, Lsn(8)).unwrap(),
                outcome,
            });
            if failed {
                tx.send_replace(PromoteState::Failed {
                    error: "lost response after promotion".into(),
                });
            }
            let check = || {
                for configured in [ComputeMode::Replica, ComputeMode::Primary] {
                    assert!(
                        state
                            .verify_shutdown_role(ComputeMode::Replica, configured)
                            .is_err()
                    );
                }
            };
            check();
            drop(tx);
            check();
        }
    }
}
