# Security Policy

## Supported versions

The `main` branch is the primary development branch. Security fixes are applied there. Until formal releases are published, no security-support guarantee is made for older commits or unofficial builds.

## Reporting a vulnerability

Please do not report security vulnerabilities through public GitHub issues or discussions.

Use [GitHub's private vulnerability reporting](https://github.com/gpkvt/cosmic-fritz-tv-app/security/advisories/new) where available. If private reporting is unavailable, contact the maintainer privately through GitHub before disclosing the issue publicly.

Include the affected commit, a description of the impact, reproducible steps and relevant sanitized logs. Do not include passwords, FRITZ!Box credentials, private stream URLs, tokens or personal network details in a report unless the private reporting channel requires them.

## Security-sensitive areas

Reports are particularly welcome for:

- RTSP session handling, authentication and SAT>IP device communication.
- Parsing of untrusted M3U/M3U8 and XMLTV input.
- URL handling, redirects and network requests.
- GStreamer pipeline construction and external stream metadata.
- SQLite persistence, filesystem paths and recording output.
- Desktop notifications, IPC and process execution.
- Dependency vulnerabilities that materially affect this application.

## Disclosure

The maintainer will acknowledge reports when practical, investigate the issue, coordinate a fix and publish an advisory when appropriate. Please allow reasonable time for investigation and remediation before public disclosure.

Please avoid accessing, modifying or deleting data belonging to others, disrupting services or testing beyond what is necessary to demonstrate the issue.
