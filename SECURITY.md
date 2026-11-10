# Security policy

SMD is pre-release and has not passed the production reliability or security gates. Do not treat the reference interpreter or the SQLite configuration probe as a production document authority. See [implementation status](planning/STATUS.md) for the supported surface.

## Reporting

Use the repository's GitHub private vulnerability reporting feature when it is enabled. If a private channel is not available, ask a maintainer for one without including exploit details. Do not put credentials, private documents, or an unmitigated exploit in a public issue. No dedicated security email or response-time commitment has been established yet.

A useful private report identifies the revision, platform, affected interface, impact, and a minimal reproduction using non-sensitive data. Include whether the issue causes source loss, identity retargeting, stale commits, path escape, memory/resource exhaustion, or unsafe rendering.

## Scope and handling

Input Markdown, paths, frames, bundles and persisted objects are untrusted. A document's text is not permission to execute commands. Local diagnostics do not start a public listener. Durability and recovery claims require the fault campaign in the validation plan.

Before a public release, maintainers must enable a private reporting channel, review dependencies/advisories, run the platform matrix, and publish which versions are supported. Critical acknowledged-data-loss or access-boundary bugs block release.
