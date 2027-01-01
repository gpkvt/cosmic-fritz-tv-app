# COSMIC FRITZ! TV

A native COSMIC TV application for DVB-C tuners (using SAT>IP) and ordinary M3U/M3U8 playlists. The first target is the AVM FRITZ!Box 6690 Cable, but the playlist and playback architecture is not AVM-specific.

## Current implementation

- **Native COSMIC shell** with Live TV, Programme Guide, Recordings and Settings sections.
- **FRITZ!Box DVB-C tuner discovery and channel import** through SSDP and `fritz.box` DNS. Settings can fetch the commonly exposed `/dvb/m3u/tvhd.m3u` and `/dvb/m3u/tvsd.m3u` lists directly, with optional FRITZ!OS challenge-response login. These playlist paths are not documented by AVM and may vary by firmware; manual export of `tv.m3u` through the FRITZ!Box web interface and ordinary M3U import remain available as a fallback.
- **Station artwork**: reads `tvg-logo` / `logo` metadata from imported M3U lists and caches image assets locally for the channel list, guide and programme information overlay. The FRITZ!Box M3U endpoints may not include logo metadata; there is no documented separate public FRITZ!Box channel-logo API.
- **HD/SD channel variants**: matching HD and SD entries are combined into one channel row. FRITZ!Box imports retain whether an entry came from the HD or SD list, so even identical channel names are grouped correctly; ordinary M3U imports also recognize explicit HD/SD name suffixes. The player exposes Auto, HD and SD quality choices; Auto falls back to SD after 8 seconds at SAT>IP RTCP quality 5/15 or lower, and returns to HD after 30 seconds at 11/15 or higher. Manual HD/SD selection disables automatic switching until Auto is selected again.
- **M3U/M3U8 import** through the desktop file chooser.
- **Generic playlist parsing** for `#EXTM3U`, `#EXTINF`, quoted attributes, `#EXTGRP`, `#EXTVLCOPT`, absolute and relative stream URLs.
- **Persistent channel library** in SQLite under `$XDG_DATA_HOME/cosmic-fritz-tv/tv.sqlite3` (normally `~/.local/share/cosmic-fritz-tv/tv.sqlite3`).
- **XMLTV guide import** with timezone-aware start/stop parsing, channel-ID/name matching, persistent programme listings and chronological guide display.
- **Live and background DVB EIT ingestion** from SAT>IP MPEG-TS PID 0x0012, including section reassembly and short-event/category descriptor parsing. A shared four-slot tuner pool is used by playback and the guide scanner. The scanner cycles unique DVB-C multiplexes using a non-blocking idle-tuner lease, requests only PAT/EIT PIDs (`0,18`), collects schedule data for up to 60 seconds per multiplex, sends RTSP keepalives, and releases the tuner before moving on. If all tuners are busy it retries shortly; it never interrupts live playback. EIT service IDs are matched to numeric M3U `tvg-id` values when available.
- **Persistent programme reminders** scheduled five minutes before start, with a 30-second scheduler and desktop notifications through the session notification service.
- **Selectable playback engines**: Settings offers GStreamer, VLC and Automatic. VLC embeds libVLC in the COSMIC video surface; it handles ordinary playlist URLs, DVB-C through the mandatory timeshift ring, and completed recordings. Automatic uses VLC for ordinary playlist URLs and GStreamer for DVB-C, falling back to GStreamer if libVLC is unavailable for a playlist. GStreamer is initialized lazily only when selected, so VLC playback does not instantiate GStreamer decoder or audio plugins. On Pop!_OS/Ubuntu, install the optional VLC runtime with `sudo apt install libvlc5`; use the official distribution package, not an upstream binary. VLC is the default; GStreamer remains selectable as an alternative. Unexpected playlist-engine stops trigger up to three automatic restarts with a five-second cooldown; the retry budget resets after 60 seconds of stable playback. VLC diagnostics distinguish vmem callback activity, UI frame publication and drops, and the watchdog tracks callback activity independently of UI frame-pool pressure.
- **Recording workflow**: manual and scheduled DVB-C capture, series rules, editable recording titles, five-minute pre-roll and ten-minute post-roll, recording-library playback with either engine, pause/resume, random-access seeking, growing-file playback and live-edge seeking. Recording playback does not stop an active capture; active files are protected from deletion.
- **Picture controls**: GPU-rendered brightness, contrast, gamma, zoom and Auto/4:3/16:9/Stretch aspect-ratio settings. Adjustments do not restart the stream or copy decoded frames.
- **Shared workspace playback**: Live TV, Guide, Recordings, Teletext, Settings and Log reuse the active video session. Non-TV pages place video in the shared playback area behind translucent glass content; navigating between pages does not intentionally retune or restart playback.
- **Compact navigation**: icon-only workspace tabs show their names on hover and share the available toolbar width evenly. The favourites filter is also icon-only with a hover explanation.
- **Log export**: copy the last N lines or the last N minutes from the bounded activity log.
- **Streaming recovery**: transport silence and decoder stalls are diagnosed separately; DVB-C reconnects use different grace periods and a cooldown.
- **Timeshift**: DVB-C playback always starts with a mandatory three-second live delay. Bounded RAM/disk storage retains a configurable rewind window; Settings also offers optional append-only HDD history for the current channel session. Unlimited retention automatically switches to a bounded circular window no larger than the history already retained or the configured capacity when the target filesystem reaches 25 GB free. It then stops growing, preserving the mandatory live path and free-space reserve. RAM storage remains bounded.
- **DVB Teletext**: SAT>IP playback requests the complete multiplex so the teletext PID remains available. GStreamer's `teletextdec` and libVLC's native teletext decoder can render pages over live video. Both engines support direct page selection; GStreamer additionally supports subpage selection. The shared controls include previous/next, a common-page dropdown and optional transparent black background. GStreamer additionally supports 1×–2× teletext zoom and subpage selection; libVLC supports page selection and transparency. Page, subpage and visibility are retained across automatic stream recovery. Teletext is available only on channels whose broadcast multiplex carries it.

