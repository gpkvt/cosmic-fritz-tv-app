- [x] Make the favourites filter icon-only with a hover tooltip, and distribute all visible navigation tab icons evenly across the available toolbar width (including optional Log).
- [x] Remove the duplicate programme-progress bar from the programme information overlay while live playback controls are available; programme progress remains in the playback bar.
- [x] Make the main toolbar row fill the available width so equal-width icon tabs distribute evenly across the remaining space (including when the optional Log tab is shown).
- [x] Align non-TV tab outer padding with Live TV: remove the duplicate 10px inset so every workspace shares the common page margin.
# Development TODO

This is the durable continuation list for COSMIC FRITZ! TV. Update it in the same commit as related implementation changes. Keep unfinished work here across sessions; do not rely on chat history as the task tracker. Do not mark an item complete until its acceptance criteria are met.

## Implemented; awaiting local build and runtime verification

- [x] Recording playback is implemented through GStreamer and libVLC: completed and actively-growing `.part` recordings stream through their selected engine; pause/resume is independent of capture; seeking aligns to MPEG-TS random-access packets; Go Live jumps to the latest recorded data; stopping playback leaves capture running. Runtime acceptance remains pending.
- [x] Recording library supports playback, rename of completed recordings, and deletion of completed/preserved partial files. Active capture files are protected. Stopping playback retunes the previously selected live channel when one existed.
- [x] Dedicated Teletext tab reuses the active decoder output, overlays decoded Teletext on the live picture, and exposes page/subpage, zoom and transparency controls without restarting playback. GStreamer exposes subpage selection and zoom; VLC retains its documented backend limitations for those controls. Regression coverage checks the workspace controls; local build and runtime verification remain pending.
- [ ] Workspace navigation now uses the native COSMIC segmented-button control with joined tabs, icon-plus-label items, a persistent selected state and consistent sizing; verify appearance and narrow-window behavior locally. Non-TV pages place the shared live video surface in the same right-hand viewport as Live TV (below the toolbar and beside the channel rail), with page content on translucent COSMIC glass; playback reuses the active session.
- [ ] Windowed playbar uses compact icon controls in one row by default. Both windowed and fullscreen timeshift controls include a ⏮ action to seek to the oldest retained point in the active buffer. The latest compiler-reported UI issues were corrected: `Message` again derives `Debug`/`Clone`, the tooltip helper converts to `Element`, and the timeshift status duration formatter is defined. Rebuild locally to confirm.
- [ ] Every windowed and fullscreen playback-bar button has a descriptive hover label, including timeshift, recording, volume, programme, quality, fullscreen and Teletext actions; Teletext navigation buttons are labelled too. Fullscreen pause/resume, recording and programme-information controls now use the shared tooltip helper; verify appearance locally.
- [ ] Picture controls are available in Settings: brightness, contrast, gamma, zoom and Auto/4:3/16:9/Stretch aspect modes. Adjustments apply immediately and now save automatically on every change (including gamma), without a separate save action or stream restart; verify persistence after an application restart.
- [x] Fix WGSL shader uniform updates: brightness/contrast/gamma are supplied through the complete eight-float uniform block. Stack-backed uniform encoding avoids a per-frame heap allocation; runtime verification remains pending.
- [ ] DVB-C transport-silence recovery now starts at five seconds; decoder stalls with active RTP retain an eight-second grace period and a 30-second reconnect cooldown.
- [ ] Tuner-facing UI uses DVB-C terminology while SAT>IP remains in protocol diagnostics and implementation names.
- [x] Display the full SemVer + unique build identifier only in Settings → About; keep the main toolbar title version-free.
- [x] CI is manual-only and runs the complete release gate (formatting, workspace checks, regression tests, Clippy and optimized build) at release checkpoints, not on development commits.

## Playback engine parity

