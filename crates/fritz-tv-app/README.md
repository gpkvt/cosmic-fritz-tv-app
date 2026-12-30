# COSMIC application

This crate contains the native libcosmic desktop application and coordinates the TV, Radio, Guide, Recordings and Settings areas.

It connects the user interface to the workspace's domain, persistence and playback crates. The embedded video surface displays frames delivered by the GStreamer playback layer; it is not an external media-player window.

See the [project documentation](https://gpkvt.github.io/cosmic-fritz-tv-app/) for setup, feature details and architecture.
