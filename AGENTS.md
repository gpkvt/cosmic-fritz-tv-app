# Repository instructions

These instructions apply throughout COSMIC FRITZ! TV.

## Project purpose

Build a reliable, low-latency, real-time television application for COSMIC Desktop, primarily using AVM FRITZ!Box SAT>IP and imported M3U playlists.

Treat the application as a real-time media pipeline, not conventional data-processing software.

## Real-time design principles

The fundamental networking principle is:

**Receive → publish → discard or record.**

- Receive incoming packets as quickly and predictably as possible.
- Publish them downstream without unnecessary processing or inspection.
- Discard packets that can no longer be used in time, or record them when needed for diagnostics.
- Never let non-essential work block packet reception or media delivery.
- Avoid unnecessary copying, allocations, serialization, polling and synchronization.
- Keep queues bounded and latency predictable.
- Never sacrifice live playback responsiveness to preserve stale data.

### Measure, don't guess

- Diagnose the complete media path before changing parameters.
- Never compensate for unexplained problems by arbitrarily increasing buffers, delays or timeouts.
- Distinguish network packet loss, queue drops, decoder starvation, rendering delays and synchronization problems.
- Optimize measured end-to-end latency and playback stability, not isolated benchmark numbers.
- Record enough evidence to identify which stage is responsible, without adding expensive work to time-critical paths.

### Playback integrity

- Preserve continuous audio/video delivery.
- Maintain clock-based audio/video synchronization.
- Prefer hardware decoding where reliable, with software fallback.
- Avoid unnecessary frame conversions and memory copies.
- Recover from interruptions without unnecessarily restarting the entire pipeline.
- Do not reduce source resolution, bitrate or picture quality to hide lag or instability.

### Engineering priorities

In order of importance:

1. Continuous, stable live playback.
2. Low and predictable latency.
3. Correct audio/video synchronization.
4. Resilience to network interruptions.
5. Efficient CPU, GPU and memory utilization.
6. Responsive and unobtrusive user interface.

When conventional software practices conflict with real-time requirements, prioritize predictable real-time behavior.

## Project priorities and behavior

- Preserve reliable live playback and clean recovery from transport, decoder and device failures.
- Keep the application native to COSMIC; do not replace the integrated player with an external media-player dependency.
- Keep TV and internet-radio behavior coherent while preserving their different stream and metadata capabilities.
- Treat tuner capacity, RTSP sessions, UDP sockets, GStreamer pipelines and background EIT scans as explicitly owned resources.
- Preserve channel data, favourites, ordering, settings, reminders and user recordings across changes.

## Media pipeline and networking

The media path includes SAT>IP/RTSP session setup, UDP/RTP reception, MPEG-TS handling, GStreamer processing, decoding, audio/video synchronization and frame presentation. Diagnose the complete path rather than assuming the visible symptom identifies the failing stage.

### Network reception

- Keep packet reception and publication predictable and lightweight.
- Do not put metadata parsing, database work, UI updates, synchronous logging or other non-essential work on the receive path.
- Avoid unnecessary packet inspection, copies, allocations and serialization.
- Do not introduce reliability mechanisms that preserve stale data at the expense of live playback.
- Verify actual kernel socket behavior and effective receive-buffer allocation rather than assuming requested settings were applied.
- Distinguish RTP sequence gaps, kernel receive overflows, application queue drops and downstream starvation.

### Queues and buffering

- Keep every media queue bounded.
- Understand the latency and memory consequences of each queue.
- Avoid accumulating stale media.
- Make intentional dropping behavior explicit and measurable.
- Do not add additional buffering or increase buffer sizes without identifying the measured cause.
- Do not conflate network jitter, packet loss, decoder throughput and renderer latency.

### MPEG-TS and metadata

- Keep time-critical demultiplexing and media delivery lightweight.
- Move non-essential EIT and other metadata processing away from packet reception wherever possible.
- Metadata collection must never compromise continuous playback.
- Keep metadata and channel database operations outside time-critical media paths.

### GStreamer and frame delivery

- Maintain continuous media flow and clock-based audio/video synchronization.
- Avoid unnecessary pipeline reconstruction and intermediate buffering.
- Prefer hardware decoding where reliable, with software fallback.
- Investigate actual frame memory paths, pixel formats, copies and conversions; hardware decoding alone does not guarantee GPU-native delivery.
- Optimize frame delivery to the renderer based on measurements, not assumptions.

### Recovery

Distinguish network interruption, packet loss, input starvation, queue starvation, decoder stalls, rendering stalls and audio/video synchronization failures.

- Base recovery on observed failure conditions.
- Preserve the current channel and playback state whenever possible.
- Avoid restarting or retuning the entire pipeline for every interruption.
- Avoid tight reconnect loops; use bounded retries, meaningful health signals and cooldowns.
- Recovery must not cause repeated unnecessary retunes, pipeline reconstruction or prolonged playback interruptions.
- Do not silently discard errors or report a stream as live without evidence of decoded frames.