- [x] Add an embedded libVLC backend loaded dynamically at runtime; VLC is the default and GStreamer remains selectable without requiring libVLC to be installed.
- [x] Add persistent GStreamer / VLC / Automatic selection. VLC is the default; Automatic uses VLC for ordinary playlist URLs and GStreamer for DVB-C. Explicit VLC uses the timeshift ring for DVB-C and recordings.
- [x] Feed VLC DVB-C from the same independently captured bounded timeshift store. Enforce both a three-second capture-age gate and a bitrate-derived delayed live edge; pace callback reads using the measured SAT>IP bitrate. (Read pacing was later removed; see the playback audit section.)
- [x] Share the COSMIC video-frame surface between engines. VLC publishes through a bounded reusable frame pool, uses source dimensions and pixel aspect ratio, and drops stale frames rather than blocking decoder callbacks. Audio remains on libVLC's native output.
- [x] Route pause, volume, mute, teletext page, timeshift seek, recording seek and live-edge controls to VLC.
- [x] Support growing recording playback through custom libVLC stream callbacks; seeking and live-edge jumps reposition the recording cursor without stopping capture.
- [ ] Run `cargo fmt --check`, workspace tests, Clippy and optimized build at the next manual CI checkpoint. No build or test result has yet been confirmed for the VLC integration.
- [ ] Runtime-verify VLC with the distribution `libvlc5` package on Pop!_OS: M3U streams, DVB-C channels, audio/video sync, interlaced MPEG-2, teletext pages, completed/growing recordings, pause/seek/Go Live and channel-switch recovery.
- [ ] Verify libVLC hardware-decoding and deinterlacing behavior against the FRITZ!Box stream; tune only from measured playback results.
- [x] Add VLC vmem-callback, UI-publication and frame-drop counters, separate callback/publication ages, and VLC playing-state diagnostics. The watchdog uses lock-free callback activity rather than UI publication age, so intentional frame-pool drops do not look like decoder stalls.
- [x] Add bounded automatic restart for failed playlist playback (three attempts, five-second cooldown); recover initial playlist engine-start failures too, and reset the retry budget after 60 seconds of stable playback. Runtime verification remains pending.
- [ ] VLC teletext subpage selection and independent teletext zoom are not exposed by the current integration; GStreamer retains those controls. VLC page selection and transparency are implemented.
## Playback follow-up (deferred; investigate only if symptoms occur)

- [ ] **Watchdog reliability:** Verify GStreamer appsink and VLC callback-based progress tracking do not trigger unnecessary reconnects while decoded video is still flowing, including under intentional frame drops.
- [ ] **Freeze recovery:** Verify VLC and GStreamer recover genuine playlist stalls within the configured thresholds, resume playback without restarting the application, and stop after the bounded retry budget when recovery repeatedly fails.
- [ ] **MPEG-TS continuity warnings:** If continuity warnings recur, trace their source through packet ingress and transport handling before changing buffering or timeout parameters.

## In progress

- [ ] Add regression tests for recording playback lifecycle, pause/resume, seek/restart races, growing-file completion/rename, active-file deletion protection and live-channel restoration.
- [x] Add tests for picture adjustment ranges, aspect-ratio mapping and the eight-float shader uniform layout.
- [ ] Add tests for page/video layout behavior.
- [ ] Audit streaming interruptions end-to-end (RTP ingress, jitter/reorder, appsrc, demux, decode, frame handoff and UI rendering). Use stage counters and queue occupancy to identify the cause before tuning. Do not blindly increase buffers, add fixed delays, or discard encoded reference packets.
- [x] Add five-second interval counters for deinterlacer input/output and videoconvert input/output to identify where decoded raw-video throughput drops.
- [ ] Verify those counters on progressive and interlaced DVB-C channels.
- [ ] Measure startup/recovery duration on live DVB-C services. Confirm the five-second RTP-silence and eight-second decoder-stall thresholds are stable across transient Wi-Fi/Ethernet jitter before considering further changes.
- [ ] Review the remaining user-facing SAT>IP labels and update only those describing the tuner/source; retain SAT>IP where it accurately names the protocol.
- [ ] Validate on the FRITZ!Box and live DVB-C streams: channel changes, packet interruptions, decoder recovery, A/V sync, recording while watching, playback of completed/growing recordings, pause/seek/live-edge and resume live TV.

