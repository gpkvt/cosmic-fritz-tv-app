# Development TODO

This file is the durable hand-off list for ongoing work. Update it in the same commit as related implementation changes. Keep items actionable, distinguish implemented from verified, and remove completed items only after their acceptance criteria are met.

## In progress

- [ ] Port recording playback from the audited recording branch into current `main`: play completed and actively-growing recordings through the existing MPEG-TS pipeline; pause/resume independently of capture; seek to random-access points; jump to the growing file's live edge; stop playback without stopping capture.
- [ ] Add safe recording-library deletion for completed and preserved partial recordings; protect active capture files and the file currently being read.
- [ ] Restore live TV after recording playback stops when a previous live channel was active, without leaking tuner leases or leaving stale UI state.
- [ ] Move video on Guide, Recordings, Settings and Log pages below the tab bar, matching the Live TV page's video placement. Keep one playback session and preserve full-height workspace behavior.
- [ ] Replace text-heavy playback controls with the agreed compact icon-only playbar controls; retain accessible tooltips/labels and a single row where practical.
- [ ] Add user controls for brightness, contrast and gamma, plus zoom and aspect-ratio modes. Persist preferences and apply them without rebuilding or restarting the live pipeline.
- [ ] Audit streaming interruptions end-to-end (RTP ingress, jitter/reorder, appsrc, demux, decode, frame handoff and UI rendering). Reduce recovery/rebuffer time only where measurements identify the cause; do not discard reference transport packets or blindly increase buffers.
- [ ] Rename user-facing `SAT>IP` terminology to `DVB-C` where it describes the tuner/source, while retaining SAT>IP for the actual network protocol, diagnostics and URL parsing.
- [ ] Complete regression coverage for recording playback lifecycle, seeking, growing-file reads, deletion safety, video adjustments, aspect/zoom and page layout.
- [ ] Validate on the FRITZ!Box and live DVB-C streams: channel changes, packet interruptions, decoder recovery, A/V sync, recording while watching, playback of completed/growing recordings, pause/seek/live-edge and resume live TV.

## Release preparation

- [ ] Run the release verification gate from `AGENTS.md`: formatting, workspace checks, regression tests, Clippy and package build.
- [ ] Fix all release-gate failures before tagging; record the exact commit and build ID that passed.
- [ ] Bump the SemVer version only when the implemented feature set is coherent, regression-tested and release-ready.
- [ ] Confirm the displayed version includes a unique build identifier and verify the source is clean/reproducible when build metadata is unavailable.
