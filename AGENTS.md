# Repository instructions

These instructions apply throughout COSMIC FRITZ! TV.

## Project priorities

- Preserve reliable live playback and clean recovery from transport, decoder and device failures.
- Do not reduce source resolution, bitrate or picture quality to hide lag or instability.
- Keep the application native to COSMIC; do not replace the integrated player with an external media-player dependency.
- Keep TV and internet-radio behavior coherent while preserving their different stream and metadata capabilities.
- Treat tuner capacity, RTSP sessions, UDP sockets, GStreamer pipelines and background EIT scans as explicitly owned resources.
- Preserve channel data, favourites, ordering, settings, reminders and user recordings across changes.

## Versioning

- Follow Semantic Versioning using `MAJOR.MINOR.PATCH+BUILD` for displayed builds and publish release tags as `vMAJOR.MINOR.PATCH` (build metadata is not part of release-tag identity or precedence).
- Every build must expose a unique build identifier derived from the exact source commit when available; use a clearly marked local/unknown fallback when no commit identity is available. Keep the identifier in SemVer build metadata, e.g. `0.1.0+g<short-commit>.b<unique-build-id>`.
- Before 1.0.0, use `0.MINOR.PATCH`: increment MINOR for a coherent user-visible feature set and PATCH for backward-compatible fixes.
- At 1.0.0 and later, increment PATCH for backward-compatible bug fixes, MINOR for backward-compatible features, and MAJOR for incompatible user-facing, configuration, persistence, or API changes.
- Bump the workspace version in the root `Cargo.toml` only when the corresponding feature set is implemented, regression-tested, and ready to be used; do not bump for every commit.
- Keep the lockfile and any release metadata synchronized with the workspace version. Never publish a version bump as verified until the relevant CI checks pass.

## Repository workflow

- Inspect the current `main` branch, relevant callers, tests, documentation and open pull requests before changing code.
- Make focused changes and preserve existing licenses, CI workflows, dependencies and project documentation unless the task explicitly requires otherwise.
- Keep a repository-root `TODO.md` as the durable continuation list. Add newly discovered or requested work immediately, update it in the same commit as implementation, and mark an item complete only after its acceptance criteria are met. Preserve unfinished items across sessions; do not rely on chat history as the task tracker.
- During development, do not trigger, poll, or wait for CI. Make focused changes and use local, targeted checks when available. Run and fix the complete CI/release verification gate only when preparing an actual release, not after every development commit.
- Do not trigger CI reruns unless requested.
- Distinguish proposed, committed, built, tested, runtime-verified and merged changes. Never claim a check or live-stream test that was not performed.
- Do not finish after an intermediate plan when implementation is authorized; complete the feasible scope and report genuine blockers.

## Rust and architecture

- Follow the workspace's Rust edition and existing crate boundaries.
- Keep domain logic in `fritz-tv-core`, persistence in `fritz-tv-store`, media pipeline behavior in `fritz-tv-playback`, and COSMIC UI/application orchestration in `fritz-tv-app`.
- Prefer existing dependencies and helpers. Avoid unnecessary dependencies and unbounded background work.
- Keep blocking I/O and expensive parsing off the COSMIC UI event loop.
- Handle cancellation and shutdown explicitly. Every tuner reservation, RTSP session, socket, task and GStreamer object must be released on success, error, timeout and cancellation.
- Avoid tight reconnect loops; use bounded retries, meaningful health signals and cooldowns.
- Keep SAT>IP transport, decoder, frame delivery and GPU/UI performance diagnostics distinct. Do not infer RF quality from decoder or rendering symptoms.
- Do not silently discard errors or report a stream as live without evidence of decoded frames.
- Preserve HD/SD channel grouping, current filtered-list navigation semantics and independent TV/Radio favourites and ordering.

## UI and accessibility

- Use native libcosmic widgets and existing application patterns.
- Keep status information anchored and compact; let channel and station lists use available window height.
- Recalculate truncation and layout from the current window size rather than fixed assumptions.
- Keep controls keyboard-accessible and provide readable status in addition to icons or color.
- Avoid redundant status rows, unnecessary redraw work and expensive per-frame UI computations.
- Respect the existing theme and user preferences.

## Data and security

- Treat imported playlists, XMLTV data, stream metadata and network responses as untrusted input.
- Validate URLs and filesystem paths; avoid shell execution for media URLs or metadata.
- Never commit credentials, private network exports, real playlists containing private URLs, local databases, personal logs or machine-specific configuration.
- Preserve existing SQLite data and make schema migrations safe and backward-compatible.
- Do not perform destructive cleanup of user data without explicit authorization.
- Keep network exposure and firewall changes outside application code unless explicitly requested.

## Build and verification

Use the repository Makefile and installed distribution toolchain. Do not install unofficial Rust or GStreamer binaries to work around missing system packages.

Relevant targets:

```sh
make fmt-check
make check
make test
make clippy
make release
```

The `make` / `make install` target pulls, builds, installs and restarts the application; use `make release` for a build-only operation. Review the actual Makefile before running targets.

For playback changes, unit tests and compilation do not establish live SAT>IP reliability. Report the exact checks performed and explicitly identify hardware/runtime validation that remains outstanding.

## Documentation

Keep README feature claims synchronized with the implementation. Label planned, partial and unverified functionality accurately. Document configuration defaults, limitations, dependencies and migration behavior. Keep examples free of private network details and credentials.
