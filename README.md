# COSMIC FRITZ! TV

A native COSMIC TV and radio application for SAT>IP servers and ordinary M3U/M3U8 playlists. The first target is the AVM FRITZ!Box 6690 Cable, but the playlist and playback architecture is not AVM-specific.

## Current implementation

- **Native COSMIC shell** with TV, Radio, Programme Guide and Recordings sections.
- **FRITZ!Box SAT>IP discovery and channel import** through SSDP and `fritz.box` DNS. Settings can fetch the commonly exposed `/dvb/m3u/tvhd.m3u`, `/dvb/m3u/tvsd.m3u` and `/dvb/m3u/radio.m3u` lists directly, with optional FRITZ!OS challenge-response login. These playlist paths are not documented by AVM and may vary by firmware; manual export of `tv.m3u` through the FRITZ!Box web interface and ordinary M3U import remain available as a fallback.
- **Station artwork**: reads `tvg-logo` / `logo` metadata from imported M3U lists and caches image assets locally for the channel list, radio list, guide and programme information overlay. The FRITZ!Box M3U endpoints may not include logo metadata; there is no documented separate public FRITZ!Box channel-logo API.
- **HD/SD channel variants**: matching HD and SD entries are combined into one channel row. FRITZ!Box imports retain whether an entry came from the HD or SD list, so even identical channel names are grouped correctly; ordinary M3U imports also recognize explicit HD/SD name suffixes. The player exposes Auto, HD and SD quality choices; Auto falls back to SD after 8 seconds at SAT>IP RTCP quality 5/15 or lower, and returns to HD after 30 seconds at 11/15 or higher. Manual HD/SD selection disables automatic switching until Auto is selected again.
- **M3U/M3U8 import** through the desktop file chooser.
- **Generic playlist parsing** for `#EXTM3U`, `#EXTINF`, quoted attributes, `#EXTGRP`, `#EXTVLCOPT`, absolute and relative stream URLs.
- **Persistent channel library** in SQLite under `$XDG_DATA_HOME/cosmic-fritz-tv/tv.sqlite3` (normally `~/.local/share/cosmic-fritz-tv/tv.sqlite3`).
- **XMLTV guide import** with timezone-aware start/stop parsing, channel-ID/name matching, persistent programme listings and chronological guide display.
- **Live and background DVB EIT ingestion** from SAT>IP MPEG-TS PID 0x0012, including section reassembly and short-event/category descriptor parsing. A shared four-slot tuner pool is used by playback and the guide scanner. The scanner cycles unique DVB-C multiplexes using a non-blocking idle-tuner lease, requests only PAT/EIT PIDs (`0,18`), collects schedule data for up to 60 seconds per multiplex, sends RTSP keepalives, and releases the tuner before moving on. If all tuners are busy it retries shortly; it never interrupts live playback. EIT service IDs are matched to numeric M3U `tvg-id` values when available.
- **Persistent programme reminders** scheduled five minutes before start, with a 30-second scheduler and desktop notifications through the session notification service.
- **SAT>IP live playback path**: DVB-C URLs are parsed, a tuner is allocated, RTSP SETUP/PLAY uses the FRITZ!Box-assigned stream ID, RTP payloads are validated and MPEG-TS is pushed into a GStreamer appsrc/tsdemux pipeline. RTSP keepalive runs during receive timeouts; switching stations aborts the previous receiver task.
- **DVB Teletext**: SAT>IP playback requests the complete multiplex so the teletext PID remains available; GStreamer's `teletextdec` renders pages in the TV preview. Page entry, previous/next, Home (100), and subpage selection are available without stopping live audio/video. Teletext is available only on channels whose broadcast multiplex carries it.
- **Internet-radio display** with numbered station presets, a clean COSMIC-native digital-radio layout, GStreamer ICY/tag metadata (artist/title/album/artwork) and EPG-style now/next programme, genre, description, stream quality and slideshow fields. No DAB+ receiver or RF decoding is planned.

The Guide page accepts XMLTV `.xml`, `.xmltv` and gzip-compressed `.xml.gz` guides. When SAT>IP DVB-C channels are imported, a background scanner continuously sweeps their distinct multiplexes on available tuner capacity to collect DVB EIT for the whole lineup; the scanner uses only an immediately idle tuner and does not take resources from active playback. SDT service names are matched to normalized channel names (including HD/SD suffix variants), while numeric M3U `tvg-id` values remain supported as a fallback. It matches XMLTV channel IDs against playlist `tvg-id` values and falls back to display-name matching. DVB EIT sections are also reassembled from SAT>IP transport-stream PID `0x0012`; DVB SDT PID `0x0011` supplies service names for matching EIT entries to imported channels. Reminders are stored in SQLite and the running application checks them every 30 seconds; desktop notifications use the session notification service. The application must be running for reminder delivery. The TV page includes DVB Teletext controls for page and subpage selection, previous/next navigation and index page 100. SAT>IP requests all PIDs from the selected multiplex so teletext data is not filtered out; this increases the received multiplex bitrate compared with requesting only selected service PIDs. Teletext decoding uses the GStreamer Bad Plug-ins `teletextdec` element from `gstreamer1.0-plugins-bad`.

