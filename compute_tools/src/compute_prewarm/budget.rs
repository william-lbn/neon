use super::metadata::Limit;
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{future::Future, time::Duration};
use tokio_postgres::Client;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(super) struct Identity {
    pub(super) vm_uid: String,
    pub(super) compute_id: String,
}

#[derive(Clone, Copy)]
pub(super) enum Policy {
    Legacy,
    Disabled,
    Managed {
        limit: Limit,
        lifetime: Duration,
        pg_boot_id: u64,
    },
}

#[derive(Deserialize)]
struct Observation {
    protocol_version: u32,
    scope: String,
    supported: bool,
    present: bool,
    instance: Option<Instance>,
    source: Option<Source>,
    envelope: Option<Envelope>,
    native_cost: Option<NativeCost>,
}

#[derive(Deserialize)]
struct Instance {
    vm_uid: String,
    compute_instance_id: String,
    pg_boot_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    runtime_document_sha256: String,
    resource_source_sha256: String,
    native_policy_sha256: String,
    envelope_wire_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    protocol_version: u32,
    enabled: bool,
    pg_private_reserve_bytes: String,
    compute_outside_reserve_bytes: String,
    metadata_decoded_max_bytes: String,
    metadata_encoded_max_bytes: String,
    decompress_window_max_bytes: String,
    workers_max: u32,
    batch_pages_max: u32,
    requests_per_second_max: u32,
    task_pages_max: u32,
    task_lifetime_ms_max: u32,
}

#[derive(Deserialize)]
struct NativeCost {
    protocol_version: u32,
    scope: String,
    supported: bool,
    reason_code: String,
    requires_original_private_base: bool,
    pg_private_required_bytes: Option<String>,
}

impl Envelope {
    fn wire_sha256(&self) -> Result<String> {
        let bounds = [
            decimal(&self.pg_private_reserve_bytes)?,
            decimal(&self.compute_outside_reserve_bytes)?,
            decimal(&self.metadata_decoded_max_bytes)?,
            decimal(&self.metadata_encoded_max_bytes)?,
            decimal(&self.decompress_window_max_bytes)?,
            self.workers_max.into(),
            self.batch_pages_max.into(),
            self.requests_per_second_max.into(),
            self.task_pages_max.into(),
            self.task_lifetime_ms_max.into(),
        ];
        ensure!(
            bounds.iter().all(|n| (*n > 0) == self.enabled),
            "inconsistent enabled prewarm bounds"
        );
        let wire = format!(
            "v1:{}:{}",
            u8::from(self.enabled),
            bounds.map(|n| n.to_string()).join(":")
        );
        let digest = ring::digest::digest(&ring::digest::SHA256, wire.as_bytes());
        Ok(digest.as_ref().iter().map(|b| format!("{b:02x}")).collect())
    }
}

fn decimal(value: &str) -> Result<u64> {
    let n: u64 = value.parse()?;
    ensure!(
        n.to_string() == value,
        "noncanonical native prewarm quantity"
    );
    Ok(n)
}

