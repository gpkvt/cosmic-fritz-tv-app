# COSMIC FRITZ! TV

A native COSMIC TV and radio application for SAT>IP servers and ordinary M3U/M3U8 playlists. The first target is the AVM FRITZ!Box 6690 Cable, but the playlist and playback architecture is not AVM-specific.

## Current implementation

- **Native COSMIC shell** with TV, Radio, Programme Guide and Recordings sections.
- **FRITZ!Box discovery** through SSDP/SAT>IP discovery, followed by automatic retrieval of the HD TV, SD TV and cable-radio M3U catalogues.
- **Station artwork**: reads `tvg-logo` / `logo` metadata from M3U and caches image assets locally for the channel and radio lists.
- **M3U/M3U8 import** through the desktop file chooser.
- **Generic playlist parsing** for `#EXTM3U`, `#EXTINF`, quoted attributes, `#EXTGRP`, `#EXTVLCOPT`, absolute and relative stream URLs.
- **Persistent channel library** in SQLite under `$XDG_DATA_HOME/cosmic-fritz-tv/tv.sqlite3` (normally `~/.local/share/cosmic-fritz-tv/tv.sqlite3`).
- **EPG domain model** with now/next lookup and programme search.
- **Reminder persistence schema** and APIs.
- **SAT>IP live playback path**: DVB-C URLs are parsed, a tuner is allocated, RTSP SETUP/PLAY uses the FRITZ!Box-assigned stream ID, RTP payloads are validated and MPEG-TS is pushed into a GStreamer appsrc/tsdemux pipeline. RTSP keepalive runs during receive timeouts; switching stations aborts the previous receiver task.
- **Radio receiver interface** with numbered station presets, classic receiver-style display, GStreamer ICY/tag metadata (artist/title) and a DAB+ metadata model for Dynamic Label, Dynamic Label Plus, service information, bitrate/stereo and slideshow artwork.

The CI workflow is temporarily manual-only while features are being integrated; run it from GitHub Actions when a milestone is ready. The current UI imports and persists generic playlists, restores the channel library on startup, and connects ordinary stream URLs to GStreamer playbin. DVB-C SAT>IP playlist entries use the dedicated RTSP/RTP receiver and a GStreamer MPEG-TS appsrc/tsdemux pipeline. Video frames are captured through appsink and rendered inside the COSMIC window; audio uses the system audio sink. Basic playback controls provide stop, mute and volume adjustment. This is the first integrated playback implementation; it has not yet been compiled or verified against live transport streams. DVB EIT/XMLTV ingestion, reminder notifications and multiview remain future work. The FRITZ!Box 6690 Cable is a DVB-C/SAT>IP device, not a terrestrial DAB+ tuner. DAB+ over-the-air reception therefore requires a compatible USB/network DAB+ receiver; the current radio UI and metadata model are prepared for that integration, but RF demodulation and DAB PAD/MOT decoding are not yet implemented.

## Workspace

- `fritz-tv-core`: playlist, SAT>IP and EPG domain logic.
- `fritz-tv-store`: SQLite channel, programme and reminder persistence.
- `fritz-tv-playback`: GStreamer URI and MPEG-TS appsrc playback, audio output and RGBA video-frame capture.
- `fritz-tv-app`: native libcosmic application, playlist import and embedded video surface.

## Build dependencies

Use the Pop!_OS/Ubuntu system repositories for native build dependencies:

```sh
sudo apt install cargo rustc build-essential cmake pkgconf libexpat1-dev libfontconfig-dev libfreetype-dev libxkbcommon-dev libsqlite3-dev libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly gstreamer1.0-libav
```

The current upstream libcosmic revision declares Rust 1.93 or newer. Check `rustc --version`; if the distro package is older, do not install an unofficial toolchain over it. We will need to pin a compatible libcosmic revision or use a newer official distribution package.

Run the backend tests:

```sh
cargo test -p fritz-tv-core -p fritz-tv-store
```

Build and launch the COSMIC shell:

```sh
cargo run -p fritz-tv-app
```

## SAT>IP

DVB-C tuning is represented as SAT>IP query parameters, for example:

`rtsp://192.168.42.1:554/?src=1&freq=240&msys=dvbc&sr=6900&mtype=256qam&pids=all`

The FRITZ!Box's assigned `com.ses.streamID` is used for subsequent PLAY and TEARDOWN requests. A successful RTSP SETUP alone does not prove that the selected frequency carries a valid transport stream.

## Planned milestones

1. Verify integrated SAT>IP live playback against the FRITZ!Box 6690 and harden tuner lifecycle/reconnect.
2. Discover the FRITZ!Box channel-logo resource paths; current imports cache logos only when the playlist exposes logo URLs.
3. Add DVB EIT and XMLTV EPG ingestion, programme search and native reminder notifications.
4. Add a DAB+ receiver backend for service discovery, Dynamic Label (DLS/DL+), and MOT slideshow decoding.
5. Implement saved multiview layouts, PiP and resource-aware tuner allocation.