## Timeshift seek continuity

### Implemented; awaiting local build and runtime verification

- [x] The timeshift reader holds the cursor lock until each chunk has been accepted by appsrc. Before reading, it checks the existing bounded appsrc queue for enough capacity, so it never blocks while holding the cursor lock when playback is paused. Seek and Go Live hold the same lock while flushing/restarting the pipeline and repositioning the cursor, preventing a READY transition from racing an in-flight read/push and silently consuming the delayed segment.
- [x] Added regression coverage that seeks behind the live edge, appends additional live capture data while reading, and verifies the cursor remains delayed instead of snapping to the live edge.

### Remaining validation

- [ ] Runtime-test repeated backward/forward seeks while DVB-C capture continues, including rapid seeks and pause/resume; confirm delayed playback remains stable and Go Live is the only explicit live-edge action.
- [ ] Verify a full appsrc queue or temporary push error during channel teardown cannot silently discard a delayed chunk during a seek/restart.

## Teletext and playback continuity

### Implemented; awaiting local build and runtime verification

- [ ] Decoded-video hand-off queues now retain at most one frame each and drop older raw frames downstream when deinterlacing/output falls behind; encoded reference frames and audio are not dropped. Verify build and live playback under decoder/render load.

- [ ] Teletext preview now composites the decoded teletext image over the live video. Zoom crops the teletext image from 1× to 2×; transparent mode keys near-black page-background pixels to alpha zero without modifying the live video frame.
- [ ] Common teletext pages (index, news, sport, weather and subtitles) use one dropdown; direct page entry and previous/next remain available.
- [ ] Automatic DVB-C recovery retains teletext visibility, selected page and subpage, and reapplies the selection to the replacement decoder.
- [ ] Buffering and reconnect decisions use decoded frames reaching appsink, not only UI presentation cadence, so intentional sink drops or skipped UI frames do not independently trigger rebuffering.

### Remaining validation

- [ ] Add tests for recovery decisions with progressing decoder counters despite dropped/skipped frames, genuine decoder starvation, transport silence and cooldown.
- [ ] Build and runtime-verify teletext alpha compositing, zoom, common-page selection and state restoration on DVB-C. Confirm black text/background edge cases in transparent mode.
- [ ] Verify appsink progress counters remain a reliable decoder-health signal across supported GStreamer versions and that actual decoder starvation still recovers promptly.

## Milestone: first public release (v0.1.0)

**Status: release candidate; publication is blocked pending verification.**

The initial integrated COSMIC FRITZ! TV feature set is being prepared as the first public milestone. The workspace version is already `0.1.0`; keep it unchanged for this release. Do not create the `v0.1.0` tag or publish release artifacts until the release gate below passes.

Release acceptance:
- [ ] Latest `main` builds successfully, including the timeshift duration type fix.
- [ ] Formatting, workspace checks, all regression tests and Clippy pass.
- [ ] Recording, Teletext, shared-workspace playback, timeshift controls and recovery receive the required local runtime verification.
- [ ] Live DVB-C playback and A/V synchronization are verified against the FRITZ!Box tuner.
- [ ] README claims and known limitations match the verified implementation.
- [ ] Record the exact verified source commit and build identifier, then publish tag `v0.1.0`.

## Release preparation

- [ ] Run the release verification gate from AGENTS.md: formatting, workspace checks, regression tests, Clippy and package build.
- [ ] Fix all release-gate failures before tagging; record the exact commit and unique build ID that passed.
- [ ] Bump the SemVer version only when the implemented feature set is coherent, regression-tested and release-ready.
- [ ] Confirm the displayed version includes unique SemVer build metadata and that the release source revision is recorded.

