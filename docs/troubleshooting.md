---
title: Troubleshooting
---

Use the application diagnostics and isolate the failing stage before changing settings. Network reception, demuxing, decoding, audio output and rendering are separate parts of the media path.

## No SAT>IP server found

- Confirm the SAT>IP server is enabled.
- Ensure local network discovery is not blocked by guest Wi-Fi, client isolation or firewall rules.
- Confirm that the desktop and server are on a network that permits multicast discovery and local peer communication.
- Try importing an exported M3U playlist to distinguish discovery problems from channel-list problems.

## Channel does not start

- Check whether the channel URL contains the expected DVB-C tuning parameters.
- Verify that the FRITZ!Box has a free tuner.
- Try another channel, preferably on a different multiplex.
- Check whether RTSP SETUP and PLAY succeed and whether RTP packets arrive.
- Remember that successful RTSP setup does not guarantee a valid transport stream.

## Video freezes or stutters

Do not immediately increase buffers or timeouts. First determine whether the problem is caused by:

1. Missing or irregular RTP packets.
2. Kernel socket receive overflow or application queue drops.
3. MPEG-TS demux starvation.
4. Decoder starvation or decoder errors.
5. Frame delivery or rendering delays.

Compare packet reception, queue/drop diagnostics, decoder output and rendered-frame activity. A live player should discard media that is already too late rather than accumulating stale data.

## High CPU usage

Check which decoder is selected in the application diagnostics. H.264 playback can use GStreamer's VA-API `vah264dec` when the plugin and driver are available. The software decoder is used if the VA-API decoder factory is not installed.

Useful system checks include:

```sh
gst-inspect-1.0 vah264dec
gst-inspect-1.0 avdec_h264
ls -l /dev/dri/renderD*
```

A detected hardware decoder does not prove that a particular stream negotiated successfully with it. Confirm the actual decoder-start diagnostics during playback.

## Audio is silent or stops

Check the complete audio path rather than assuming the system sink is responsible:

- Is audio present in the incoming transport stream?
- Does the demuxer expose the expected audio pad?
- Does the decoder produce audio buffers?
- Do conversion/resampling elements negotiate successfully?
- Does the audio sink receive buffers and report errors?

Include the relevant sanitized diagnostics when reporting the issue.

## Teletext is unavailable

Teletext is broadcast data, not a feature present on every channel. Confirm that the selected multiplex carries Teletext and that the GStreamer Bad Plug-ins package containing `teletextdec` is installed.

## Guide data is missing

- XMLTV data must be imported separately.
- DVB EIT collection depends on the broadcaster transmitting schedule data.
- The background scanner only uses an idle tuner; it does not interrupt live playback.
- Channel matching depends on service IDs, playlist IDs and names being compatible.

## Reporting a problem

Use the [GitHub issue chooser](https://github.com/gpkvt/cosmic-fritz-tv-app/issues/new/choose). Include the application commit, distribution and COSMIC versions, GStreamer version, source type and concise reproduction steps.

Before posting logs or playlists, remove passwords, authentication data, private stream URLs, public IP addresses and personal network details. Never attach a real channel export without checking it for private information.
