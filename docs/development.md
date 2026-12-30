---
title: Development
---

## Repository

- Repository: [gpkvt/cosmic-fritz-tv-app](https://github.com/gpkvt/cosmic-fritz-tv-app)
- Primary branch: `main`
- Language: Rust, edition 2024
- UI: libcosmic
- Media: GStreamer
- Persistence: SQLite

Read [AGENTS.md](https://github.com/gpkvt/cosmic-fritz-tv-app/blob/main/AGENTS.md) before making architectural or playback changes. It defines the real-time media principles, data-safety requirements and validation expectations.

## Build and test

The Makefile provides the common development targets:

```sh
make build
make check
make test
make fmt
make fmt-check
make clippy
make release
make clean
```

- `make build` builds the workspace in debug mode.
- `make check` checks the workspace.
- `make test` runs workspace tests.
- `make fmt` formats Rust sources.
- `make fmt-check` verifies formatting.
- `make clippy` runs Clippy with warnings denied.
- `make release` builds the optimized application without installing or restarting it.
- `make clean` removes Cargo build artifacts.

The `make` / `make install` target is the deployment workflow: it pulls the default branch, builds, installs and restarts the application. Do not use it as a build-only test.

Install native build dependencies using the official system distribution repositories. See [Getting started]({{ '/getting-started/' | relative_url }}) for the package list.

## Playback changes

Treat playback as a real-time media pipeline. Before changing queue sizes, timeouts, decoder settings or recovery behavior:

1. Identify the affected pipeline stage.
2. Capture relevant diagnostics.
3. Distinguish packet loss, kernel overflow, queue drops, demux starvation, decoder starvation and rendering delay.
4. Change only the parameter or component supported by the evidence.
5. Compare playback stability and end-to-end latency before and after the change.

A passing unit test or successful compilation does not establish reliable live SAT>IP playback. Hardware and stream validation must be reported separately.

## Contribution workflow

Contributions are welcome. Keep changes focused, preserve existing user data and add regression tests where practical. Do not include real playlists, credentials, private stream URLs, personal network details or machine-specific configuration in commits.

See [CONTRIBUTING.md](https://github.com/gpkvt/cosmic-fritz-tv-app/blob/main/CONTRIBUTING.md) for the full contribution process and [CODE_OF_CONDUCT.md](https://github.com/gpkvt/cosmic-fritz-tv-app/blob/main/CODE_OF_CONDUCT.md) for community expectations.

## Documentation site

The Pages website is built from the `docs/` directory using Jekyll and the Minima theme. The deployment workflow is separate from the manual-only Rust CI workflow. Editing documentation does not run the Rust test suite.