## Feature audit — 2027-01-01

The following earlier user requests were compared against the current source. Keep these items here until their acceptance criteria are met; do not describe them as implemented merely because an earlier prototype or database field existed.

### Corrected in this audit
- [x] Restore scheduled recording margins to **5 minutes before / 10 minutes after**. Migrate stored schedules from the former 15/30-minute values while preserving their state and paths; regression coverage added.
- [x] Correct timeshift writer documentation: a queue overflow drops the incoming chunk only and does not erase retained rewind history.
- [x] Add optional unlimited HDD timeshift with a 25 GB free-space reserve: append-only retention switches to a circular window no larger than the current retained history or configured capacity at 25 GB free, then stops growing; RAM and default HDD modes remain bounded.

### Requested features still missing or incomplete
- [x] **Radio mode intentionally removed:** the user later explicitly requested removal of all radio functions on 2026-12-29. Do not restore radio UI, radio channels, ICY metadata or DAB+ support unless the user asks again.
- [x] **Multiview, PiP and saved layouts intentionally excluded:** the application is single-channel; secondary players, picture-in-picture controls, multiview and saved multiview layouts are not part of the product scope.
- [x] **FRITZ!Box logo diagnostics:** missing channel names are now recorded when the logo lookup is run; existing AVM legacy/archive resolution and the SD/HD ONE mapping have regression coverage. No unrelated third-party artwork is substituted for AVM channel artwork.
- [ ] **FRITZ!Box logo runtime verification:** verify actual coverage against the user's FRITZ!Box and confirm missing names in the application log.
- [ ] **Timeshift runtime acceptance:** verify pause, rewind to oldest retained data, repeated seek while capture continues, forward seek, and Go Live. The mandatory three-second live delay must never cap the retained history.
- [ ] **Unlimited HDD timeshift acceptance:** verify append-only segment rollover, automatic transition to the configured circular buffer at 25 GB free, retention of the mandatory 3-second live delay, no further disk growth after fallback, cleanup on channel-session reset, and graceful reporting when disk writes fail. RAM mode must remain bounded.
- [ ] **Recording runtime acceptance:** verify scheduled capture really starts at programme start minus five minutes and stops at programme end plus ten minutes, including restart/recovery and overlapping schedules.
- [ ] **EPG runtime acceptance:** verify XMLTV import, background DVB EIT scanning, normalized service-name matching, persistent guide data and one-shot reminder notifications against the FRITZ!Box.
- [ ] **Playback acceptance:** verify audio-priority behavior, uninterrupted audio under video decode/render load, A/V sync, packet interruption recovery and stable live playback on DVB-C.

## Playback audit — audio priority

