//! 原生任务退出和原始页面响应分别核验。两种回执均不授予资源降限。
use anyhow::{Result, bail, ensure};
use serde::Deserialize;

#[derive(Clone)]
pub(super) struct Ticket(String);

impl Ticket {
    pub(super) fn parse(value: String) -> Result<Self> {
        let bytes = value.as_bytes();
        ensure!(
            bytes.len() == 81
                && bytes[16] == b':'
                && bytes.iter().enumerate().all(|(index, byte)| {
                    index == 16 || byte.is_ascii_digit() || (b'a'..=b'f').contains(byte)
                })
                && bytes[..16].iter().any(|byte| *byte != b'0'),
            "invalid original LFC prewarm ticket"
        );
        Ok(Self(value))
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Reserved,
    Preparing,
    Running,
    Stopped,
    Retained,
    Superseded,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Counters {
    total_pages: u32,
    prewarmed_pages: u32,
    skipped_pages: u32,
    active_workers: u32,
}

fn required_counters<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Counters>, D::Error> {
    Option::<Counters>::deserialize(deserializer)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    version: u8,
    scope: String,
    release_authorized: bool,
    ticket: String,
    state: Phase,
    quiescent: bool,
    #[serde(deserialize_with = "required_counters")]
    counters: Option<Counters>,
}

impl Receipt {
    pub(super) fn parse(value: &str, ticket: &Ticket) -> Result<Self> {
        ensure!(value.len() <= 4096, "oversized original LFC task receipt");
        let receipt: Self = serde_json::from_str(value)?;
        ensure!(
            receipt.version == 2
                && receipt.scope == "original_prewarmer_task"
                && !receipt.release_authorized
                && receipt.ticket == ticket.as_str(),
            "original LFC task receipt scope or identity differs"
        );
        let stopped = matches!(receipt.state, Phase::Stopped | Phase::Superseded);
        ensure!(
            receipt.quiescent == stopped,
            "contradictory LFC task exit state"
        );
        match receipt.state {
            Phase::Reserved | Phase::Preparing | Phase::Superseded => {
                ensure!(
                    receipt.counters.is_none(),
                    "LFC task borrowed foreign counters"
                );
            }
            Phase::Running => ensure!(receipt.counters.is_some(), "missing LFC task counters"),
            Phase::Stopped | Phase::Retained => {}
        }
        if let Some(counts) = &receipt.counters {
            ensure!(
                u64::from(counts.prewarmed_pages) + u64::from(counts.skipped_pages)
                    <= u64::from(counts.total_pages)
                    && counts.active_workers <= 8
                    && (counts.active_workers == 0) == stopped,
                "invalid original LFC task counters or worker exit"
            );
        }
        Ok(receipt)
    }

    pub(super) fn require_quiescent(&self) -> Result<()> {
        ensure!(
            self.quiescent,
            "original LFC prewarm task exit remains unconfirmed"
        );
        Ok(())
    }

    /// 正常结束必须使用执行 SQL 直接冻结的原计数。新任务接替后的票据只
    /// 能确认退出，不能用于重建 Completed；没有开始资源的原预约可跳过。
    pub(super) fn completion(&self) -> Result<Option<(i32, i32, i32)>> {
        self.require_quiescent()?;
        if self.state != Phase::Stopped {
            bail!("original LFC completion counters are no longer available");
        }
        self.counters
            .as_ref()
            .map(|counts| {
                ensure!(
                    u64::from(counts.prewarmed_pages) + u64::from(counts.skipped_pages)
                        == u64::from(counts.total_pages),
                    "original LFC task stopped before processing its complete prefix"
                );
                Ok((
                    counts.total_pages.try_into()?,
                    counts.prewarmed_pages.try_into()?,
                    counts.skipped_pages.try_into()?,
                ))
            })
            .transpose()
    }
}

fn required_acknowledged_pages<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<u32>, D::Error> {
    Option::<u32>::deserialize(deserializer)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PageResponses {
    version: u8,
    scope: String,
    release_authorized: bool,
    ticket: String,
    #[serde(deserialize_with = "required_acknowledged_pages")]
    acknowledged_pages: Option<u32>,
}

pub(super) fn parse_page_responses(
    value: &str,
    ticket: &Ticket,
    total: u32,
) -> Result<Option<u32>> {
    ensure!(value.len() <= 4096, "oversized original LFC page receipt");
    let receipt: PageResponses = serde_json::from_str(value)?;
    ensure!(
        receipt.version == 1
            && receipt.scope == "original_prewarm_page_responses"
            && !receipt.release_authorized
            && receipt.ticket == ticket.as_str(),
        "original LFC page receipt scope or identity differs"
    );
    ensure!(
        receipt.acknowledged_pages.is_none_or(|pages| pages <= total),
        "original LFC response count exceeds the task page count"
    );
    Ok(receipt.acknowledged_pages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn ticket() -> Ticket {
        Ticket::parse(format!("0000000000000001:{}", "a".repeat(64))).unwrap()
    }

    fn page_responses() -> Value {
        json!({"version":1,"scope":"original_prewarm_page_responses","release_authorized":false,
            "ticket":ticket().as_str(),"acknowledged_pages":7})
    }

    #[test]
    fn page_responses_distinguish_confirmed_zero_and_unknown() {
        let mut response = page_responses();
        assert_eq!(
            parse_page_responses(&response.to_string(), &ticket(), 7).unwrap(),
            Some(7)
        );
        response["acknowledged_pages"] = json!(0);
        assert_eq!(
            parse_page_responses(&response.to_string(), &ticket(), 7).unwrap(),
            Some(0)
        );
        response["acknowledged_pages"] = Value::Null;
        assert_eq!(
            parse_page_responses(&response.to_string(), &ticket(), 7).unwrap(),
            None
        );
    }

    #[test]
    fn page_responses_reject_stale_authorized_and_impossible_receipts() {
        for (field, replacement) in [
            ("version", json!(2)),
            ("scope", json!("original_prewarmer_task")),
            ("ticket", json!(format!("0000000000000002:{}", "a".repeat(64)))),
            ("release_authorized", json!(true)),
            ("acknowledged_pages", json!(8)),
            ("acknowledged_pages", json!(-1)),
        ] {
            let mut response = page_responses();
            response[field] = replacement;
            assert!(parse_page_responses(&response.to_string(), &ticket(), 7).is_err(), "{field}");
        }
    }

    #[test]
    fn page_responses_reject_missing_duplicate_and_extra_fields() {
        let mut response = page_responses();
        response.as_object_mut().unwrap().remove("acknowledged_pages");
        assert!(parse_page_responses(&response.to_string(), &ticket(), 7).is_err());
        let value = page_responses().to_string();
        let truncated = value.strip_suffix('}').unwrap();
        for extra in [r#","acknowledged_pages":7}"#, r#","quiescent":true}"#] {
            assert!(parse_page_responses(&format!("{truncated}{extra}"), &ticket(), 7).is_err());
        }
    }

    fn stopped() -> Value {
        json!({"version":2,"scope":"original_prewarmer_task","release_authorized":false,
            "ticket":ticket().as_str(),"state":"stopped","quiescent":true,
            "counters":{"total_pages":7,"prewarmed_pages":3,"skipped_pages":4,"active_workers":0}})
    }

    #[test]
    fn original_result_and_zero_resource_skip() {
        assert_eq!(
            Receipt::parse(&stopped().to_string(), &ticket())
                .unwrap()
                .completion()
                .unwrap(),
            Some((7, 3, 4))
        );
        let mut value = stopped();
        value["counters"] = Value::Null;
        assert_eq!(
            Receipt::parse(&value.to_string(), &ticket())
                .unwrap()
                .completion()
                .unwrap(),
            None
        );
    }

    #[test]
    fn superseded_ticket_proves_only_its_own_exit() {
        let mut value = stopped();
        value["state"] = json!("superseded");
        assert!(Receipt::parse(&value.to_string(), &ticket()).is_err());
        value["counters"] = Value::Null;
        let receipt = Receipt::parse(&value.to_string(), &ticket()).unwrap();
        assert!(receipt.require_quiescent().is_ok());
        assert!(receipt.completion().is_err());
    }

    #[test]
    fn partial_stopped_task_proves_exit_without_claiming_completion() {
        let mut value = stopped();
        value["counters"]["skipped_pages"] = json!(1);
        let receipt = Receipt::parse(&value.to_string(), &ticket()).unwrap();
        assert!(receipt.require_quiescent().is_ok());
        assert!(receipt.completion().is_err());
    }

    #[test]
    fn unknown_and_retained_never_claim_cancellation() {
        for phase in ["reserved", "preparing", "running", "retained"] {
            let mut value = stopped();
            value["state"] = json!(phase);
            value["quiescent"] = json!(false);
            if matches!(phase, "reserved" | "preparing" | "retained") {
                value["counters"] = Value::Null;
            } else {
                value["counters"]["active_workers"] = json!(1);
            }
            let receipt = Receipt::parse(&value.to_string(), &ticket()).unwrap();
            assert!(receipt.require_quiescent().is_err());
        }
        let mut unknown = stopped();
        unknown["state"] = json!("unknown");
        assert!(Receipt::parse(&unknown.to_string(), &ticket()).is_err());
    }

    #[test]
    fn wrong_identity_protocol_and_release_grant_rejected() {
        for (key, replacement) in [
            ("version", json!(1)),
            ("scope", json!("host")),
            (
                "ticket",
                json!(format!("0000000000000002:{}", "a".repeat(64))),
            ),
            ("release_authorized", json!(true)),
            ("quiescent", json!(false)),
        ] {
            let mut value = stopped();
            value[key] = replacement;
            assert!(Receipt::parse(&value.to_string(), &ticket()).is_err());
        }
    }

    #[test]
    fn counter_overflow_negative_and_live_worker_rejected() {
        for (key, replacement) in [
            ("prewarmed_pages", json!(u32::MAX)),
            ("skipped_pages", json!(-1)),
            ("active_workers", json!(1)),
            ("total_pages", json!(u64::MAX)),
        ] {
            let mut value = stopped();
            value["counters"][key] = replacement;
            assert!(Receipt::parse(&value.to_string(), &ticket()).is_err());
        }
        let mut value = stopped();
        value["counters"]["total_pages"] = json!(u32::MAX);
        assert!(
            Receipt::parse(&value.to_string(), &ticket())
                .unwrap()
                .completion()
                .is_err()
        );
    }

    #[test]
    fn oversized_duplicate_and_extra_fields_rejected() {
        let raw = stopped().to_string();
        assert!(Receipt::parse(&(" ".repeat(4096) + &raw), &ticket()).is_err());
        assert!(Receipt::parse(&raw.replacen('{', "{\"version\":2,", 1), &ticket()).is_err());
        let mut value = stopped();
        value["resource_release"] = json!(true);
        assert!(Receipt::parse(&value.to_string(), &ticket()).is_err());
        value = stopped();
        value["counters"]["other"] = json!(0);
        assert!(Receipt::parse(&value.to_string(), &ticket()).is_err());
        value = stopped();
        value.as_object_mut().unwrap().remove("counters");
        assert!(Receipt::parse(&value.to_string(), &ticket()).is_err());
    }

    #[test]
    fn strict_nonzero_lowercase_ticket_shape() {
        for raw in [
            String::new(),
            format!("0000000000000000:{}", "a".repeat(64)),
            format!("0000000000000001:{}", "A".repeat(64)),
            format!("0000000000000001/{}", "a".repeat(64)),
            format!("0000000000000001:{}", "é".repeat(32)),
        ] {
            assert!(Ticket::parse(raw).is_err());
        }
        assert!(Ticket::parse(format!("ffffffffffffffff:{}", "f".repeat(64))).is_ok());
    }
}