fn qualified(raw: &str, expected: &Identity, exporting: bool) -> Result<Policy> {
    let obs: Observation = serde_json::from_str(raw)?;
    ensure!(
        obs.protocol_version == 1 && obs.scope == "original_prewarm_static_envelope",
        "wrong native prewarm contract"
    );
    if !obs.present {
        ensure!(
            obs.instance.is_none()
                && obs.source.is_none()
                && obs.envelope.is_none()
                && obs.native_cost.is_none(),
            "absent native budget carries a different source"
        );
        return Ok(Policy::Disabled);
    }
    ensure!(obs.supported, "unsupported native prewarm contract");
    let who = obs.instance.context("missing prewarm instance")?;
    let pg_boot_id = decimal(&who.pg_boot_id)?;
    ensure!(
        who.vm_uid == expected.vm_uid
            && who.compute_instance_id == expected.compute_id
            && pg_boot_id > 0,
        "prewarm budget belongs to another instance"
    );
    let src = obs.source.context("missing original prewarm source")?;
    for h in [
        &src.runtime_document_sha256,
        &src.resource_source_sha256,
        &src.native_policy_sha256,
        &src.envelope_wire_sha256,
    ] {
        ensure!(
            h.len() == 64
                && h.bytes().any(|b| b != b'0')
                && h.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid native prewarm source digest"
        );
    }
    let e = obs.envelope.context("missing original prewarm budget")?;
    let c = obs.native_cost.context("missing native prewarm cost")?;
    ensure!(
        e.wire_sha256()? == src.envelope_wire_sha256,
        "original native prewarm budget wire digest differs"
    );
    ensure!(
        e.protocol_version == 1
            && c.protocol_version == 1
            && c.scope == "c_visible_prewarm_increment"
            && c.requires_original_private_base,
        "unsupported native prewarm accounting"
    );
    if !e.enabled || !c.supported {
        return Ok(Policy::Disabled);
    }
    let pg = decimal(
        c.pg_private_required_bytes
            .as_deref()
            .context("missing PG cost")?,
    )?;
    ensure!(
        c.reason_code == "ok"
            && pg > 0
            && e.workers_max > 0
            && e.batch_pages_max > 0
            && e.requests_per_second_max > 0
            && e.task_pages_max > 0
            && e.task_lifetime_ms_max > 0,
        "incomplete admitted native prewarm limits"
    );
    if pg > decimal(&e.pg_private_reserve_bytes)? {
        return Ok(Policy::Disabled);
    }
    let limit = Limit::managed(
        decimal(&e.metadata_decoded_max_bytes)?,
        decimal(&e.metadata_encoded_max_bytes)?,
        decimal(&e.decompress_window_max_bytes)?,
        decimal(&e.compute_outside_reserve_bytes)?,
        exporting,
    )?;
    Ok(match limit {
        Some(limit) => Policy::Managed {
            limit,
            lifetime: Duration::from_millis(e.task_lifetime_ms_max.into()),
            pg_boot_id,
        },
        None => Policy::Disabled,
    })
}

pub(super) async fn read(
    client: &Client,
    expected: Option<&Identity>,
    exporting: bool,
) -> Result<Policy> {
    let Some(expected) = expected else { return Ok(Policy::Legacy) };
    let exists: bool = client
        .query_one(
            "SELECT pg_catalog.to_regprocedure('neon.neon_lfc_prewarm_envelope()') IS NOT NULL",
            &[],
        )
        .await?
        .try_get(0)?;
    if !exists {
        return Ok(Policy::Disabled);
    }
    let raw: String = client
        .query_one("SELECT neon.neon_lfc_prewarm_envelope()::text", &[])
        .await?
        .try_get(0)?;
    qualified(&raw, expected, exporting)
}

