# Security policy

## Architecture

[ARCHITECTURE.md](./docs/security/architecture.md) is a technical breakdown of the security of the sandboxed interpreter: how the calling process provides access to the sandbox, the exceptions the sandbox does access, and noteworthy trust assumptions. **TL;DR - the main risks are what you inject into the Monty interpreter.**

## Reporting a vulnerability

Do not open a public issue for a security problem. Report it privately: open this repository's **Security** tab and click **Report a vulnerability**.

Include the affected version, your configuration, a minimal reproduction and the impact of the vulnerability.

Monty has done and intends to do more bounty programs for reported security vulnerabilities. More details to follow.

## What we treat as a vulnerability

[THREAT_MODEL.md](./docs/security/threat-model.md) has the full bar and the boundaries it applies to. If you are not sure, report privately. If a report falls outside the bar, we close it and ask you to open a public issue, or open one ourselves with your agreement.

## Advisories and CVEs

The same bar applies to every report, including problems we find ourselves. We publish a GitHub security advisory once a patched release is available, and Pydantic's CVE Numbering Authority assigns its CVE. Where several reports share an attack vector and are fixed in the same release, we publish one advisory that covers them and credit every reporter.

Only the latest release is supported. Fixes, for vulnerabilities and bugs alike, ship in a new release and are not backported: upgrade to the latest release to receive them.

## Severity

We score advisories with CVSS 3.1 for the library itself, assuming the reasonable worst-case deployment and stating that assumption in the advisory. [How we score](./docs/security/threat-model.md#how-we-score) explains each metric.
