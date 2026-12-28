# Security Policy

## Reporting a Vulnerability

If you discover a security vulnerability in Yolop, please report it responsibly.

**Do not open a public GitHub issue for security vulnerabilities.**

Instead, please email security issues to: **security@everruns.com**

Include:

- Description of the vulnerability
- Steps to reproduce
- Potential impact
- Any suggested fixes (optional)

## Response Timeline

- **Acknowledgment**: Within 48 hours
- **Initial assessment**: Within 7 days
- **Resolution target**: Within 30 days for critical issues

## Scope

This security policy applies to:

- The `yolop` crate and binary
- Official documentation and examples in this repository

## Security Model

Yolop is a terminal coding agent that can read and write files, run shell
commands, and call configured model providers. Key security boundaries:

| Boundary | Protection |
| --- | --- |
| Filesystem | File tools stay inside the workspace (plus folders you add), with a write blocklist for generated, dependency, build, environment, and VCS directories |
| Shell | Not contained: commands run on the host with your account's permissions, with a 120 s foreground timeout and 1 MiB per-stream output cap. Run yolop in a container or VM when you need isolation |
| Sessions | Per-session logs are stored under the platform-native user data directory with owner-only permissions on Unix |
| Secrets | Provider credentials come from environment variables or from the local settings and credential files that `/setup` writes, readable only by you on Unix. They are never written to session logs |

## Supported Versions

| Version | Supported |
| --- | --- |
| Latest release | Yes |
| Older releases | No, please upgrade |

## Acknowledgments

We appreciate responsible disclosure and will acknowledge security researchers
who report valid vulnerabilities with permission.
