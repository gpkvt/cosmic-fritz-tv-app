---
title: FRITZ!Box and SAT>IP
---

## Overview

SAT>IP carries broadcast television over an IP network. COSMIC FRITZ! TV discovers compatible SAT>IP servers, establishes RTSP sessions, receives RTP packets containing MPEG transport stream data, and passes the stream to GStreamer.

A FRITZ!Box with its DVB-C/SAT>IP server enabled can provide the tuner and stream source. The FRITZ!Box model, firmware, broadcast signal and available tuner capacity determine which channels can be received.

## Network basics

- The desktop and SAT>IP server must be able to communicate over the local network.
- Allow the discovery traffic used by SSDP and the RTSP/RTP traffic negotiated for the stream.
- Avoid guest Wi-Fi or client-isolation networks that prevent local device discovery or peer traffic.
- Prefer a stable wired connection for the desktop and SAT>IP server where practical.
- Do not assume that successful discovery proves that a channel can be tuned or streamed.

The application uses the RTSP stream ID returned by the server for subsequent stream control. A successful RTSP SETUP alone does not prove that the selected frequency carries a valid transport stream.

## Channel lists

The application can import ordinary M3U/M3U8 files. FRITZ!Box firmware commonly exposes HD and SD channel lists at paths such as:

- `/dvb/m3u/tvhd.m3u`
- `/dvb/m3u/tvsd.m3u`

These paths are firmware-dependent and are not a documented public AVM API. They may require FRITZ!OS challenge-response authentication or may not be available on a particular model/firmware. If automatic retrieval fails, export `tv.m3u` from the FRITZ!Box web interface and import it through the application.

Imported playlist URLs and channel metadata are treated as untrusted input. Do not publish a real playlist if it contains private stream addresses or credentials.

## DVB-C tuning

DVB-C SAT>IP entries encode tuning values such as frequency, symbol rate, modulation and system in the channel URL. A generic example using a documentation-only IP address is:

```text
rtsp://192.0.2.1:554/?freq=386&bw=8&msys=dvbc&mtype=256qam&sr=6900&pids=0,16,17,18
```

The exact values must come from the channel list and the local DVB-C network. Do not copy example tuning values as a configuration for a different provider.

## HD and SD variants

When a playlist provides matching HD and SD variants, the application can group them into one channel entry. Auto quality mode can switch between variants using SAT>IP RTCP quality observations; manual HD or SD selection keeps the chosen variant until Auto is selected again.

## Tuner capacity and background guide scanning

Each SAT>IP stream consumes tuner/server resources. The application shares tuner capacity between playback and background DVB EIT collection. The guide scanner only leases an immediately idle tuner and should not interrupt active playback. If all tuners are occupied, guide collection waits.

A channel change or recording may fail if the server has no free tuner. Diagnose tuner availability before changing application buffering or recovery timeouts.

## Teletext and multiplex packets

Teletext data is carried in the broadcast multiplex. The application requests the multiplex so the Teletext PID remains available to the decoder. This increases the received multiplex bitrate compared with requesting only the selected service PIDs.

## Troubleshooting SAT>IP

1. Confirm the SAT>IP server is enabled in the FRITZ!Box interface.
2. Confirm the desktop and FRITZ!Box can communicate on the same local network.
3. Confirm that the imported channel URL contains valid tuning parameters.
4. Test more than one channel to distinguish a channel/multiplex issue from a general connection issue.
5. Check application diagnostics for RTSP setup, RTP reception, decoder output and rendered frames.

See the [troubleshooting guide]({{ '/troubleshooting/' | relative_url }}) before changing network or playback parameters.