The Guide page accepts XMLTV `.xml`, `.xmltv` and gzip-compressed `.xml.gz` guides. When SAT>IP DVB-C channels are imported, a background scanner continuously sweeps their distinct multiplexes on available tuner capacity to collect DVB EIT for the whole lineup; the scanner uses only an immediately idle tuner and does not take resources from active playback. SDT service names are matched to normalized channel names (including HD/SD suffix variants), while numeric M3U `tvg-id` values remain supported as a fallback. It matches XMLTV channel IDs against playlist `tvg-id` values and falls back to display-name matching. DVB EIT sections are also reassembled from SAT>IP transport-stream PID `0x0012`; DVB SDT PID `0x0011` supplies service names for matching EIT entries to imported channels. Reminders are stored in SQLite and the running application checks them every 30 seconds; desktop notifications use the session notification service. The application must be running for reminder delivery. The TV page includes DVB Teletext controls for page and subpage selection, previous/next navigation, a common-page dropdown, zoom and transparent-background overlay mode. The selected page and visible state are restored after automatic DVB-C stream recovery. SAT>IP requests all PIDs from the selected multiplex so teletext data is not filtered out; this increases the received multiplex bitrate compared with requesting only selected service PIDs. GStreamer uses the Bad Plug-ins `teletextdec` element from `gstreamer1.0-plugins-bad`; VLC uses its built-in teletext page API.

CI is manual-only. Run the complete workflow from GitHub Actions at a release checkpoint, not during routine development. The application imports and persists generic playlists (including FRITZ!Box-exported `tv.m3u`), restores the channel library on startup, and connects ordinary stream URLs to the selected playback engine. DVB-C SAT>IP uses a dedicated RTSP/RTP receiver and a mandatory independent timeshift ring; GStreamer consumes it through MPEG-TS appsrc/tsdemux, while libVLC consumes it through its custom media callbacks. Both engines render into the same COSMIC video surface; audio remains on the engine's native system audio output. EIT entries are matched using DVB service IDs and normalized service names where available. Multiview and picture-in-picture are intentionally excluded; playback is single-channel. Radio functionality is intentionally absent following the user's later request to remove all radio functions; it must not be reintroduced without a new request. FRITZ!Box logo retrieval tries the conventional legacy AVM path and the public AVM logo archive, but coverage still needs live-device verification. Run the manual CI workflow at the release checkpoint; routine development commits do not trigger CI. The current source still requires release-gate and live-stream verification. 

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

Displayed builds include SemVer build metadata with a unique source/build identifier (for example `0.1.0+g<commit>.b<build-id>`); release tags remain `vMAJOR.MINOR.PATCH`. The ordinary `make release` target remains build-only, so routine local builds do not change the version. After preparing a release, review and commit the updated version, then create and push the matching Git tag when publishing it. The preparation target does not commit, tag or publish automatically.

## SAT>IP

DVB-C tuning is represented as SAT>IP query parameters, for example:

`rtsp://192.168.42.1:554/?avm=1&freq=386&bw=8&msys=dvbc&mtype=256qam&sr=6900&specinv=0&pids=0,16,17,18,20`

The original channel query is preserved in RTSP SETUP, including FRITZ!Box-specific `avm=1`, `bw` and `specinv` parameters. The FRITZ!Box's assigned `com.ses.streamID` is used for subsequent PLAY and TEARDOWN requests. A successful RTSP SETUP alone does not prove that the selected frequency carries a valid transport stream.

## Planned milestones

1. Complete live SAT>IP verification against the FRITZ!Box 6690, including long-running sessions, channel changes and tuner recovery.
2. Improve DVB service-ID to playlist-channel matching and add richer guide filtering/search.
3. Multiview, picture-in-picture and saved layouts are intentionally out of scope.
4. Verify FRITZ!Box logo retrieval against the live device; do not invent an undocumented channel-list API.


## User guide

See [docs/USER_GUIDE.md](docs/USER_GUIDE.md) for workspace navigation, favourites, shared playback, the Programme Guide, Teletext and recording workflows.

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