## Resource lifecycle and concurrency

- Tuner allocation and release must be cancellation-safe.
- Use RAII for tuner-port and other resource ownership where appropriate.
- Ensure tuner reservations, RTSP sessions, sockets, tasks and GStreamer objects are released on success, error, timeout, cancellation and shutdown.
- Prevent conflicting tuner allocations.
- Keep ownership explicit.
- Handle cancellation and shutdown deliberately.
- Keep blocking I/O and expensive parsing off the COSMIC UI event loop.
- Avoid unbounded background work and unnecessary synchronization.

## Architecture

Follow the workspace's Rust edition and existing crate boundaries.

- `fritz-tv-core`: domain logic.
- `fritz-tv-store`: persistence.
- `fritz-tv-playback`: media pipeline behavior.
- `fritz-tv-app`: COSMIC UI and application orchestration.

Prefer existing dependencies and helpers. Avoid unnecessary abstractions, dependencies and architectural rewrites. Preserve existing working behavior and make focused changes.

Keep SAT>IP transport, decoder, frame delivery and GPU/UI performance diagnostics distinct. Do not infer RF quality from decoder or rendering symptoms.

Preserve HD/SD channel grouping, current filtered-list navigation semantics and independent TV/Radio favourites and ordering.

## User interface and accessibility

- Use native libcosmic widgets and existing application patterns.
- Keep the video player at the top of its section, directly below the navigation tabs, across application sections and layouts.
- Keep status information anchored and compact; let channel and station lists use available window height.
- Recalculate truncation and layout from the current window size rather than fixed assumptions.
- The Program Guide must occupy 100% of the available screen height; never constrain it to a partial-height panel.
- When the guide is open during live TV, keep playback running and display the EPG as a translucent glass overlay over the existing video frame.
- Hide guide search by default and make it explicitly invokable; the guide must remain usable with a TV remote and no nearby keyboard.
- For Recordings, Settings and Log, place live video beside the workspace on sufficiently wide windows; stack video above content on narrower windows. Reuse the active playback frame/session.
- Keep controls keyboard-accessible and provide readable status in addition to icons or color.
- Avoid redundant status rows, unnecessary redraw work and expensive per-frame UI computations.
- Respect the existing theme and user preferences.
- Keep the interface responsive without introducing unnecessary polling or work on the media path.

## Data integrity and security

- Treat imported playlists, XMLTV data, stream metadata and network responses as untrusted input.
- Validate URLs and filesystem paths; avoid shell execution for media URLs or metadata.
- Never commit credentials, private network exports, real playlists containing private URLs, local databases, personal logs or machine-specific configuration.
- Preserve existing SQLite data and make schema migrations safe and backward-compatible.
- Do not perform destructive cleanup of user data without explicit authorization.
- Keep network exposure and firewall changes outside application code unless explicitly requested.
- Keep persistence operations outside time-critical media paths.

## Diagnostics and performance work

Performance work must be evidence-based.

Before changing playback parameters:

1. Identify the affected pipeline stage.
2. Establish what is actually happening.
3. Measure the relevant behavior.
4. Identify the bottleneck.
5. Change only what is necessary.
6. Compare the result against the original behavior.

Relevant measurements include packet reception and arrival patterns, RTP sequence gaps, kernel receive-buffer allocation and overflow, queue occupancy and drops, pipeline latency, decoder throughput and starvation, frame delivery and rendering delays, audio/video synchronization, end-to-end latency and playback interruptions.

Keep diagnostic instrumentation lightweight. Avoid permanent high-frequency logging on time-critical paths, but retain useful diagnostics that distinguish failure causes.

Do not claim performance improvements without measurements.

## Repository workflow

- Inspect the current `main` branch, relevant callers, tests, documentation and open pull requests before changing code.
- Make focused changes and preserve existing licenses, CI workflows, dependencies and project documentation unless the task explicitly requires otherwise.
- Do not trigger CI reruns unless requested.
- Distinguish proposed, committed, built, tested, runtime-verified and merged changes. Never claim a check or live-stream test that was not performed.
- Do not finish after an intermediate plan when implementation is authorized; complete the feasible scope and report genuine blockers.
- Do not change unrelated functionality while fixing playback.
- Do not hide failures by suppressing diagnostics.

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

A successful compilation does not establish successful real-time playback.

## Documentation

Keep README feature claims synchronized with the implementation. Label planned, partial and unverified functionality accurately. Document configuration defaults, limitations, dependencies and migration behavior. Keep examples free of private network details and credentials.

## Definition of success

The application must deliver continuous live television with:

- Stable video, not slideshow-like playback.
- Continuous, synchronized audio.
- Low and predictable latency.
- No unexplained buffering or recurring interruptions.
- Efficient CPU and GPU utilization.
- Reliable recovery from temporary network problems.
- Responsive user interaction throughout playback.

The primary objective is reliable real-time television, not maximum buffering, maximum throughput or maximum diagnostic complexity.
