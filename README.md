# COSMIC FRITZ! TV

**A native television application for COSMIC Desktop.**

COSMIC FRITZ! TV connects to SAT>IP television servers such as an AVM FRITZ!Box and also supports ordinary M3U/M3U8 playlists. It brings live TV, radio, programme information, recordings and DVB Teletext into a native COSMIC application.

<p align="center">
  <a href="https://gpkvt.github.io/cosmic-fritz-tv-app/">Documentation & website</a> ·
  <a href="https://github.com/gpkvt/cosmic-fritz-tv-app/issues">Report a problem</a> ·
  <a href="CONTRIBUTING.md">Contribute</a>
</p>

## Highlights

- Native COSMIC desktop interface.
- SAT>IP discovery, tuning and live DVB-C playback.
- M3U/M3U8 channel and radio playlist import.
- HD/SD channel grouping and quality selection.
- Programme guide from XMLTV and broadcast DVB EIT data.
- DVB Teletext where it is present in the broadcast multiplex.
- Programme reminders and recording support.
- GStreamer playback with VA-API H.264 hardware decoding when available, and software decoding fallback when the VA-API decoder plugin is unavailable.

See the [feature guide](https://gpkvt.github.io/cosmic-fritz-tv-app/features/) for implementation details and limitations.

## Getting started

The project targets Linux desktops running COSMIC. Build dependencies are provided by the official Pop!_OS/Ubuntu package repositories.

Install the native dependencies:

```sh
sudo apt install cargo rustc build-essential cmake pkgconf libexpat1-dev libfontconfig-dev libfreetype-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan-dev libsqlite3-dev libdbus-1-dev libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly gstreamer1.0-libav gstreamer1.0-pulseaudio
```

Clone the repository and install:

```sh
git clone https://github.com/gpkvt/cosmic-fritz-tv-app.git
cd cosmic-fritz-tv-app
make install
```

The `make install` target pulls the latest default-branch changes, builds the optimized application, installs the binary, desktop entry and icon under `~/.local`, then restarts the application. Check the [getting started guide](https://gpkvt.github.io/cosmic-fritz-tv-app/getting-started/) for the full setup and runtime requirements.

## Documentation

The [COSMIC FRITZ! TV documentation site](https://gpkvt.github.io/cosmic-fritz-tv-app/) includes:

- [Getting started](https://gpkvt.github.io/cosmic-fritz-tv-app/getting-started/)
- [Features and current limitations](https://gpkvt.github.io/cosmic-fritz-tv-app/features/)
- [FRITZ!Box and SAT>IP](https://gpkvt.github.io/cosmic-fritz-tv-app/sat-ip/)
- [Troubleshooting](https://gpkvt.github.io/cosmic-fritz-tv-app/troubleshooting/)
- [Architecture and real-time design](https://gpkvt.github.io/cosmic-fritz-tv-app/architecture/)
- [Development guide](https://gpkvt.github.io/cosmic-fritz-tv-app/development/)

Project policies: [Contributing](CONTRIBUTING.md) · [Support](SUPPORT.md) · [Accessibility](ACCESSIBILITY.md) · [Security](SECURITY.md) · [Code of Conduct](CODE_OF_CONDUCT.md) · [AI Usage](AI_USAGE.md).

## Project structure

| Crate | Responsibility |
| --- | --- |
| `fritz-tv-core` | Playlist parsing, SAT>IP and EPG domain logic |
| `fritz-tv-store` | SQLite persistence |
| `fritz-tv-playback` | GStreamer playback and video-frame delivery |
| `fritz-tv-app` | Native COSMIC interface and application orchestration |

## Project status

COSMIC FRITZ! TV is under active development. Features and hardware combinations are still being validated; consult the documentation and issue tracker for current limitations. A successful build does not by itself establish reliable playback with every SAT>IP server or stream.

## License

GNU General Public License v3.0 or later. See [LICENSE](LICENSE).
