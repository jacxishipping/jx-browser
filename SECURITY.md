# Security Policy

## Reporting

Report vulnerabilities privately to the repository owner
(https://github.com/jacxishipping) instead of opening a public issue.
Include the version (`jx-browser --version`), platform, and a minimal
reproduction. You should get an acknowledgement within a few days.

## Security model in one paragraph

JX Browser runs untrusted web pages for (potentially prompt-injected)
agents. Each session is its own Chromium process with its own profile;
navigations *and every subresource request* are checked against the
SSRF/private-network policy before Chromium connects; downloads are
denied unless a caller with DOWNLOAD permission enables one; the REST
API requires a bearer token off-loopback and rejects cross-origin and
DNS-rebinding requests; credentials are redacted from network logs and
session listings. The full model, including known residuals, is in
[docs/security/security-model.md](docs/security/security-model.md).

## Operator responsibilities

- Serve the REST API on loopback, or behind a TLS-terminating proxy
  with a long random `JX_API_TOKEN`. The API itself is plaintext HTTP
  (no native TLS by design); list the proxy in `trusted_proxies` and
  set `require_forwarded_https`. Rate limits, a failed-auth brake,
  an audit log, and live token rotation/revocation via config reload
  are built in — see docs/security/security-model.md.
- Run on a host where local users are trusted: by default Chromium's
  DevTools endpoint listens on loopback without authentication, so
  any local process that finds the port controls that session. Set
  `"cdp_transport": "pipe"` in config to spawn Chromium with
  `--remote-debugging-pipe` instead — no DevTools listener exists
  (Unix only; incompatible with the raw CDP endpoint). Profile
  directories are `0700`, but same-user processes remain inside the
  trust boundary for files and process access either way.
- Keep Chromium updated; JX Browser drives your installed browser and
  does not patch it. `--no-sandbox` removes Chromium's sandbox — only
  use it in containers that provide equivalent isolation.
- Treat page content returned to agents as untrusted input (prompt
  injection), and grant the least permission level that works.
