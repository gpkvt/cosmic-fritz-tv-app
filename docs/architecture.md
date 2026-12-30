---
title: Architecture
---

## Workspace

COSMIC FRITZ! TV is a Rust workspace split into focused crates:

| Crate | Responsibility |
| --- | --- |
| `fritz-tv-core` | Playlist parsing, SAT>IP URL handling and EPG domain logic |
| `fritz-tv-store` | SQLite persistence for channels, programmes and reminders |
| `fritz-tv-playback` | GStreamer playback, SAT>IP media ingestion and video-frame delivery |
| `fritz-tv-app` | Native libcosmic UI, orchestration and user interaction |

The application uses the system GStreamer installation and native COSMIC rendering stack.

## Live SAT>IP path

At a high level, live DVB playback follows this path:

```text
Channel selection
      |
      v
SAT>IP URL parsing and tuner allocation
      |
      v
RTSP SETUP / PLAY
      |
      v
RTP packet reception
      |
      v
MPEG-TS appsrc and demultiplexing
      |                         |
      v                         v
Audio decode/output       Video decode/deinterlace
                                |
                                v
                         Frame delivery
                                |
                                v
                         COSMIC presentation
```

Ordinary M3U stream URLs use GStreamer's URI playback path rather than the dedicated SAT>IP receiver.

## Real-time design

The fundamental networking rule is:

**Receive → publish → discard or record.**

The receive path should move incoming packets downstream predictably. Metadata parsing, database operations, synchronous logging and other non-essential work must not block packet reception or media delivery.

Queues remain bounded. Media that can no longer be presented on time should not accumulate indefinitely behind newer live data. Increasing a queue or timeout is not a substitute for diagnosing packet loss, queue drops, decoder starvation or rendering delays.

## Playback integrity

The priorities are:

1. Continuous, stable live playback.
2. Low and predictable latency.
3. Correct clock-based audio/video synchronization.
4. Recovery from network interruptions.
5. Efficient CPU, GPU and memory utilization.
6. Responsive user interface.

Hardware decoding is preferred when reliable, with software fallback. Hardware decoding alone does not guarantee GPU-native presentation: frame conversion, memory transfer and renderer integration must be measured independently.

## Resource ownership

SAT>IP tuner leases, RTSP sessions, UDP sockets, GStreamer pipelines and background guide scans have explicit lifecycles. Cancellation, errors and shutdown must release resources. Background EIT scanning may use only an idle tuner and must not take capacity away from active playback.

## Persistence and UI

The channel library and programme/reminder data are stored in SQLite under the user's XDG data directory. Persistence work stays outside time-critical media reception.

The video player remains at the top of its section, directly below the navigation tabs. The COSMIC UI event loop must not be blocked by network I/O, parsing or expensive playback work.
