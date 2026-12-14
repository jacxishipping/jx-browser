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

/// Replace sensitive header values with `[REDACTED]` and truncate long ones.
pub fn redact_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(k, v)| {
            let lk = k.to_ascii_lowercase();
            if SENSITIVE_HEADERS.contains(&lk.as_str()) {
                (k.clone(), "[REDACTED]".to_string())
            } else if v.len() > 512 {
                (
                    k.clone(),
                    format!("{}… [{} bytes]", &v[..256.min(v.len())], v.len()),
                )
            } else {
                (k.clone(), v.clone())
            }
        })
        .collect()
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
    let query = query.map(|q| {
        q.split('&')
            .map(|pair| {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                let lk = k.to_ascii_lowercase();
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
    });
    match query {
        Some(q) => format!("{scheme}{host}{path}?{q}"),
        None => format!("{scheme}{host}{path}"),
    }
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
    }
}
