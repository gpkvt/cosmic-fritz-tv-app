# AI Usage Policy

AI tools may assist with development, debugging, code review, documentation and maintenance of COSMIC FRITZ! TV. They complement human engineering and do not replace review or responsibility.

The project maintainer remains responsible for the correctness, security, licensing, quality and behavior of all committed changes, whether AI-assisted or not.

## Permitted assistance

AI tools may be used to:

- Explore Rust, libcosmic, GStreamer, SAT>IP, DVB and SQLite implementation approaches.
- Draft or improve code, tests, documentation and issue or pull request text.
- Interpret compiler diagnostics, logs, protocol traces and test failures.
- Identify potential reliability, performance, accessibility and security problems.

## Human review

AI-generated output must not be treated as correct by default. Before committing it, the maintainer or contributor must:

- Review the actual diff and understand the resulting behavior.
- Verify API names, protocol details, dependency requirements and compatibility.
- Check ownership, cancellation, cleanup, concurrency and error handling.
- Add or update tests where practical and run the relevant checks.
- Review data safety, security, licensing and attribution.
- Clearly distinguish tested behavior from assumptions or unverified hardware behavior.

A generated patch, plausible explanation or successful compile is not proof of reliable live playback.

## Sensitive information

Do not submit passwords, authentication credentials, private keys, tokens, private stream URLs, personal data or confidential network details to external AI services unless explicitly authorized and covered by appropriate data-protection measures.

Logs and diagnostics must be reviewed and sanitized before sharing. SAT>IP URLs, RTSP session details, local addresses and device identifiers may reveal private network information.

## Transparency and attribution

Minor assistance such as grammar corrections or routine suggestions does not require disclosure. For substantial AI-generated contributions, disclose the assistance in the relevant commit or pull request when practical. AI tools must not be represented as human authors, reviewers or testers.

## Guiding principle

AI is a development aid, not an authority. Every change must be understandable, reviewable, appropriately tested and suitable for the project, regardless of how it was produced.
