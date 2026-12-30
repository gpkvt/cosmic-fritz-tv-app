---
title: Features
---

This page describes the implemented application areas and important constraints. Availability depends on the input playlist, broadcast stream, SAT>IP server and installed GStreamer plugins.

## Live TV and radio

- Native COSMIC interface with Live TV, Radio, Guide, Recordings and Settings areas.
- M3U/M3U8 playlist import, including common EXTINF metadata and stream URL forms.
- Persistent channel library and station artwork when logo URLs are provided by the playlist.
- HD/SD variants can be grouped into one channel row. The player provides Auto, HD and SD quality choices where matching variants exist.
- Ordinary stream URLs use GStreamer's URI playback path. DVB-C SAT>IP entries use the dedicated RTSP/RTP and MPEG-TS path.

## SAT>IP

The application discovers SAT>IP servers on the local network and uses RTSP to allocate and control streams. DVB-C channel tuning parameters are carried through the SAT>IP request. See [FRITZ!Box and SAT>IP]({{ '/sat-ip/' | relative_url }}) for details and caveats.

## Programme guide

- XMLTV guide import supports XML and gzip-compressed XML.
- Broadcast DVB EIT data can be collected from SAT>IP multiplexes.
- Programme listings are matched using available service IDs, playlist IDs and channel names.
- Programme reminders are persisted and scheduled five minutes before programme start. The application must be running for reminder notifications to be delivered.

The background EIT scanner uses an immediately idle tuner and must not interrupt live playback. Guide coverage depends on what the broadcaster transmits and what the channel list exposes for matching.

## Teletext

DVB Teletext is decoded from the selected broadcast multiplex using GStreamer's `teletextdec` element. Page entry, previous/next navigation, index page 100 and subpage selection are available.

Teletext is only available when the selected channel's multiplex carries Teletext data and the required GStreamer plugin is installed. SAT>IP requests the multiplex so Teletext packets are not filtered out; this can increase the received bitrate.

## Playback acceleration

The H.264 playback path prefers the GStreamer VA-API `vah264dec` element when it is installed. The software `avdec_h264` decoder is selected when the VA-API decoder factory is unavailable. MPEG-2 currently uses the software decoder path.

Hardware decoding does not mean the entire video path stays on the GPU: frame conversion, transfer and presentation may still involve CPU memory. Actual performance depends on the driver, stream format, GStreamer plugins and renderer.

## Recording

The application includes recording and scheduling components. Supported behavior depends on the selected source and available tuner resources. Do not assume that a recording can start concurrently with playback if the SAT>IP server has no free tuner capacity.

## Current development status

The project is under active development. Multiview/PiP, broader DVB service matching and additional playback resilience work remain areas for improvement. Check the issue tracker for current work and report reproducible problems with sanitized diagnostics.
