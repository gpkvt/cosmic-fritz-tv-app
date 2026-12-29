# Contributing

Thank you for considering contributing to COSMIC FRITZ! TV. Contributions are welcome, including bug fixes, playback and tuner reliability improvements, UI changes, documentation, tests and packaging improvements.

Participation follows the [Code of Conduct](CODE_OF_CONDUCT.md). Review the [Accessibility guide](ACCESSIBILITY.md), [AI Usage Policy](AI_USAGE.md) and [Support guide](SUPPORT.md) where relevant.

## Development environment

COSMIC FRITZ! TV is a Rust workspace using edition 2024, libcosmic, GStreamer and SQLite. Install native build dependencies from your distribution's official package repositories; see [Build dependencies](README.md#build-dependencies).

Check the installed Rust compiler against the version required by the current libcosmic revision. Do not work around an outdated distribution compiler by installing an unofficial toolchain or replacing system packages.

Useful repository targets:

```sh
make check
make test
make fmt-check
make clippy
make release
```

Use `make fmt` to apply Rust formatting. Note that `make` / `make install` pulls the default branch, builds, installs and restarts the application; do not use it as a build-only validation command. Use `make release` to build without installing or restarting.

## Project structure

| Path | Purpose |
| --- | --- |
| `crates/fritz-tv-core/` | Playlist, SAT>IP and EPG domain logic |
| `crates/fritz-tv-store/` | SQLite persistence |
| `crates/fritz-tv-playback/` | GStreamer playback and video-frame capture |
| `crates/fritz-tv-app/` | Native COSMIC application and UI |
| `resources/` | Desktop entry and application icons |
| `.github/` | GitHub workflows, issue forms and pull request template |

## Contribution principles

- **Reliability first:** preserve stable playback and recover cleanly from transport, decoder and device failures.
- **No quality regression:** do not reduce source resolution, bitrate or picture quality to conceal performance problems.
- **Resource-aware:** SAT>IP tuner leases, RTSP sessions, sockets, GStreamer pipelines and background EIT scans must have clear ownership and cleanup paths.
- **Responsive UI:** avoid blocking the COSMIC event loop; keep channel lists, guide views and status information usable at different window sizes.
- **Data safety:** preserve the channel library, favourites, ordering, settings, reminders and recordings data when changing storage or import behavior.
- **Minimal dependencies:** prefer existing workspace crates and system libraries; avoid unnecessary runtime dependencies.
- **Evidence-based:** distinguish observed behavior from assumptions. Do not claim that a build, test, device or stream was verified unless it actually was.

Keep changes focused. Avoid unrelated formatting or generated-file churn.

## Testing and validation

Add regression tests for changed behavior where practical. Cover success and failure paths, resource release, cancellation, repeated operations and unchanged state as applicable.

Before submitting, run the checks relevant to the change:

```sh
make fmt-check
make check
make test
make clippy
```

For playback, tuner, RTSP/RTP, GStreamer or UI changes, describe any hardware/runtime validation that was performed and the environment used. Unit tests and a successful compile do not establish that a live SAT>IP stream works reliably. If hardware or a live server was unavailable, state that explicitly.

Never use personal credentials, private stream URLs, private network details or real user data in tests, fixtures, logs or screenshots. Use synthetic fixtures and redact diagnostic output.

## Pull requests

1. Create a focused branch from the current `main`.
2. Explain the problem and the intended behavior.
3. Include regression tests and update documentation when behavior, settings or supported dependencies change.
4. Review the complete diff for secrets, unrelated changes and data-loss risks.
5. List the checks actually run and any validation that remains outstanding.

For substantial architectural changes, discuss the approach in an issue before investing in a large implementation. Use descriptive commit and pull request titles.

## Reporting issues

Use the GitHub issue forms. Include the application revision, Pop!_OS or other distribution version, COSMIC and GStreamer versions, source type (SAT>IP or M3U), and concise reproduction steps. Include relevant activity-log excerpts only after removing credentials, private addresses and sensitive stream URLs.

## License

By contributing, you agree that your contributions are provided under the project's [GNU General Public License v3.0 or later](LICENSE).