- [x] VLC DVB-C timeshift reads no longer pace themselves to the two-second measured bitrate. The three-second delay is still enforced by the delayed readable edge, and libVLC's PCR-driven demux clock now sees unthrottled input, matching the GStreamer timeshift reader. Supersedes the read-pacing part of the earlier "Feed VLC DVB-C" item. Builds and unit tests pass; runtime audio continuity on DVB-C is unverified.
- [x] GStreamer RTP appsrc handoff raised from 128 datagrams / 256 KiB (about 170 ms at 8 Mbit/s) to 4096 datagrams / 4 MiB. A decoder or UI stall no longer drops RTP datagrams, while steady-state latency is unchanged because the queue normally stays empty. Runtime verification with the jitterbuffer loss and late counters is pending.
- [x] Timeshift disk writes no longer hold the store state lock. The writer reserves its segment position under the lock, writes through a duplicated handle with positional I/O, then publishes the new length under the lock. Readers and window queries never wait on a disk write. Writers and resets are serialised by a separate I/O gate, always taken before the state lock. Unit tests pass, including a regression test that reads complete while the gate is held; live HDD timeshift verification is pending.
- [x] A dropped timeshift writer chunk no longer erases the rewind window. The writer worker used to delete every retained segment after any queue loss, so each logged "fell behind" event reset the mandatory three-second history and forced playback to rebuffer. Gaps now stay in the ring with absolute offsets intact. Contended queue locks get a bounded retry before a chunk counts as lost, and the queue holds about 9 s of SAT>IP datagrams. Runtime verification on a live DVB-C stream is pending.
- [x] Cold starts get a 30-second grace period before a video stall can restart the channel. Restarts during the first-frame window repeated the same startup, so arte never reached its first frame in live logs. Transport (RTP) stalls are still caught after five seconds. Runtime verification is pending.
- [x] The VLC readout shows timeshift bytes delivered to libVLC. Input starvation (bytes stop) can now be told apart from decoder stalls (bytes keep arriving, frames stop). Runtime verification is pending.
- [x] A tuner lease dropped without teardown (a cancelled or replaced channel task) now sends RTSP TEARDOWN in the background, so the FRITZ!Box tuner slot is released without waiting for the 60-second session timeout. Runtime verification is pending.
- [x] The VLC readout shows the worst frame gap over the last 10 s. The last-frame age is a snapshot at redraw time and usually reads 0.0 s, so it can miss short hitches. A gap still in progress counts toward the worst value. Runtime verification is pending.
- [x] Right-click toggles a favourite on release, with no hold required. The earlier 550 ms hold made a normal right-click do nothing. The channel list filter now has three states (all, favourites only, not favourites only), cycled from the toolbar button. Runtime verification is pending.
- [x] Optional automatic black-bar crop on the VLC path, switched from the playbar (scissors icon, with an on/off tooltip) so it can be changed quickly per channel. The detector samples the newest RGBA frame twice a second, reading only edge-band pixels. A crop applies after three identical samples, and the display shader maps the cropped area with no extra copy. The setting is off by default. Runtime verification on letterboxed and pillarboxed channels is pending. A band line now counts as black at 80% of samples instead of 95%, so a channel logo inside the black band (for example arte) no longer stops the crop; a picture edge with more bright content still does. Runtime verification on arte is pending.
- [ ] First-tune timing log. The first channel tune after app start logs the time from the click to the first RTP packet, the first timeshift write and the first video frame. Needed to find why only the first tune can stall in "Buffering". Runtime data pending.
- [ ] VLC video uses vmem RGBA, so libVLC converts every decoded frame on the CPU and the UI then uploads full RGBA frames to the GPU. Evaluate I420 vmem with YUV-to-RGB in the shader, measuring CPU use and dropped-frame counters on a live 1080i50 service first.
- [ ] GStreamer deinterlaces and converts to RGBA on the CPU for every frame. Compare hardware-decoder availability and CPU load on the target machine before changing the deinterlace or conversion path.
- [ ] **Audio-first acceptance:** with the 3-second delay kept, measure audio underruns and A/V drift for both engines under a DVB-C channel switch, a long session and a UI redraw-heavy interaction such as opening the guide.

### Release gate
- [ ] Run formatting, workspace checks, regression tests, Clippy and optimized build on the current main commit. The 2026-12-31 manual run at `fbed8b6` failed at `cargo fmt --check`; later changes have not yet been verified by CI.
- [ ] Complete live FRITZ!Box runtime validation before claiming the audited features are complete.


- [x] Playback readout keeps a fixed width for the last-frame age and the worst frame gap. Both values are zero-padded to five digits (`00040 ms`), so the row no longer jumps as the numbers change. Visual check on the device is pending.

- [x] The app logs a warning when the kernel grants the RTP receive queue less than the 32 MiB requested, naming the size and `net.core.rmem_max`. Runtime check after raising the sysctl is pending.

- [x] The SAT>IP log reports RTP arrival pauses of 1 s or more, with the last sequence number, and skipped sequence numbers, so stalls can be told apart from packets lost before the app reads them. Runtime data from a Disney Channel stall is pending.
