# Security Policy

NERO takes security seriously: the request path is treated as untrusted input,
memory and concurrency are bounded, and errors never expose internal paths,
addresses, or stack traces.

## Supported versions

| Version | Supported |
| --- | --- |
| 0.1.x | Yes |
| < 0.1.0 | No (pre-release) |

## Reporting a vulnerability

Please **do not** open a public issue for a suspected vulnerability.

1. Report it privately to the project maintainers (for example through the
   repository's private vulnerability reporting / security advisory feature, or
   directly to the maintainers listed in the repository metadata).
2. Include:
   - the affected version / commit and platform,
   - a minimal configuration and reproduction steps (a failing curl command or
     script is ideal),
   - the impact you believe it has,
   - any suggested fix.
3. You should receive an acknowledgement within a few business days. We will
   confirm the issue, agree on a disclosure timeline (usually 30–90 days,
   shorter if a fix is ready), and credit reporters in the advisory unless you
   prefer to remain anonymous.

## Disclosure process

- Maintainers reproduce and triage the report, then prepare a fix and a
  regression test.
- A GitHub security advisory and a patched release are published once a fix is
  verified.
- Non-exploitable bugs and missing features can be reported publicly as normal
  issues.

## Scope

In scope examples:

- Path traversal / symlink escape in static file serving,
- request smuggling or framing ambiguity,
- CRLF/header injection,
- bypasses of access rules (`allow_ips`, `deny_ips`, `deny_paths`, dotfiles,
  trusted proxy client-IP resolution),
- TLS configuration mistakes (protocol/certificate selection),
- denial of service that bypasses configured limits/timeouts or causes
  unbounded memory growth,
- secrets (Authorization, Cookie, private keys) appearing in logs or errors.

Out of scope: features explicitly listed as non-goals in the PRD (WAF,
HTTP/3, dynamic scripting, etc.), and vulnerabilities in dependencies that are
already fixed in a newer compatible release (please report those upstream, but
we still want to know about them).

## Dependency security

CI runs `cargo audit` against the locked dependency set and `cargo deny check`
for license/advisory policy. Dependencies are pinned in `Cargo.lock`; security
updates are applied promptly and noted in release notes.

## Hardening recommendations

- Run NERO as a non-root user (use `CAP_NET_BIND_SERVICE` for ports below 1024).
- Keep the admin listener on loopback or behind a trusted network boundary, or
  disable it.
- Configure `http.trusted_proxies` narrowly; only list proxies you control.
- Keep private keys mode `0600` (NERO warns at startup if a key is readable by
  other users).
- Set `headers.set` with `Strict-Transport-Security`, `X-Content-Type-Options`,
  and a suitable Content-Security-Policy for your application.
