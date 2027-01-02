# Changelog

No version has been released yet. The entries up to January 2027 were collected afterwards from the README and the merged pull requests.

## Unreleased

### Live TV

- Discover the DVB-C tuners of a FRITZ!Box and import its channels, or import any M3U or M3U8 playlist.
- Play with VLC or GStreamer. HD and SD variants share one row, with automatic or manual choice of the quality.
- Adjust picture and aspect ratio, and optionally crop black bars with a button in the playback bar. A channel logo inside the bar does not stop the crop.
- Show DVB teletext over the live picture.
- Mark favorites with a right-click, and filter by favorites or by all other channels.

### Guide and recordings

- Fill the programme guide from DVB data or XMLTV files, and get reminders before a programme starts.
- Record manually, on schedule or as a series, and play recordings that are still running.

### Timeshift

- Pause and rewind live TV, in memory or on disk, with an optional longer history per channel.
- Keep the history when the writer drops data, and fall back to memory when the disk fails.

### Playback stability

- Give audio priority in the playback pipelines, and allow more time for the first start.
- Show frame counters, frame timing and the worst gap of the last 10 seconds in the playback readout.
- Log pauses and lost packets in the RTP stream, and warn when the receive buffer is smaller than requested.

### Installation

- `make install` installs the app for your account.
