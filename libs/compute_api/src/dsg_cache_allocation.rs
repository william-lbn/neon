//! 原 Owner 的缓存分配子步骤。原生目标/同步退出不构成物理释放许可。
use crate::dsg_control::{DsgInstanceIdentity, DsgOperationKey, DsgUint64, validate_id};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DsgLfcAllocationRequest {
    pub protocol_version: u32,
    pub key: DsgOperationKey,
    pub step_ordinal: DsgUint64,
    pub expected_capacity_generation: DsgUint64,
    pub expected_lfc_generation: DsgUint64,
    pub expected_lfc_sequence: DsgUint64,
    pub from_limit_bytes: DsgUint64,
    pub to_limit_bytes: DsgUint64,
    pub allocation_plan_sha256: String,
    pub budget_commitment_id: String,
    pub deadline_unix_ms: DsgUint64,
}

impl DsgLfcAllocationRequest {
    pub fn context_sha256(&self) -> Result<String> {
        self.validate()?;
        crate::dsg_control::canonical_context_sha256(self)
    }
    pub fn validate(&self) -> Result<()> {
        self.key.validate()?;
        validate_id(&self.budget_commitment_id, "allocation budget")?;
        ensure!(
            self.protocol_version == 1
                && self.step_ordinal.get() != 0
                && self.expected_capacity_generation.get() != 0
                && self.deadline_unix_ms.get() != 0
                && self.allocation_plan_sha256.len() == 64
                && self
                    .allocation_plan_sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                && self.from_limit_bytes.get() <= i64::MAX as u64
                && self.to_limit_bytes.get() <= i64::MAX as u64
                && self.from_limit_bytes.get() % (1 << 20) == 0
                && self.to_limit_bytes.get() % (1 << 20) == 0,
            "invalid original LFC allocation request"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DsgLfcAllocationObservation {
    pub pg_boot_id: DsgUint64,
    pub capacity_generation: DsgUint64,
    pub issuer_floor_epoch: DsgUint64,
    pub lfc_generation: DsgUint64,
    pub lfc_sequence: DsgUint64,
    pub shared_limit_bytes: DsgUint64,
    pub max_bytes: DsgUint64,
    pub chunk_bytes: DsgUint64,
    pub controlled: bool,
    pub prewarm_active: bool,
    pub descriptor_references: DsgUint64,
    pub descriptor_tracking_complete: bool,
    pub synchronous_operations: DsgUint64,
    pub synchronous_io_scopes: DsgUint64,
    pub synchronous_tracking_complete: bool,
    pub original_current: bool,
    pub release_authorized: bool,
    pub kernel_release_proven: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DsgLfcAllocationResponse {
    pub protocol_version: u32,
    pub disposition: String,
    pub phase: String,
    #[serde(deserialize_with = "required_optional")]
    pub original: Option<DsgLfcAllocationRequest>,
    #[serde(deserialize_with = "required_optional")]
    pub requested: Option<DsgLfcAllocationRequest>,
    pub observed: DsgLfcAllocationObservation,
    pub context_format: String,
    #[serde(deserialize_with = "required_optional")]
    pub original_context_sha256: Option<String>,
    #[serde(deserialize_with = "required_optional")]
    pub requested_context_sha256: Option<String>,
}

fn required_optional<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

impl DsgLfcAllocationResponse {
    pub fn validate_for(&self, bound: &DsgInstanceIdentity) -> Result<()> {
        validate_id(&bound.vm_uid, "VM")?;
        validate_id(&bound.compute_instance_id, "Compute")?;
        ensure!(
            bound.pg_boot_id.get() != 0,
            "LFC bound boot must be nonzero"
        );
        let o = &self.observed;
        ensure!(
            self.protocol_version == 1
                && self.context_format == "postgres_jsonb_out_ascii_v1"
                && o.pg_boot_id == bound.pg_boot_id
                && o.capacity_generation.get() != 0
                && o.shared_limit_bytes <= o.max_bytes
                && o.max_bytes.get() <= i64::MAX as u64
                && o.max_bytes.get() % (1 << 20) == 0
                && o.shared_limit_bytes.get() % (1 << 20) == 0
                && o.chunk_bytes.get() >= 8192
                && o.chunk_bytes.get().is_power_of_two()
                && o.shared_limit_bytes.get() % o.chunk_bytes.get() == 0
                && !o.release_authorized
                && !o.kernel_release_proven,
            "LFC observation changed original boot or claims physical release"
        );
        ensure!(
            matches!(
                self.disposition.as_str(),
                "observed"
                    | "applied"
                    | "replayed"
                    | "unconfirmed"
                    | "conflict"
                    | "busy"
                    | "not_found"
                    | "stale"
                    | "deadline_expired"
                    | "rejected"
            ),
            "unknown LFC disposition"
        );
        if self.disposition == "observed" {
            ensure!(
                self.requested.is_none(),
                "state response unexpectedly selected an execution request"
            );
        } else {
            let request = self
                .requested
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("missing selected LFC request"))?;
            request.validate()?;
            ensure!(
                &request.key.instance == bound,
                "selected LFC response changed original instance"
            );
        }
        for (request, digest) in [
            (&self.original, &self.original_context_sha256),
            (&self.requested, &self.requested_context_sha256),
        ] {
            if let Some(request) = request {
                let expected = request.context_sha256()?;
                ensure!(
                    digest.as_deref() == Some(expected.as_str()),
                    "native LFC canonical context differs"
                );
            } else {
                ensure!(digest.is_none(), "LFC hash without original intent");
            }
        }
        match self.phase.as_str() {
            "none" => ensure!(
                self.original.is_none() && !o.controlled && !o.original_current,
                "empty LFC record claims control"
            ),
            "bootstrap_closed" => ensure!(
                self.original.is_none()
                    && o.controlled
                    && !o.original_current
                    && o.shared_limit_bytes.get() == 0
                    && !o.prewarm_active,
                "cold cache is not an applied allocation or release"
            ),
            "applied" | "unconfirmed" => {
                let original = self
                    .original
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("missing original LFC intent"))?;
                original.validate()?;
                ensure!(
                    &original.key.instance == bound && o.controlled,
                    "LFC record changed original binding"
                );
                ensure!(
                    self.phase == "applied" || !o.original_current,
                    "unknown LFC record claims current result"
                );
            }
            _ => anyhow::bail!("unknown LFC phase"),
        }
        ensure!(
            !matches!(self.disposition.as_str(), "applied" | "replayed")
                || self.phase == "applied" && self.original.is_some(),
            "LFC success lacks original record"
        );
        Ok(())
    }

    pub fn validate_request(&self, request: &DsgLfcAllocationRequest) -> Result<()> {
        self.validate_for(&request.key.instance)?;
        ensure!(
            self.requested.as_ref() == Some(request),
            "response belongs to another original LFC intent"
        );
        Ok(())
    }

    pub fn applied_for(&self, request: &DsgLfcAllocationRequest) -> bool {
        self.validate_for(&request.key.instance).is_ok()
            && (self.disposition == "observed" || self.requested.as_ref() == Some(request))
            && self.original.as_ref() == Some(request)
            && self.phase == "applied"
            && self.observed.original_current
            && self.observed.shared_limit_bytes == request.to_limit_bytes
            && self.observed.issuer_floor_epoch >= request.key.issuer_epoch
            && self.observed.capacity_generation >= request.expected_capacity_generation
            && matches!(
                self.disposition.as_str(),
                "observed" | "applied" | "replayed"
            )
    }

    pub fn synchronous_exit_for(&self, request: &DsgLfcAllocationRequest) -> bool {
        let o = &self.observed;
        request.to_limit_bytes.get() == 0
            && self.applied_for(request)
            && !o.prewarm_active
            && o.descriptor_tracking_complete
            && o.descriptor_references.get() == 0
            && o.synchronous_tracking_complete
            && o.synchronous_operations.get() == 0
            && o.synchronous_io_scopes.get() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request() -> DsgLfcAllocationRequest {
        serde_json::from_value(json!({
            "protocol_version":1,
            "key":{"instance":{"vm_uid":"vm","compute_instance_id":"compute","pg_boot_id":"1"},
                   "issuer_epoch":"1","revision":"2","operation_id":{"high":"3","low":"4"}},
            "step_ordinal":"5","expected_capacity_generation":"1","expected_lfc_generation":"0",
            "expected_lfc_sequence":"0","from_limit_bytes":"33554432","to_limit_bytes":"0",
            "allocation_plan_sha256":"a".repeat(64),"budget_commitment_id":"original-budget","deadline_unix_ms":"12345"
        })).unwrap()
    }

    fn response(r: &DsgLfcAllocationRequest) -> DsgLfcAllocationResponse {
        serde_json::from_value(json!({
            "protocol_version":1,"disposition":"applied","phase":"applied","original":r,"requested":r,
            "context_format":"postgres_jsonb_out_ascii_v1","original_context_sha256":r.context_sha256().unwrap(),
            "requested_context_sha256":r.context_sha256().unwrap(),
            "observed":{"pg_boot_id":"1","capacity_generation":"1","issuer_floor_epoch":"1",
                        "lfc_generation":"1","lfc_sequence":"1","shared_limit_bytes":"0","max_bytes":"67108864",
                        "chunk_bytes":"1048576","controlled":true,"prewarm_active":false,
                        "descriptor_references":"0","descriptor_tracking_complete":true,
                        "synchronous_operations":"0","synchronous_io_scopes":"0","synchronous_tracking_complete":true,
                        "original_current":true,"release_authorized":false,"kernel_release_proven":false}
        })).unwrap()
    }

    #[test]
    fn strict_wire_requires_explicit_zero_and_selected_original() {
        let r = request();
        r.validate().unwrap();
        let mut raw = serde_json::to_value(&r).unwrap();
        raw.as_object_mut()
            .unwrap()
            .remove("expected_lfc_generation");
        assert!(serde_json::from_value::<DsgLfcAllocationRequest>(raw).is_err());
        let mut raw = serde_json::to_value(response(&r)).unwrap();
        raw.as_object_mut().unwrap().remove("requested");
        assert!(serde_json::from_value::<DsgLfcAllocationResponse>(raw).is_err());
        let mut raw = serde_json::to_value(response(&r)).unwrap();
        raw["observed"]
            .as_object_mut()
            .unwrap()
            .remove("release_authorized");
        assert!(serde_json::from_value::<DsgLfcAllocationResponse>(raw).is_err());
    }

    #[test]
    fn original_installation_and_sync_exit_are_separate_facts() {
        let r = request();
        let good = response(&r);
        assert!(good.applied_for(&r));
        assert!(good.synchronous_exit_for(&r));
        let mut f = good.clone();
        f.observed.synchronous_io_scopes = DsgUint64::new(1);
        assert!(f.applied_for(&r));
        assert!(!f.synchronous_exit_for(&r));
        let mut f = good.clone();
        f.observed.descriptor_references = DsgUint64::new(1);
        assert!(f.applied_for(&r));
        assert!(!f.synchronous_exit_for(&r));
        let mut f = good.clone();
        f.observed.prewarm_active = true;
        assert!(f.applied_for(&r));
        assert!(!f.synchronous_exit_for(&r));
        let mut f = good;
        f.observed.synchronous_tracking_complete = false;
        assert!(!f.synchronous_exit_for(&r));
    }

    #[test]
    fn successor_and_other_budget_cannot_supply_original_completion() {
        let r = request();
        let good = response(&r);
        let mut f = good.clone();
        f.original.as_mut().unwrap().step_ordinal = DsgUint64::new(6);
        assert!(!f.applied_for(&r));
        let mut f = good.clone();
        f.original.as_mut().unwrap().budget_commitment_id = "other".into();
        assert!(!f.applied_for(&r));
        let mut f = good.clone();
        f.requested.as_mut().unwrap().step_ordinal = DsgUint64::new(6);
        assert!(f.validate_request(&r).is_err());
        assert!(!f.applied_for(&r));
        let mut f = good;
        f.phase = "unconfirmed".into();
        assert!(!f.applied_for(&r));
    }

    #[test]
    fn native_metadata_cannot_claim_physical_or_normal_release() {
        let r = request();
        let mut f = response(&r);
        f.observed.release_authorized = true;
        assert!(f.validate_for(&r.key.instance).is_err());
        f.observed.release_authorized = false;
        f.observed.kernel_release_proven = true;
        assert!(f.validate_for(&r.key.instance).is_err());
        f.observed.kernel_release_proven = false;
        f.observed.chunk_bytes = DsgUint64::new(0);
        assert!(f.validate_for(&r.key.instance).is_err());
    }
}
