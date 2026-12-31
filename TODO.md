# Development TODO

This is the durable continuation list for COSMIC FRITZ! TV. Update it in the same commit as related implementation changes. Keep unfinished work here across sessions; do not rely on chat history as the task tracker. Do not mark an item complete until its acceptance criteria are met.

## Implemented; awaiting local build and runtime verification

- [ ] Recording playback is ported: completed and actively-growing .part recordings stream through the MPEG-TS pipeline; pause/resume is independent of capture; seeking aligns to MPEG-TS random-access packets; Go Live jumps to the latest recorded data; stopping playback leaves capture running.
- [ ] Recording library supports playback, rename of completed recordings, and deletion of completed/preserved partial files. Active capture files are protected. Stopping playback retunes the previously selected live channel when one existed.
- [ ] Guide, Recordings, Settings and Log show the live video preview below the tab bar and above the page content, using the existing playback session.
- [ ] Windowed playbar uses compact icon controls in one row by default.
- [ ] Picture controls are available in Settings: brightness, contrast, gamma, zoom and Auto/4:3/16:9/Stretch aspect modes. Adjustments are applied by the GPU shader and persisted without restarting the stream.
- [ ] DVB-C transport-silence recovery now starts at five seconds; decoder stalls with active RTP retain an eight-second grace period and a 30-second reconnect cooldown.
- [ ] Tuner-facing UI uses DVB-C terminology while SAT>IP remains in protocol diagnostics and implementation names.
- [ ] App displays SemVer plus a unique per-build identifier, e.g. 0.1.0+g<commit>.b<build-id>. Build ID is sourced from GitHub's run ID or a local build timestamp.
- [ ] CI is manual-only and is intended to run at release checkpoints, not on development commits.

## In progress

- [ ] Add regression tests for recording playback lifecycle, pause/resume, seek/restart races, growing-file completion/rename, active-file deletion protection and live-channel restoration.
- [ ] Add tests for picture adjustment ranges, aspect-ratio mapping, shader uniform layout and page/video layout behavior.
- [ ] Audit streaming interruptions end-to-end (RTP ingress, jitter/reorder, appsrc, demux, decode, frame handoff and UI rendering). Use stage counters and queue occupancy to identify the cause before tuning. Do not blindly increase buffers, add fixed delays, or discard encoded reference packets.
- [ ] Measure startup/recovery duration on live DVB-C services. Confirm the five-second RTP-silence and eight-second decoder-stall thresholds are stable across transient Wi-Fi/Ethernet jitter before considering further changes.
- [ ] Review the remaining user-facing SAT>IP labels and update only those describing the tuner/source; retain SAT>IP where it accurately names the protocol.
- [ ] Validate on the FRITZ!Box and live DVB-C streams: channel changes, packet interruptions, decoder recovery, A/V sync, recording while watching, playback of completed/growing recordings, pause/seek/live-edge and resume live TV.

## Teletext and playback continuity

- [ ] Add GPU-composited teletext zoom and transparent-background modes over the live video; do not assume GStreamer's `teletextdec` exposes a transparency property (its documented properties are page, subpage, font description and subtitle options).
- [ ] Replace the teletext common-page buttons with one compact dropdown for standard pages (index, news, sport, weather, subtitles), retaining manual page entry and previous/next navigation.
- [ ] Preserve teletext enabled state, selected page and subpage across temporary buffering/recovery; do not tear down or recreate the teletext decoder for a video-only recovery.
- [ ] Separate decoded-video pipeline progress from UI frame presentation. Intentional appsink/UI frame drops or skipped presentation frames must not trigger rebuffer/reconnect while decoded frames continue arriving; retain transport-silence and genuine decoder-starvation recovery.
- [ ] Add tests for recovery decisions with progressing decoder counters despite dropped/skipped frames, genuine decoder starvation, transport silence and cooldown; runtime-verify teletext overlay alpha/zoom and page persistence on DVB-C.

## Release preparation

- [ ] Run the release verification gate from AGENTS.md: formatting, workspace checks, regression tests, Clippy and package build.
- [ ] Fix all release-gate failures before tagging; record the exact commit and unique build ID that passed.
- [ ] Bump the SemVer version only when the implemented feature set is coherent, regression-tested and release-ready.
- [ ] Confirm the displayed version includes unique SemVer build metadata and that the release source revision is recorded.
