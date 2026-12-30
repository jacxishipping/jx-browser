//! Header and URL redaction.
//!
//! Anything that may carry credentials is removed by default; callers opt in
//! to see sensitive values explicitly, and even then they are not logged.

use std::collections::BTreeMap;

/// Lowercase header names whose values are always redacted.
const SENSITIVE_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "x-auth-token",
    "api-key",
    "authentication",
    "www-authenticate",
    "proxy-authenticate",
];

/// Substrings that mark a header name as credential-bearing
/// (`x-amz-security-token`, `x-goog-api-key`, `x-csrf-token`, ...).
const SENSITIVE_HEADER_PARTS: &[&str] = &[
    "token",
    "secret",
    "api-key",
    "apikey",
    "auth",
    "cookie",
    "session",
    "csrf",
    "credential",
    "password",
];

/// Whether a lowercase header name is credential-bearing. Shared by
/// redaction and HAR import (which drops such headers outright).
pub fn is_sensitive_header(lower_name: &str) -> bool {
    SENSITIVE_HEADERS.contains(&lower_name)
        || SENSITIVE_HEADER_PARTS
            .iter()
            .any(|part| lower_name.contains(part))
}

/// Truncate to at most `max` bytes without splitting a UTF-8 character.
/// Header values are attacker-controlled; slicing at a fixed byte offset
/// panics on a multibyte boundary (and, under the session lock, poisons
/// the session for every later call).
fn truncate_bytes(v: &str, max: usize) -> &str {
    if v.len() <= max {
        return v;
    }
    let mut end = max;
    while end > 0 && !v.is_char_boundary(end) {
        end -= 1;
    }
    &v[..end]
}

/// Replace sensitive header values with `[REDACTED]` and truncate long ones.
pub fn redact_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(k, v)| {
            let lk = k.to_ascii_lowercase();
            if is_sensitive_header(&lk) {
                (k.clone(), "[REDACTED]".to_string())
            } else if v.len() > 512 {
                (
                    k.clone(),
                    format!("{}… [{} bytes]", truncate_bytes(v, 256), v.len()),
                )
            } else {
                (k.clone(), v.clone())
            }
        })
        .collect()
}

/// Percent-decode a parameter name for secret matching, so `%74oken`
/// cannot slip past. Invalid sequences are left as-is.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn redact_params(params: &str) -> String {
    params
        .split('&')
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let lk = percent_decode(k).to_ascii_lowercase();
            let secret = [
                "token",
                "key",
                "secret",
                "password",
                "passwd",
                "auth",
                "sig",
                "session",
                "credential",
                "code",
            ]
            .iter()
            .any(|s| lk.contains(s));
            if secret && !v.is_empty() {
                format!("{k}=[REDACTED]")
            } else {
                pair.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Remove credentials from a URL: userinfo and the values of query
/// parameters whose names look like secrets.
pub fn redact_url(url: &str) -> String {
    let (scheme, rest) = match url.split_once("://") {
        Some((s, r)) => (format!("{s}://"), r),
        None => (String::new(), url),
    };
    let (authority, path_query) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let (path, query) = match path_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_query, None),
    };
    // The fragment can carry credentials too (OAuth implicit flow puts
    // access_token there); redact it with the same rules as the query.
    let (query, fragment) = match query {
        Some(q) => match q.split_once('#') {
            Some((q, f)) => (Some(q), Some(f)),
            None => (Some(q), None),
        },
        None => match path.split_once('#') {
            Some((_, f)) => (None, Some(f)),
            None => (None, None),
        },
    };
    let path = path.split('#').next().unwrap_or(path);
    let mut out = format!("{scheme}{host}{path}");
    if let Some(q) = query {
        out.push('?');
        out.push_str(&redact_params(q));
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(&redact_params(f));
    }
    out
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_headers_are_redacted() {
        let mut h = BTreeMap::new();
        h.insert("Authorization".to_string(), "Bearer abc123".to_string());
        h.insert("Cookie".to_string(), "session=xyz".to_string());
        h.insert("Content-Type".to_string(), "application/json".to_string());
        let r = redact_headers(&h);
        assert_eq!(r["Authorization"], "[REDACTED]");
        assert_eq!(r["Cookie"], "[REDACTED]");
        assert_eq!(r["Content-Type"], "application/json");
    }

    #[test]
    fn url_credentials_and_secret_params_removed() {
        assert_eq!(
            redact_url("https://user:pass@example.com/path?token=abc&page=2"),
            "https://example.com/path?token=[REDACTED]&page=2"
        );
        assert_eq!(
            redact_url("https://api.example.com/v1/items?api_key=zzz"),
            "https://api.example.com/v1/items?api_key=[REDACTED]"
        );
        assert_eq!(redact_url("https://example.com/"), "https://example.com/");
        assert_eq!(redact_url("about:blank"), "about:blank");
        // Fragment credentials and percent-encoded names.
        assert_eq!(
            redact_url("https://example.com/cb#access_token=abc&state=xyz"),
            "https://example.com/cb#access_token=[REDACTED]&state=xyz"
        );
        assert_eq!(
            redact_url("https://example.com/?%74oken=abc&page=2"),
            "https://example.com/?%74oken=[REDACTED]&page=2"
        );
    }

    #[test]
    fn long_multibyte_header_value_does_not_panic() {
        let mut h = BTreeMap::new();
        // 600 bytes of 3-byte chars: byte 256 is mid-character.
        h.insert("X-Custom".to_string(), "€".repeat(200));
        h.insert("X-Amz-Security-Token".to_string(), "abc".to_string());
        let r = redact_headers(&h);
        assert!(r["X-Custom"].contains("[600 bytes]"));
        assert_eq!(r["X-Amz-Security-Token"], "[REDACTED]");
    }
}
