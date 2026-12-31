# User guide

## Main workspace

COSMIC FRITZ! TV keeps the main workspace deliberately compact. The navigation bar uses icon-only tabs to leave room for the video and page content. Hover over an icon to see its name.

The visible tabs are:

- **Live TV** — channel and station browsing with the active playback controls.
- **Programme Guide** — the electronic programme guide (EPG).
- **Recordings** — scheduled and completed recordings.
- **TXT (Teletext)** — broadcast Teletext for the currently playing service, when available.
- **Settings** — application, playback and picture settings.
- **Log** — available when the log view is enabled.

Visible tabs share the available navigation width evenly. The optional Log tab participates in the same layout when present.

## Favourites

The star control next to the channel list toggles the favourites filter. Its icon is the only visible label; hover over it to see whether it will show favourites only or all channels. The filter does not remove or modify channel entries.

## Video while navigating

The current playback session is shared across workspace tabs. Opening the Guide, Recordings, Teletext, Settings or Log does not intentionally retune the channel or restart the decoder. Where a decoded video frame is available, the video remains visible behind the page's translucent glass surface in the shared playback area.

The Live TV page keeps the video, programme progress and playback controls together. It does not duplicate the programme guide below the video.

## Programme Guide

The Guide uses the available screen height for its programme table. Search is optional and hidden until explicitly opened, so the guide remains usable with a remote or without a nearby keyboard. The video remains part of the shared playback view while browsing the guide.

Guide data can come from imported XMLTV files and from DVB EIT data collected by the background scanner. Programme reminders are scheduled five minutes before a programme starts; the application must be running to deliver them.

## TXT (Teletext)

The TXT tab uses broadcast Teletext from the currently selected channel. Availability depends on whether the service's multiplex carries Teletext. Page 100 is the initial page. Use the page controls to enter a page, move to adjacent pages, select a common page or choose a subpage. Zoom and transparent-background options affect the Teletext presentation, not the underlying live video.

Teletext decoding requires the GStreamer Bad Plug-ins package containing the `teletextdec` element (Ubuntu/Pop!_OS package: `gstreamer1.0-plugins-bad`).

## Playback and recording

Changing workspace tabs is separate from changing channels. Channel changes and stream recovery are handled by the playback pipeline; navigating the UI should not be used as a playback recovery mechanism.

Recording playback can coexist with an active capture. Active recording files are protected from deletion. Growing recordings can be played while capture continues, with pause/resume and seek controls; the live-edge action returns playback to the newest captured data.

Some of these workflows still require verification against a live FRITZ!Box SAT>IP tuner and real broadcast services. See the repository's `TODO.md` for the current validation list.