/// Cancel admission at expiry and continue to own the original query and its cleanup.
pub(super) async fn run<T>(
    policy: Policy,
    token: &CancellationToken,
    operation: impl Future<Output = T>,
) -> T {
    let Policy::Managed { lifetime, .. } = policy else { return operation.await };
    tokio::pin!(operation);
    tokio::select! {
        biased;
        result = &mut operation => result,
        _ = tokio::time::sleep(lifetime) => { token.cancel(); operation.await }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn bind(v: &mut Value) {
        let envelope: Envelope = serde_json::from_value(v["envelope"].clone()).unwrap();
        v["source"]["envelope_wire_sha256"] = json!(envelope.wire_sha256().unwrap());
    }

    fn original() -> (Identity, Value) {
        let identity = Identity {
            vm_uid: "vm-original".into(),
            compute_id: "compute-original".into(),
        };
        let hash = "a".repeat(64);
        let mut observation = json!({"protocol_version":1,"scope":"original_prewarm_static_envelope","supported":true,"present":true,
            "instance":{"vm_uid":identity.vm_uid,"compute_instance_id":identity.compute_id,"pg_boot_id":"109"},
            "source":{"runtime_document_sha256":hash,"resource_source_sha256":hash,"native_policy_sha256":hash,"envelope_wire_sha256":hash},
            "envelope":{"protocol_version":1,"enabled":true,"pg_private_reserve_bytes":"65536","compute_outside_reserve_bytes":"33554432",
              "metadata_decoded_max_bytes":"65540","metadata_encoded_max_bytes":"65536","decompress_window_max_bytes":"2097152",
              "workers_max":1,"batch_pages_max":16,"requests_per_second_max":32,"task_pages_max":64,"task_lifetime_ms_max":1000},
            "native_cost":{"protocol_version":1,"scope":"c_visible_prewarm_increment","supported":true,"reason_code":"ok",
              "requires_original_private_base":true,"pg_private_required_bytes":"65536"}});
        bind(&mut observation);
        (identity, observation)
    }

    #[test]
    fn original_readback_admits_both_directions_within_the_same_reserve() {
        let (id, v) = original();
        for export in [false, true] {
            assert!(matches!(
                qualified(&v.to_string(), &id, export).unwrap(),
                Policy::Managed { .. }
            ));
        }
    }

    #[test]
    fn old_or_insufficient_static_budgets_never_open_the_managed_path() {
        let (id, v) = original();
        let absent = json!({"protocol_version":1,"scope":"original_prewarm_static_envelope","supported":true,"present":false,
            "instance":null,"source":null,"envelope":null,"native_cost":null});
        assert!(matches!(
            qualified(&absent.to_string(), &id, false).unwrap(),
            Policy::Disabled
        ));
        for (key, value) in [
            ("pg_private_reserve_bytes", json!("65535")),
            ("compute_outside_reserve_bytes", json!("1")),
            ("decompress_window_max_bytes", json!("1023")),
        ] {
            let mut v = v.clone();
            v["envelope"][key] = value;
            bind(&mut v);
            assert!(matches!(
                qualified(&v.to_string(), &id, false).unwrap(),
                Policy::Disabled
            ));
        }
    }

    #[test]
    fn wrong_instance_scope_digest_rate_or_malformed_bounds_are_refused() {
        let (id, v) = original();
        for (path, value) in [
            ("/instance/vm_uid", json!("later")),
            ("/instance/pg_boot_id", json!("0")),
            ("/source/envelope_wire_sha256", json!("b".repeat(64))),
            ("/envelope/requests_per_second_max", json!(0)),
            ("/native_cost/scope", json!("physical_release")),
            ("/envelope/metadata_encoded_max_bytes", json!("019")),
        ] {
            let mut v = v.clone();
            *v.pointer_mut(path).unwrap() = value;
            assert!(qualified(&v.to_string(), &id, false).is_err(), "{path}");
        }
    }

    #[tokio::test]
    async fn expired_budget_keeps_original_cleanup_attached() {
        let (id, mut v) = original();
        v["envelope"]["task_lifetime_ms_max"] = json!(2);
        bind(&mut v);
        let p = qualified(&v.to_string(), &id, false).unwrap();
        let token = CancellationToken::new();
        let cleaned = run(p, &token, async {
            token.cancelled().await;
            tokio::task::yield_now().await;
            "original cleanup completed"
        })
        .await;
        assert_eq!(cleaned, "original cleanup completed");
    }

    #[tokio::test]
    async fn compressed_export_and_readback_use_exact_byte_bounds() {
        use crate::compute_prewarm::metadata::{decode, encode, Read};
        let token = CancellationToken::new();
        let limit = Limit::managed(4100, 4096, 2 << 20, 32 << 20, true)
            .unwrap()
            .unwrap();
        let Read::Ready(frame)=encode(&vec![42;4096],limit,&token).await.unwrap() else { panic!("missing export") };
        let Read::Ready(raw)=decode(&frame,limit,&token).await.unwrap() else { panic!("missing readback") };
        assert_eq!(raw, vec![42; 4096]);
        assert!(matches!(
            encode(&vec![0; 4097], limit, &token).await.unwrap(),
            Read::TooLarge
        ));
        let tiny = Limit::managed(4100, 1, 2 << 20, 32 << 20, true)
            .unwrap()
            .unwrap();
        assert!(matches!(
            encode(&raw, tiny, &token).await.unwrap(),
            Read::TooLarge
        ));
        token.cancel();
        assert!(matches!(
            encode(&raw, limit, &token).await.unwrap(),
            Read::Cancelled
        ));
    }
}
