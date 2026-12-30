---
title: Getting started
---

## Requirements

COSMIC FRITZ! TV is a native Linux desktop application designed for COSMIC. Live SAT>IP television requires a reachable SAT>IP server and a compatible channel list. Ordinary M3U/M3U8 streams can be used without a FRITZ!Box.

The application uses:

- Rust and Cargo for the application and workspace crates.
- libcosmic for the desktop interface.
- GStreamer for stream handling, audio and video playback.
- SQLite for the local channel and programme library.
- GStreamer Bad Plug-ins for DVB Teletext decoding (`teletextdec`).
- VA-API GStreamer elements for optional hardware video decoding where supported by the system.

## Install build dependencies

On Pop!_OS or Ubuntu, install native dependencies from the distribution repositories:

```sh
sudo apt install cargo rustc build-essential cmake pkgconf libexpat1-dev libfontconfig-dev libfreetype-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan-dev libsqlite3-dev libdbus-1-dev libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly gstreamer1.0-libav gstreamer1.0-pulseaudio
```

The available Rust compiler must satisfy the version required by the libcosmic revision used by the repository. Check it with `rustc --version`. Prefer the official toolchain packages provided by your distribution.

## Build and install

Clone the repository:

```sh
git clone https://github.com/gpkvt/cosmic-fritz-tv-app.git
cd cosmic-fritz-tv-app
make install
```

The Makefile's `install` target pulls the default branch, builds the optimized application, installs the executable, desktop entry and icon into the user-local `~/.local` hierarchy, and restarts the application if it is running.

To remove the user-local installation, run `make uninstall` from the repository.

## First launch

1. Open **COSMIC FRITZ! TV** from the COSMIC application launcher.
2. Import an M3U/M3U8 playlist, or open Settings to discover/configure a SAT>IP source.
3. Select a channel or radio station to begin playback.
4. Import an XMLTV guide if you have one. For SAT>IP DVB-C lineups, the application can also collect broadcast EIT programme data in the background when tuner capacity is available.

A FRITZ!Box may expose HD and SD playlists through firmware-specific paths. If automatic import is unavailable, export the channel list from the FRITZ!Box web interface and import the resulting M3U file.

## Local data

The channel library and related persistent data are stored in SQLite at:

```text
$XDG_DATA_HOME/cosmic-fritz-tv/tv.sqlite3
```

When `XDG_DATA_HOME` is not set, this normally resolves to:

```text
~/.local/share/cosmic-fritz-tv/tv.sqlite3
```

Keep a backup before manually changing or removing application data.