The CI workflow is temporarily manual-only while features are being integrated; run it from GitHub Actions when a milestone is ready. The current UI imports and persists generic playlists (including the FRITZ!Box-exported `tv.m3u`), restores the channel library on startup, and connects ordinary stream URLs to GStreamer playbin. DVB-C SAT>IP playlist entries use the dedicated RTSP/RTP receiver and a GStreamer MPEG-TS appsrc/tsdemux pipeline. Video frames are captured through appsink and rendered inside the COSMIC window; audio uses the system audio sink. Basic playback controls provide stop, mute and volume adjustment. This is the first integrated playback implementation; it has not yet been compiled or verified against live transport streams. XMLTV import, SAT>IP EIT section ingestion and desktop reminders are now implemented. EIT data is indexed by DVB service ID until a playlist exposes a matching service identifier; richer service-name mapping and multiview remain future work. Radio mode is an internet-radio player and display only. It presents station/stream metadata and EPG programme information in a modern digital-radio dashboard; it does not receive or decode DAB+.

## Workspace

- `fritz-tv-core`: playlist, SAT>IP and EPG domain logic.
- `fritz-tv-store`: SQLite channel, programme and reminder persistence.
- `fritz-tv-playback`: GStreamer URI and MPEG-TS appsrc playback, audio output and RGBA video-frame capture.
- `fritz-tv-app`: native libcosmic application, playlist import and embedded video surface.

## Build dependencies

Use the Pop!_OS/Ubuntu system repositories for native build dependencies:

```sh
sudo apt install cargo rustc build-essential cmake pkgconf libexpat1-dev libfontconfig-dev libfreetype-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan-dev libsqlite3-dev libdbus-1-dev libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly gstreamer1.0-libav gstreamer1.0-pulseaudio
```

The current upstream libcosmic revision declares Rust 1.93 or newer. Check `rustc --version`; if the distro package is older, do not install an unofficial toolchain over it. We will need to pin a compatible libcosmic revision or use a newer official distribution package.

The repository includes a Makefile for common development tasks. Install native dependencies from the system repositories, then build and launch:

```sh
make deps
make
make run
```

Useful targets include `make check`, `make test`, `make fmt`, `make fmt-check`, `make clippy`, and `make clean`. Install the release binary, desktop entry and icon into the user-local `~/.local` hierarchy with `make install`; use `make uninstall` to remove them. Override `PREFIX`, `BINDIR` or `DATADIR` when needed.

`make` builds the optimized application. `make test` runs tests across the entire workspace.

## Versioning and releases

All workspace crates inherit one version from `[workspace.package]` in the root `Cargo.toml`. Before each release, run `make prepare-release`; this increments the patch version and builds the optimized application. Choose another SemVer component with `make prepare-release VERSION_PART=minor` or `VERSION_PART=major`. For a version-only change, use `make bump-version VERSION_PART=patch` (also accepts `minor` and `major`).

The ordinary `make release` target remains build-only, so routine local builds do not change the version. After preparing a release, review and commit the updated version, then create and push the matching Git tag when publishing it. The preparation target does not commit, tag or publish automatically.

## SAT>IP

DVB-C tuning is represented as SAT>IP query parameters, for example:

`rtsp://192.168.42.1:554/?avm=1&freq=386&bw=8&msys=dvbc&mtype=256qam&sr=6900&specinv=0&pids=0,16,17,18,20`

The original channel query is preserved in RTSP SETUP, including FRITZ!Box-specific `avm=1`, `bw` and `specinv` parameters. The FRITZ!Box's assigned `com.ses.streamID` is used for subsequent PLAY and TEARDOWN requests. A successful RTSP SETUP alone does not prove that the selected frequency carries a valid transport stream.

## Planned milestones

1. Verify integrated SAT>IP live playback against the FRITZ!Box 6690 and harden tuner lifecycle/reconnect.
2. Add a verified FRITZ!Box channel-list API only if AVM exposes one; current firmware workflow uses the official exported M3U file and caches logos only when the playlist exposes logo URLs.
3. Improve DVB service-ID to playlist-channel matching and add richer guide filtering/search.
4. Keep radio now/next programme information refreshed during playback and merge station-provided stream metadata.
5. Implement saved multiview layouts, PiP and resource-aware tuner allocation.


## Project policies

- [Contributing](CONTRIBUTING.md)
- [Support](SUPPORT.md)
- [Code of Conduct](CODE_OF_CONDUCT.md)
- [Accessibility](ACCESSIBILITY.md)
- [Security policy](SECURITY.md)
- [AI Usage Policy](AI_USAGE.md)
- [Authors and acknowledgements](AUTHORS.md)
- [Repository instructions for contributors and coding agents](AGENTS.md)

## License

This project is licensed under the [GNU General Public License v3.0 or later](LICENSE).
