//! 同一原 PG Snapshot 的页型分域事实；known=false不是零，也不是释放许可。
use crate::dsg_control::{DsgInstanceIdentity, DsgUint64};
use crate::dsg_state::{DsgArrayKind, DsgSnapshot};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

fn required_nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> std::result::Result<Option<T>, D::Error> {
    Option::<T>::deserialize(d)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DsgRegionProviderFact {
    pub array: DsgArrayKind,
    pub provider: String,
    pub granule_bytes: DsgUint64,
    pub backing_device: DsgUint64,
    pub backing_inode: DsgUint64,
    pub backing_present: bool,
    pub identity_verified: bool,
    pub mapping_noreserve: bool,
    pub system_errno: i32,
    pub allocated_bytes_known: bool,
    #[serde(deserialize_with = "required_nullable")]
    pub allocated_bytes: Option<DsgUint64>,
    pub reserved_bytes_known: bool,
    #[serde(deserialize_with = "required_nullable")]
    pub reserved_bytes: Option<DsgUint64>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DsgProviderCost {
    pub minimum_buffers: u32,
    pub main_is_hugetlb: bool,
    pub normal_main_and_arrays_upper_bytes: DsgUint64,
    pub hugetlb_main_and_arrays_upper_bytes: DsgUint64,
    pub arrays: Vec<DsgRegionProviderFact>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DsgProviderCostResponse {
    pub protocol_version: u32,
    pub vm_shrink_permit: bool,
    pub supported: bool,
    pub provider_cost_api_version: u32,
    #[serde(deserialize_with = "required_nullable")]
    pub observed: Option<DsgSnapshot>,
    #[serde(deserialize_with = "required_nullable")]
    pub cost: Option<DsgProviderCost>,
}
impl DsgProviderCostResponse {
    pub fn validate_for(&self, bound: &DsgInstanceIdentity) -> Result<()> {
        ensure!(
            self.protocol_version == 1 && !self.vm_shrink_permit,
            "provider cost is not a VM permit"
        );
        if let Some(s) = &self.observed {
            s.validate()?;
            ensure!(&s.instance == bound, "provider cost changed PG boot");
        }
        if !self.supported {
            ensure!(
                self.provider_cost_api_version == 0 && self.cost.is_none(),
                "unsupported provider cost must remain absent"
            );
            return Ok(());
        }
        ensure!(
            self.provider_cost_api_version == 1,
            "unsupported provider cost ABI"
        );
        let s = self
            .observed
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("provider cost has no original snapshot"))?;
        let cost = self
            .cost
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("provider cost absent"))?;
        ensure!(
            cost.minimum_buffers >= 16
                && cost.minimum_buffers <= s.low_buffers
                && cost.arrays.len() == 4,
            "provider minimum or arrays changed"
        );
        let mut normal = 0u64;
        let mut huge = 0u64;
        for (i, a) in cost.arrays.iter().enumerate() {
            let native = &s.arrays[i];
            ensure!(
                a.array == native.array
                    && a.granule_bytes.get() >= 4096
                    && a.granule_bytes.get().is_power_of_two()
                    && a.system_errno >= 0
                    && a.allocated_bytes_known == a.allocated_bytes.is_some()
                    && a.reserved_bytes_known == a.reserved_bytes.is_some(),
                "provider facts lost exact identity or unknown state"
            );
            ensure!(
                !a.identity_verified
                    || a.backing_present
                        && a.backing_device.get() != 0
                        && a.backing_inode.get() != 0,
                "provider inode is not verified"
            );
            let sum = match a.provider.as_str() {
                "normal" => {
                    ensure!(
                        !a.mapping_noreserve,
                        "normal provider cannot claim hugetlb reservation mode"
                    );
                    &mut normal
                }
                "hugetlb" => {
                    ensure!(
                        a.granule_bytes.get() >= 2 * 1024 * 1024,
                        "hugetlb granule is not a huge page"
                    );
                    &mut huge
                }
                _ => anyhow::bail!("unknown provider"),
            };
            *sum = sum
                .checked_add(native.committed_upper_bytes.get())
                .ok_or_else(|| anyhow::anyhow!("provider cost overflow"))?;
        }
        let n = cost.normal_main_and_arrays_upper_bytes.get();
        let h = cost.hugetlb_main_and_arrays_upper_bytes.get();
        ensure!(
            n >= normal && h >= huge && n.checked_add(h).is_some() && n - normal + h - huge > 0,
            "provider cost omitted fixed main or array responsibility"
        );
        if !cost.main_is_hugetlb {
            ensure!(h == huge, "normal main cannot hide extra huge main cost");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> DsgProviderCostResponse {
        let base: crate::dsg_state::DsgControlResponse =
            serde_json::from_str(include_str!("../testdata/dsg_response_v1.json")).unwrap();
        let mut total = 1 << 20;
        let arrays = base
            .observed
            .arrays
            .iter()
            .map(|a| {
                total += a.committed_upper_bytes.get();
                DsgRegionProviderFact {
                    array: a.array,
                    provider: "normal".into(),
                    granule_bytes: DsgUint64::new(4096),
                    backing_device: DsgUint64::new(0),
                    backing_inode: DsgUint64::new(0),
                    backing_present: false,
                    identity_verified: false,
                    mapping_noreserve: false,
                    system_errno: 0,
                    allocated_bytes_known: false,
                    allocated_bytes: None,
                    reserved_bytes_known: false,
                    reserved_bytes: None,
                }
            })
            .collect();
        DsgProviderCostResponse {
            protocol_version: 1,
            vm_shrink_permit: false,
            supported: true,
            provider_cost_api_version: 1,
            cost: Some(DsgProviderCost {
                minimum_buffers: 16,
                main_is_hugetlb: false,
                normal_main_and_arrays_upper_bytes: DsgUint64::new(total),
                hugetlb_main_and_arrays_upper_bytes: DsgUint64::new(0),
                arrays,
            }),
            observed: Some(base.observed),
        }
    }
    #[test]
    fn provider_cost_keeps_unknowns_and_minimum_without_vm_permission() {
        let value = fixture();
        let bound = value.observed.as_ref().unwrap().instance.clone();
        value.validate_for(&bound).unwrap();
        let raw = serde_json::to_string(&value).unwrap();
        assert!(raw.contains("\"allocated_bytes\":null"));
        for bad in [
            raw.replace("\"allocated_bytes\":null", "\"allocated_bytes\":\"0\""),
            raw.replace(",\"reserved_bytes\":null", ""),
            raw.replace(
                "\"supported\":true",
                "\"supported\":true,\"supported\":false",
            ),
        ] {
            match serde_json::from_str::<DsgProviderCostResponse>(&bad) {
                Ok(f) => assert!(f.validate_for(&bound).is_err()),
                Err(_) => {}
            }
        }
        let mut bad = value.clone();
        bad.cost.as_mut().unwrap().minimum_buffers = bad.observed.as_ref().unwrap().low_buffers + 1;
        assert!(bad.validate_for(&bound).is_err());
        let mut bad = value.clone();
        bad.vm_shrink_permit = true;
        assert!(bad.validate_for(&bound).is_err());
        let mut bad = value.clone();
        bad.observed.as_mut().unwrap().instance.pg_boot_id = DsgUint64::new(17);
        assert!(bad.validate_for(&bound).is_err());
    }
    #[test]
    fn provider_cost_separates_huge_main_and_arrays_and_unsupported() {
        let mut value = fixture();
        let bound = value.observed.as_ref().unwrap().instance.clone();
        let size = value.observed.as_ref().unwrap().arrays[0]
            .committed_upper_bytes
            .get();
        let c = value.cost.as_mut().unwrap();
        c.arrays[0].provider = "hugetlb".into();
        c.arrays[0].granule_bytes = DsgUint64::new(2 << 20);
        c.normal_main_and_arrays_upper_bytes =
            DsgUint64::new(c.normal_main_and_arrays_upper_bytes.get() - size);
        c.hugetlb_main_and_arrays_upper_bytes = DsgUint64::new(size);
        value.validate_for(&bound).unwrap();
        let mut bad = value.clone();
        bad.cost
            .as_mut()
            .unwrap()
            .hugetlb_main_and_arrays_upper_bytes = DsgUint64::new(0);
        assert!(bad.validate_for(&bound).is_err());
        let mut unsupported = value.clone();
        unsupported.supported = false;
        unsupported.provider_cost_api_version = 0;
        unsupported.cost = None;
        unsupported.validate_for(&bound).unwrap();
        unsupported.cost = value.cost;
        assert!(unsupported.validate_for(&bound).is_err());
    }
}
