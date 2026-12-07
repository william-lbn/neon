//! Short-lived Pageserver worker credentials for the original managed SQL call.

use anyhow::{ensure, Result};

const MAX_WORKERS: usize = 8;
const MAX_SHARDS: usize = 128;
const TOKEN_MAX: usize = 2048;
const BUNDLE_MAX: usize = 64 * 1024;

pub(crate) struct ProviderCredentials {
    operation_digest: String,
    wire: Vec<u8>,
    workers: i32,
    shards: usize,
}

fn token_valid(token: &str) -> bool {
    if token.len() > TOKEN_MAX {
        return false;
    }
    let mut sections = token.split('.');
    let section_valid = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
            })
    };
    (0..3).all(|_| sections.next().is_some_and(section_valid)) && sections.next().is_none()
}

impl ProviderCredentials {
    pub(crate) fn new(operation_digest: String, tickets: Vec<Vec<String>>) -> Result<Self> {
        ensure!(
            operation_digest.len() == 64 && operation_digest.bytes().all(|byte| {
                byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')
            }),
            "original prewarm provider digest is invalid"
        );
        let workers = tickets.len();
        ensure!((1..=MAX_WORKERS).contains(&workers), "invalid original prewarm Worker count");
        let shards = tickets[0].len();
        ensure!((1..=MAX_SHARDS).contains(&shards), "invalid original prewarm shard count");
        let mut wire = Vec::new();
        wire.extend_from_slice(b"LFPW");
        wire.extend_from_slice(&[1, workers as u8]);
        wire.extend_from_slice(&(shards as u16).to_be_bytes());
        for row in tickets {
            ensure!(row.len() == shards, "incomplete original prewarm Worker assignment");
            for ticket in row {
                ensure!(token_valid(&ticket), "invalid original prewarm Worker credential");
                ensure!(wire.len() + 2 + ticket.len() <= BUNDLE_MAX, "original prewarm credential budget exceeded");
                wire.extend_from_slice(&(ticket.len() as u16).to_be_bytes());
                wire.extend_from_slice(ticket.as_bytes());
            }
        }
        Ok(Self { operation_digest, wire, workers: workers as i32, shards })
    }

    pub(crate) fn matches(&self, operation_digest: &str, shards: usize) -> bool {
        self.operation_digest == operation_digest && self.shards == shards
    }

    pub(super) fn workers(&self) -> i32 { self.workers }

    pub(super) fn wire(&self) -> &[u8] { &self.wire }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_credentials_encode_native_worker_and_shard_order() {
        let rows = [["a.b.c", "d.e.f"], ["g.h.i", "j.k.l"]];
        let tickets = rows.map(|row| row.into_iter().map(str::to_owned).collect()).to_vec();
        let digest = "ab".repeat(32);
        let assigned = ProviderCredentials::new(digest.clone(), tickets).unwrap();
        assert!(assigned.matches(&digest, 2));
        assert!(!assigned.matches(&digest, 1));
        assert_eq!(assigned.workers(), 2);
        assert_eq!(assigned.wire(), b"LFPW\x01\x02\x00\x02\x00\x05a.b.c\x00\x05d.e.f\x00\x05g.h.i\x00\x05j.k.l");
        assert!(ProviderCredentials::new(digest.clone(), vec![vec!["a.b.c".into()], vec![]]).is_err());
        let oversized = format!("{}.b.c", "a".repeat(TOKEN_MAX - 4));
        assert!(ProviderCredentials::new(digest.clone(), vec![vec![oversized; 40]]).is_err());
        assert!(ProviderCredentials::new(digest, vec![vec!["a.b.c\0".into()]]).is_err());
    }
}
