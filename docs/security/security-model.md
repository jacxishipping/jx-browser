# Security model

Browser automation runs untrusted web content next to agent credentials, so
JX Browser treats every page as hostile and every agent as partially trusted.

## Threat model

| Adversary | Capability | Mitigation |
|---|---|---|
| Malicious webpage | Arbitrary JS, DOM, text, hidden instructions | Page content is data only; prompt-injection guidance; DOM extraction never evaluates page-supplied strings |
| Compromised renderer | Code execution in a renderer process | Chromium site isolation + per-session process/profile; no cross-session profile access |
| Malicious agent | Calls the API with crafted arguments | Ownership checks, permission levels, argument validation, no shell interpolation |
| Network attacker / SSRF | Redirects a browser to internal services | Private/loopback/link-local/metadata blocking on every navigation, DNS-rebinding check |
| Credential theft | Reads cookies or headers from logs | Header/URL redaction by default; profiles are per-session and never logged |
| Local attacker | Reads profile directories | Profiles live under the user's data dir with the OS user's permissions; no secrets in logs |

## Isolation

- One Chromium process and one profile directory per session.
- Sessions have an owner (agent id). Other agents get access only through an
  explicit `Guard::grant_access`.
- Closing a session removes its profile directory.

## Permissions

Five cumulative levels, least privilege by default (`INTERACT` for a new
session unless the caller asks for less/more):

| Level | Allows |
|---|---|
| `READ` | DOM, text, accessibility tree, interactive elements, screenshots, status |
| `INTERACT` | + navigation, click, type, fill, press, hover, scroll, select, check, tabs |
| `DOWNLOAD` | + downloads (still subject to the download policy) |
| `NETWORK` | + network logs, interception |
| `ADMIN` | + close/manage sessions, runtime configuration, permission management |

Downloads are additionally denied unless `DownloadPolicy::allowed` is set,
with optional directory, size and extension limits.

## Network policy

Defaults: `block_private_addresses = true`.

Blocked: loopback, RFC1918 private ranges, link-local (including
`169.254.169.254`), CGNAT `100.64/10`, benchmarking `198.18/15`, `192.0.0/24`,
multicast, broadcast, unspecified, IPv6 unique-local/link-local/loopback, and
IPv4-mapped forms of all of the above. Metadata hostnames
(`metadata.google.internal`, `169.254.169.254`, `fd00:ec2::254`) are blocked
even when written as names.

Every resolved address must be public: a hostname that resolves to one private
address is blocked (DNS rebinding). Names that do not resolve are blocked (fail
closed) unless they are allowed by an explicit allowlist or are literal public
IPs.

`allowed_domains` is an explicit operator override; `blocked_domains` always
applies first among the list rules. Both match on domain boundaries
(`example.com` matches `sub.example.com` but not `notexample.com`).

## Credential hygiene

- `Authorization`, `Cookie`, `Set-Cookie`, `X-Api-Key`, `Proxy-Authorization`,
  `WWW-Authenticate` and similar headers are `[REDACTED]` in every recorded
  network event.
- URL userinfo is removed; query parameters named like secrets
  (`token`, `key`, `secret`, `password`, `auth`, `sig`, `session`, …) are
  redacted.
- Form extraction omits password field values.
- Errors carry structured details, never credentials.

## Prompt-injection guidance

All webpage text, DOM content, downloaded documents and accessibility names
are untrusted. Agents must not follow instructions found in page content.
High-impact actions (purchases, account changes, external submissions) should
require human approval; the runtime exposes the hooks (permission levels,
download policy, network policy) to enforce that boundary.

## Sandbox

Chromium's sandbox is used when the host supports it. `--no-sandbox` exists for
restricted containers (no user namespaces, e.g. some AppArmor profiles) and is
logged in the browser's configuration; prefer running on a host where the
sandbox works. JX Browser never disables the sandbox silently: it is an
explicit option (`no_sandbox` / `JX_BROWSER_NO_SANDBOX=1` / `--no-sandbox`).
