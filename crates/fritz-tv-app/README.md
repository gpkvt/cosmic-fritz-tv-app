# COSMIC application shell

This crate is the native libcosmic desktop application. It provides the TV,
Radio, Guide and Recordings navigation areas and the initial channel/preview
layout.

The UI is intentionally separate from the core SAT>IP and playlist logic.
Playlist import, EPG persistence, and an embedded GStreamer video surface are
being added as separate layers; the current preview is a placeholder and does
not claim to play video yet.
