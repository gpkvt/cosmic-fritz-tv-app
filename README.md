# COSMIC FRITZ! TV

A native COSMIC TV and radio application for SAT>IP servers, initially targeting
the AVM FRITZ!Box 6690 Cable.

## Current implementation

This first source drop establishes the reusable backend foundation:

- Generic Extended M3U parsing (`#EXTM3U`, `#EXTINF`, VLC attributes,
  `#EXTVLCOPT`, groups and arbitrary stream URLs).
- SAT>IP RTSP session setup with DVB-C tune parameters.
- Correct use of the server-assigned `com.ses.streamID` for PLAY and TEARDOWN.
- RTP/RTCP UDP socket allocation before SETUP.
- Unit tests for playlist metadata and SAT>IP URI generation.

It deliberately does not claim that media playback is complete yet. The next
implementation layer connects received RTP transport-stream payloads to
GStreamer, followed by the libcosmic application shell.

## Build

On Pop!_OS 24.04 / Ubuntu 24.04, install build dependencies from the system
repositories:

```sh
sudo apt install build-essential pkg-config libssl-dev
cargo test --workspace
```

Rust toolchain installation is intentionally not prescribed here; use the
toolchain already managed on the system.

## Playlist support

The importer accepts ordinary M3U/M3U8 files. SAT>IP tuning can be supplied in
the stream URL query, for example:

`rtsp://192.168.42.1:554/?src=1&freq=240&msys=dvbc&sr=6900&mtype=256qam&pids=all`

Regular HTTP(S) streams are retained as ordinary stream URLs. Channel type can
be inferred from `group-title` or an explicit `radio`/`tv` group; otherwise the
entry is classified as TV.

## Architecture direction

- `fritz-tv-core`: playlist, SAT>IP, tuner/session and EPG domain logic.
- `fritz-tv-ui`: native libcosmic application.
- GStreamer: transport-stream demux and playback.
- SQLite: channel metadata, EPG and persistent reminders.
