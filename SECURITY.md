# Security Policy

## Reporting a vulnerability

Please do **not** open a public issue for security problems.

Report privately via either:

- [GitHub Security Advisories](https://github.com/blossomstack/horsie/security/advisories/new) (preferred), or
- email **security@blossomstack.app**.

Include a description, reproduction steps, affected version/commit, and impact. We aim to acknowledge reports within 3 business days and to share a remediation plan within 14 days. Please give us a reasonable window to ship a fix before public disclosure; we will credit reporters who want credit.

## Scope

Horsie runs agents that execute shell commands and store provider API keys locally (`~/.horsie`). Issues such as secret leakage, sandbox/permission bypass, or unauthenticated access to the local server are in scope.

## Supported versions

Only the latest release and `main` receive security fixes.
