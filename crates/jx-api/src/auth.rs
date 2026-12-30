//! Scoped API tokens (multi-tenancy) and the SHA-256 they are stored by.
//!
//! Config carries only the SHA-256 hex digest of each token, so this
//! module needs a hash implementation; the workspace deliberately has
//! no crypto dependency for one digest. This is the standard FIPS 180-4
//! SHA-256, verified against known vectors in tests.

use jx_core::{ApiTokenConfig, Permission};

/// An authenticated principal. The legacy single token (and no-token
/// loopback mode) is the unrestricted operator; a scoped token is
/// confined to its name, ceiling, quota, domains and TTL.
#[derive(Debug, Clone, PartialEq)]
pub enum Principal {
    Operator,
    Scoped(ApiTokenConfig),
}

impl Principal {
    pub fn is_operator(&self) -> bool {
        matches!(self, Principal::Operator)
    }

    /// Permission ceiling for sessions this principal creates.
    pub fn ceiling(&self) -> Permission {
        match self {
            Principal::Operator => Permission::Admin,
            Principal::Scoped(t) => {
                Permission::parse(&t.permission).unwrap_or(Permission::Interact)
            }
        }
    }
}

/// Match a presented token against scoped token digests. Comparison is
/// over the digest, constant-time per entry.
pub fn match_scoped<'a>(
    tokens: &'a [ApiTokenConfig],
    presented: &str,
) -> Option<&'a ApiTokenConfig> {
    let digest = sha256_hex(presented.as_bytes());
    tokens.iter().find(|t| {
        constant_time_eq(
            digest.as_bytes(),
            t.token_sha256.to_ascii_lowercase().as_bytes(),
        )
    })
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// SHA-256 hex digest (FIPS 180-4; implementation in jx-core so
/// session fingerprints/webhook signing share it).
pub fn sha256_hex(data: &[u8]) -> String {
    jx_core::hash::sha256_hex(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(&[b'a'; 1_000_000]),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn scoped_match_by_digest_only() {
        let tokens = vec![ApiTokenConfig {
            name: "agent-a".into(),
            token_sha256: sha256_hex(b"s3cret"),
            permission: "READ".into(),
            max_sessions: Some(2),
            allowed_domains: vec![],
            session_ttl_seconds: None,
            max_actions_per_session: None,
            max_snapshot_bytes_per_session: None,
            rate_limit_per_minute: None,
            rate_limit_burst: None,
        }];
        assert_eq!(
            match_scoped(&tokens, "s3cret").map(|t| t.name.as_str()),
            Some("agent-a")
        );
        assert!(match_scoped(&tokens, "wrong").is_none());
        assert_eq!(
            Principal::Scoped(tokens[0].clone()).ceiling(),
            Permission::Read
        );
    }
}
