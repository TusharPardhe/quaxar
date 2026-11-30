# Security policy

## Reporting a vulnerability

Do not open a public GitHub issue. Report privately, either by email to
tushar@wellarrive.com or through GitHub's private vulnerability reporting.
Include a description, steps to reproduce and the impact. You will get an
acknowledgement within 48 hours and a timeline for the fix.

## Supported versions

Only the latest release gets security fixes.

## Validator secrets

Never include a validation seed, node private key, RFC 1751 validation words,
validator token or `validator-keys.json` in a report. Redact credentials and
private endpoints from configs and logs. If a validator secret may have been
exposed, stop using that identity and contact the maintainers privately before
publishing details.
