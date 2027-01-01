use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use url::Url;

#[derive(Debug, Clone)]
pub struct SatIpTarget {
    pub server: SocketAddr,
    pub rtp_port: u16,
    pub rtcp_port: u16,
    pub timeout: Duration,
}

impl SatIpTarget {
    pub fn new(server: SocketAddr, rtp_port: u16) -> Self {
        Self {
            server,
            rtp_port,
            rtcp_port: rtp_port.saturating_add(1),
            timeout: Duration::from_secs(2),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DvbCParams {
    pub source: u8,
    pub frequency_mhz: u32,
    pub symbol_rate: u32,
    pub modulation: String,
    pub pids: String,
    /// Preserve the original SAT>IP query so vendor-specific parameters
    /// (notably FRITZ!Box's avm=1, bw and specinv) survive RTSP SETUP.
    pub parameters: Vec<(String, String)>,
}

impl DvbCParams {
    /// Extract DVB-C tuning fields from a generic M3U RTSP URL.
    /// Non-DVB-C or non-RTSP URLs return Ok(None).
    pub fn from_satip_url(url: &Url) -> Result<Option<Self>, SatIpError> {
        if url.scheme() != "rtsp" {
            return Ok(None);
        }
        let parameters: Vec<(String, String)> = url
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        let fields: std::collections::HashMap<String, String> =
            parameters.iter().cloned().collect();
        if !fields
            .get("msys")
            .is_some_and(|value| value.eq_ignore_ascii_case("dvbc"))
        {
            return Ok(None);
        }

        let parse_number = |key: &str, default: Option<&str>| -> Result<u32, SatIpError> {
            let raw = fields
                .get(key)
                .map(String::as_str)
                .or(default)
                .ok_or_else(|| SatIpError::Protocol(format!("SAT>IP URL is missing {key}")))?;
            raw.parse::<u32>()
                .map_err(|_| SatIpError::Protocol(format!("invalid SAT>IP {key}: {raw}")))
        };

        let source = parse_number("src", Some("1"))?;
        if source == 0 || source > u8::MAX as u32 {
            return Err(SatIpError::Protocol(
                "SAT>IP source must be between 1 and 255".into(),
            ));
        }
        let frequency_mhz = parse_number("freq", None)?;
        let symbol_rate = parse_number("sr", None)?;
        if frequency_mhz == 0 || symbol_rate == 0 {
            return Err(SatIpError::Protocol(
                "SAT>IP frequency and symbol rate must be positive".into(),
            ));
        }

        Ok(Some(Self {
            source: source as u8,
            frequency_mhz,
            symbol_rate,
            modulation: fields
                .get("mtype")
                .cloned()
                .unwrap_or_else(|| "256qam".into()),
            pids: fields.get("pids").cloned().unwrap_or_else(|| "all".into()),
            parameters,
        }))
    }

    pub fn satip_uri(&self, server: SocketAddr) -> Url {
        let mut url = Url::parse(&format!("rtsp://{server}/"))
            .expect("socket address makes a valid RTSP URL");
        if self.parameters.is_empty() {
            url.query_pairs_mut()
                .append_pair("src", &self.source.to_string())
                .append_pair("freq", &self.frequency_mhz.to_string())
                .append_pair("msys", "dvbc")
                .append_pair("mtype", &self.modulation)
                .append_pair("sr", &self.symbol_rate.to_string())
                .append_pair("pids", &self.pids);
        } else {
            let mut query = url.query_pairs_mut();
            for (key, value) in &self.parameters {
                query.append_pair(key, value);
            }
        }
        // SAT>IP defines pids as a comma-separated list. Keep the commas
        // literal: some embedded SAT>IP servers (including FRITZ!Box) treat
        // percent-encoded commas as part of a single PID token.
        if let Some(query) = url.query() {
            let query = query.replace("%2C", ",").replace("%2c", ",");
            url.set_query(Some(&query));
        }
        url
    }
}

#[derive(Debug, Error)]
pub enum SatIpError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("RTSP or RTP operation timed out")]
    Timeout,
    #[error("RTSP/RTP protocol error: {0}")]
    Protocol(String),
    #[error("RTSP request failed: {0}")]
    Rejected(String),
}

/// SAT>IP tuner reception status decoded from an RTCP APP announcement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SatIpRtcpStatus {
    pub version: String,
    pub tuner_id: u32,
    pub level: u8,
    pub locked: bool,
    pub quality: u8,
    pub frequency: String,
    pub bandwidth: String,
    pub modulation_system: String,
    pub modulation: String,
    pub symbol_rate: String,
    pub raw: String,
}

impl SatIpRtcpStatus {
    /// Parse SES1 APP announcements from an RTCP compound datagram.
    pub fn parse_compound(datagram: &[u8]) -> Result<Vec<Self>, SatIpError> {
        let mut statuses = Vec::new();
        let mut offset = 0usize;
        while offset < datagram.len() {
            if datagram.len() - offset < 4 {
                return Err(SatIpError::Protocol("truncated RTCP header".into()));
            }
            let header = &datagram[offset..];
            if header[0] >> 6 != 2 {
                return Err(SatIpError::Protocol("unsupported RTCP version".into()));
            }
            let packet_len = (u16::from_be_bytes([header[2], header[3]]) as usize + 1) * 4;
            if packet_len < 4 || packet_len > header.len() {
                return Err(SatIpError::Protocol("invalid RTCP packet length".into()));
            }
            let packet = &header[..packet_len];
            if packet[1] == 204 && packet.len() >= 16 && &packet[8..12] == b"SES1" {
                let string_len = u16::from_be_bytes([packet[14], packet[15]]) as usize;
                if 16 + string_len > packet.len() {
                    return Err(SatIpError::Protocol(
                        "RTCP APP string length exceeds packet".into(),
                    ));
                }
                let raw = std::str::from_utf8(&packet[16..16 + string_len])
                    .map_err(|_| SatIpError::Protocol("RTCP APP payload is not UTF-8".into()))?
                    .trim_matches(char::from(0))
                    .trim()
                    .to_owned();
                let fields: std::collections::HashMap<&str, &str> = raw
                    .split(';')
                    .filter_map(|part| part.split_once('='))
                    .collect();
                if let (Some(version), Some(tuner)) = (fields.get("ver"), fields.get("tuner")) {
                    let values: Vec<&str> = tuner.split(',').collect();
                    if values.len() >= 9 {
                        let parse = |index: usize, name: &str| -> Result<u32, SatIpError> {
                            values[index].parse::<u32>().map_err(|_| {
                                SatIpError::Protocol(format!("invalid RTCP tuner {name}"))
                            })
                        };
                        statuses.push(Self {
                            version: (*version).to_owned(),
                            tuner_id: parse(0, "ID")?,
                            level: parse(1, "level")?.min(255) as u8,
                            locked: parse(2, "lock")? != 0,
                            quality: parse(3, "quality")?.min(255) as u8,
                            frequency: values[4].to_owned(),
                            bandwidth: values[5].to_owned(),
                            modulation_system: values[6].to_owned(),
                            modulation: values[7].to_owned(),
                            symbol_rate: values[8].to_owned(),
                            raw: raw.clone(),
                        });
                    }
                }
            }
            offset += packet_len;
        }
        Ok(statuses)
    }
}

/// Kernel receive queue requested for RTP. Linux grants at most
/// `net.core.rmem_max` (doubled), so a smaller grant is reported by
/// [`receive_buffer_shortfall`].
pub const RTP_RECEIVE_BUFFER_BYTES: usize = 32 * 1024 * 1024;

/// Warning text when the kernel granted less RTP queue than requested, or
/// `None` when the grant is enough.
pub fn receive_buffer_shortfall(actual_bytes: usize, requested_bytes: usize) -> Option<String> {
    (actual_bytes < requested_bytes).then(|| {
        format!(
            "RTP socket receive buffer is {} KiB, below the {} MiB requested. Raise net.core.rmem_max to at least {} bytes so bursts are not lost.",
            actual_bytes / 1024,
            requested_bytes / (1024 * 1024),
            requested_bytes
        )
    })
}

/// Bind a non-blocking UDP socket with an explicitly sized receive queue.
fn bind_udp_socket(
    port: u16,
    receive_buffer_bytes: usize,
) -> Result<(UdpSocket, usize), SatIpError> {
    use socket2::{Domain, Protocol, SockAddr, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_recv_buffer_size(receive_buffer_bytes)?;
    // Linux may cap SO_RCVBUF below the requested value. Record the value the
    // kernel actually allocated so packet-loss diagnosis is based on reality.
    let actual_receive_buffer_bytes = socket.recv_buffer_size()?;
    socket.bind(&SockAddr::from(SocketAddr::from(([0, 0, 0, 0], port))))?;
    socket.set_nonblocking(true)?;
    let socket: std::net::UdpSocket = socket.into();
    Ok((UdpSocket::from_std(socket)?, actual_receive_buffer_bytes))
}

pub struct RtspSession {
    control: Arc<tokio::sync::Mutex<TcpStream>>,
    target: SatIpTarget,
    cseq: AtomicU32,
    session_id: String,
    stream_id: u32,
    pub rtp: UdpSocket,
    pub rtcp: UdpSocket,
    /// Actual kernel-allocated RTP receive queue size (SO_RCVBUF).
    pub rtp_receive_buffer_bytes: usize,
    /// Transport parameters negotiated by the SAT>IP server in the SETUP response.
    pub negotiated_transport: Option<String>,
    /// Exact RTSP SETUP exchange for diagnostics.
    pub setup_request: String,
    pub setup_response: String,
    /// Exact RTSP PLAY exchange for diagnostics.
    pub play_request: String,
    pub play_response: String,
}

impl RtspSession {
    /// Bind RTP sockets, SETUP the requested tuner and PLAY its assigned stream ID.
    pub async fn tune(target: SatIpTarget, params: &DvbCParams) -> Result<Self, SatIpError> {
        // SAT>IP carries the complete transport stream over UDP. The
        // operating-system default receive queue can be only a few hundred
        // kilobytes, which is not enough to absorb brief scheduling/decoder
        // stalls on a busy desktop. Give RTP a larger bounded kernel queue.
        let (rtp, rtp_receive_buffer_bytes) =
            bind_udp_socket(target.rtp_port, RTP_RECEIVE_BUFFER_BYTES)?;
        let (rtcp, _) = bind_udp_socket(target.rtcp_port, 256 * 1024)?;
        let mut control = timeout(target.timeout, TcpStream::connect(target.server))
            .await
            .map_err(|_| SatIpError::Timeout)??;

        let uri = params.satip_uri(target.server).to_string();
        let setup = format!(
            "SETUP {uri} RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP;unicast;client_port={}-{}\r\n\r\n",
            target.rtp_port, target.rtcp_port
        );
        let response = exchange(&mut control, &setup, target.timeout).await?;
        ensure_ok(&response)?;

        let session_id = header(&response, "Session")
            .ok_or_else(|| SatIpError::Protocol("missing Session header".into()))?
            .split(';')
            .next()
            .unwrap()
            .trim()
            .to_owned();
        let stream_id = header(&response, "com.ses.streamID")
            .ok_or_else(|| SatIpError::Protocol("missing com.ses.streamID header".into()))?
            .parse::<u32>()
            .map_err(|_| SatIpError::Protocol("invalid stream ID".into()))?;
        let negotiated_transport = header(&response, "Transport").map(str::to_owned);

        let mut session = Self {
            control: Arc::new(tokio::sync::Mutex::new(control)),
            target,
            cseq: AtomicU32::new(1),
            session_id,
            stream_id,
            rtp,
            rtcp,
            rtp_receive_buffer_bytes,
            negotiated_transport,
            setup_request: setup,
            setup_response: response,
            play_request: String::new(),
            play_response: String::new(),
        };
        session.play().await?;
        Ok(session)
    }

    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub async fn play(&mut self) -> Result<(), SatIpError> {
        let cseq = self.cseq.fetch_add(1, Ordering::Relaxed) + 1;
        let uri = self.stream_uri();
        let req = format!(
            "PLAY {uri} RTSP/1.0\r\nCSeq: {cseq}\r\nSession: {}\r\n\r\n",
            self.session_id
        );
        let mut control = self.control.lock().await;
        let response = exchange(&mut control, &req, self.target.timeout).await?;
        self.play_request = req;
        self.play_response = response.clone();
        ensure_ok(&response)
    }

    /// Keep a SAT>IP session alive before the server-advertised timeout expires.
    ///
    /// SAT>IP 1.2.2 specifies OPTIONS against the server root URI for
    /// session keepalive. The Session header associates the request with the
    /// active SETUP session; the stream URI is not used for this method.
    pub async fn keep_alive(&self) -> Result<(String, String), SatIpError> {
        let cseq = self.cseq.fetch_add(1, Ordering::Relaxed) + 1;
        let uri = format!("rtsp://{}/", self.target.server);
        // Keepalive must use the same persistent RTSP control connection that
        // created the session. Opening a new TCP connection and sending
        // Connection: close can receive a harmless 200 OPTIONS response without
        // refreshing the FRITZ!Box's original SETUP session. That leaves the
        // 60-second session timer running and stops RTP even though the client
        // believes it has kept the stream alive.
        let req = format!(
            "OPTIONS {uri} RTSP/1.0\r\nCSeq: {cseq}\r\nSession: {}\r\n\r\n",
            self.session_id
        );
        let mut control = self.control.lock().await;
        let response = timeout(
            self.target.timeout,
            exchange(&mut control, &req, self.target.timeout),
        )
        .await
        .map_err(|_| SatIpError::Timeout)??;
        ensure_ok(&response)?;
        if let Some(response_cseq) =
            header(&response, "CSeq").filter(|value| value.parse::<u32>().ok() != Some(cseq))
        {
            return Err(SatIpError::Protocol(format!(
                "keepalive CSeq mismatch: sent {cseq}, received {response_cseq}"
            )));
        }
        if let Some(response_session) = header(&response, "Session") {
            let response_session = response_session.split(';').next().unwrap_or("").trim();
            if response_session != self.session_id {
                return Err(SatIpError::Protocol(format!(
                    "keepalive Session mismatch: expected {}, received {response_session}",
                    self.session_id
                )));
            }
        }
        Ok((req, response))
    }

    /// Change channels inside the existing SAT>IP session with PLAY.
    /// The SAT>IP specification explicitly supports this without a new SETUP.
    pub async fn play_channel(&self, params: &DvbCParams) -> Result<(), SatIpError> {
        // A channel change is part of the existing SETUP session. Keep it on
        // the same persistent RTSP control connection as PLAY and OPTIONS;
        // some SAT>IP servers (notably FRITZ!Box) do not refresh a session
        // when an in-session request is sent on a new, immediately closed TCP
        // connection.
        let mut control = self.control.lock().await;
        let query = params
            .satip_uri(self.target.server)
            .query()
            .unwrap_or("")
            .to_owned();
        let uri = format!("{}?{query}", self.stream_uri());
        let cseq = self.cseq.fetch_add(1, Ordering::Relaxed) + 1;
        let req = format!(
            "PLAY {uri} RTSP/1.0\r\nCSeq: {cseq}\r\nSession: {}\r\n\r\n",
            self.session_id
        );
        let response = timeout(
            self.target.timeout,
            exchange(&mut control, &req, self.target.timeout),
        )
        .await
        .map_err(|_| SatIpError::Timeout)??;
        ensure_ok(&response)?;
        if let Some(response_cseq) =
            header(&response, "CSeq").filter(|value| value.parse::<u32>().ok() != Some(cseq))
        {
            return Err(SatIpError::Protocol(format!(
                "channel-change CSeq mismatch: sent {cseq}, received {response_cseq}"
            )));
        }
        Ok(())
    }

    pub async fn teardown(&mut self) -> Result<(), SatIpError> {
        let cseq = self.cseq.fetch_add(1, Ordering::Relaxed) + 1;
        let uri = self.stream_uri();
        let req = format!(
            "TEARDOWN {uri} RTSP/1.0\r\nCSeq: {cseq}\r\nSession: {}\r\n\r\n",
            self.session_id
        );
        let mut control = self.control.lock().await;
        let response = exchange(&mut control, &req, self.target.timeout).await?;
        ensure_ok(&response)
    }

    pub async fn receive_rtcp(
        &self,
        buffer: &mut [u8],
    ) -> Result<(usize, SocketAddr), std::io::Error> {
        self.rtcp.recv_from(buffer).await
    }

    pub async fn receive_rtp(
        &self,
        buffer: &mut [u8],
    ) -> Result<(usize, SocketAddr), std::io::Error> {
        self.rtp.recv_from(buffer).await
    }

    pub async fn receive_rtp_timeout(
        &self,
        buffer: &mut [u8],
    ) -> Result<(usize, SocketAddr), SatIpError> {
        timeout(self.target.timeout, self.rtp.recv_from(buffer))
            .await
            .map_err(|_| SatIpError::Timeout)?
            .map_err(SatIpError::Io)
    }

    fn stream_uri(&self) -> String {
        format!("rtsp://{}/stream={}", self.target.server, self.stream_id)
    }
}

/// A pause in arrivals that is reported to the playback log.
const RTP_PAUSE_REPORT: std::time::Duration = std::time::Duration::from_secs(1);

/// Reports RTP arrival pauses and skipped sequence numbers, so a stall can be
/// told apart from a gap in what the server sent. Reordered or duplicate
/// packets are not reported.
#[derive(Debug, Default)]
pub struct RtpArrivalMonitor {
    last: Option<(u16, std::time::Instant)>,
}

impl RtpArrivalMonitor {
    /// Record a packet that arrived at `now`. Returns a log line if it followed
    /// a pause or skipped sequence numbers.
    pub fn observe(&mut self, sequence: u16, now: std::time::Instant) -> Option<String> {
        let mut notes = Vec::new();
        if let Some((previous, at)) = self.last {
            let pause = now.saturating_duration_since(at);
            if pause >= RTP_PAUSE_REPORT {
                notes.push(format!(
                    "RTP paused for {:.1} s after sequence {previous}",
                    pause.as_secs_f64()
                ));
            }
            let skipped = sequence.wrapping_sub(previous.wrapping_add(1));
            if skipped != 0 && skipped < 0x8000 {
                notes.push(format!(
                    "RTP sequence skipped {skipped} packet(s): {previous} -> {sequence}"
                ));
            }
        }
        self.last = Some((sequence, now));
        (!notes.is_empty()).then(|| notes.join("; "))
    }
}

#[cfg(test)]
mod rtp_arrival_tests {
    use super::RtpArrivalMonitor;
    use std::time::{Duration, Instant};

    #[test]
    fn steady_arrivals_are_silent() {
        let start = Instant::now();
        let mut monitor = RtpArrivalMonitor::default();
        assert_eq!(monitor.observe(10, start), None);
        assert_eq!(monitor.observe(11, start + Duration::from_millis(20)), None);
    }

    #[test]
    fn a_pause_is_reported_with_the_last_sequence() {
        let start = Instant::now();
        let mut monitor = RtpArrivalMonitor::default();
        monitor.observe(10, start);
        let note = monitor
            .observe(11, start + Duration::from_millis(5_400))
            .unwrap();
        assert_eq!(note, "RTP paused for 5.4 s after sequence 10");
    }

    #[test]
    fn skipped_sequence_numbers_are_counted_across_the_wrap() {
        let start = Instant::now();
        let mut monitor = RtpArrivalMonitor::default();
        monitor.observe(65_534, start);
        let note = monitor
            .observe(2, start + Duration::from_millis(10))
            .unwrap();
        assert_eq!(note, "RTP sequence skipped 3 packet(s): 65534 -> 2");
    }

    #[test]
    fn a_reordered_packet_is_not_reported_as_a_gap() {
        let start = Instant::now();
        let mut monitor = RtpArrivalMonitor::default();
        monitor.observe(10, start);
        monitor.observe(12, start + Duration::from_millis(10));
        assert_eq!(monitor.observe(11, start + Duration::from_millis(20)), None);
    }
}

/// A parsed RTP packet. The payload borrows the caller's receive buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpPacket<'a> {
    pub marker: bool,
    pub payload_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: &'a [u8],
}

impl<'a> RtpPacket<'a> {
    pub fn parse(packet: &'a [u8]) -> Result<Self, SatIpError> {
        if packet.len() < 12 {
            return Err(SatIpError::Protocol(
                "RTP packet is shorter than its fixed header".into(),
            ));
        }
        if packet[0] >> 6 != 2 {
            return Err(SatIpError::Protocol("unsupported RTP version".into()));
        }

        let csrc_count = (packet[0] & 0x0f) as usize;
        let has_extension = packet[0] & 0x10 != 0;
        let has_padding = packet[0] & 0x20 != 0;
        let mut payload_start = 12usize
            .checked_add(csrc_count * 4)
            .ok_or_else(|| SatIpError::Protocol("RTP header length overflow".into()))?;
        if payload_start > packet.len() {
            return Err(SatIpError::Protocol("truncated RTP CSRC list".into()));
        }

        if has_extension {
            if packet.len() < payload_start + 4 {
                return Err(SatIpError::Protocol(
                    "truncated RTP extension header".into(),
                ));
            }
            let words =
                u16::from_be_bytes([packet[payload_start + 2], packet[payload_start + 3]]) as usize;
            payload_start = payload_start
                .checked_add(4 + words * 4)
                .ok_or_else(|| SatIpError::Protocol("RTP extension length overflow".into()))?;
            if payload_start > packet.len() {
                return Err(SatIpError::Protocol("truncated RTP extension data".into()));
            }
        }

        let mut payload_end = packet.len();
        if has_padding {
            let padding = *packet.last().unwrap() as usize;
            if padding == 0 || padding > payload_end.saturating_sub(payload_start) {
                return Err(SatIpError::Protocol("invalid RTP padding length".into()));
            }
            payload_end -= padding;
        }

        Ok(Self {
            marker: packet[1] & 0x80 != 0,
            payload_type: packet[1] & 0x7f,
            sequence_number: u16::from_be_bytes([packet[2], packet[3]]),
            timestamp: u32::from_be_bytes(packet[4..8].try_into().unwrap()),
            ssrc: u32::from_be_bytes(packet[8..12].try_into().unwrap()),
            payload: &packet[payload_start..payload_end],
        })
    }

    /// Return MPEG-TS payload from an RFC 2250 / SAT>IP RTP packet.
    pub fn mpeg_ts(&self) -> Result<&'a [u8], SatIpError> {
        if self.payload_type != 33 {
            return Err(SatIpError::Protocol(format!(
                "expected MPEG-TS RTP payload type 33, received {}",
                self.payload_type
            )));
        }
        if self.payload.is_empty() || !self.payload.len().is_multiple_of(188) {
            return Err(SatIpError::Protocol(
                "RTP payload is not a whole number of 188-byte TS packets".into(),
            ));
        }
        if self
            .payload
            .as_chunks::<188>()
            .0
            .iter()
            .any(|ts| ts[0] != 0x47)
        {
            return Err(SatIpError::Protocol(
                "MPEG-TS sync byte 0x47 is missing".into(),
            ));
        }
        Ok(self.payload)
    }
}

/// Result of inserting one RTP payload into a bounded reorder window.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RtpReorderResult {
    /// MPEG-TS payloads emitted in RTP sequence order.
    pub payloads: Vec<Vec<u8>>,
    /// True when the reorder window had to skip a missing packet.
    pub discontinuity: bool,
}

struct PendingRtpPayload {
    payload: Vec<u8>,
    arrived: Instant,
}

/// Bounded RTP sequence reorderer with an optional playout hold.
///
/// The hold delays emission by the configured network-buffer duration, giving
/// packets time to arrive out of order before the payload is committed to disk.
pub struct RtpReorderBuffer {
    expected: Option<u16>,
    pending: std::collections::HashMap<u16, PendingRtpPayload>,
    max_pending: usize,
    latency: Duration,
}

impl RtpReorderBuffer {
    /// Construct a reorderer that emits contiguous packets immediately.
    pub fn new(max_pending: usize) -> Self {
        Self::with_latency(max_pending, Duration::ZERO)
    }

    pub fn with_latency(max_pending: usize, latency: Duration) -> Self {
        Self {
            expected: None,
            pending: std::collections::HashMap::new(),
            max_pending: max_pending.max(1),
            latency,
        }
    }

    pub fn reset(&mut self) {
        self.expected = None;
        self.pending.clear();
    }

    pub fn push(&mut self, sequence: u16, payload: &[u8]) -> RtpReorderResult {
        if self.expected.is_none() {
            self.expected = Some(sequence);
        }
        let expected = self.expected.unwrap();
        let distance = sequence.wrapping_sub(expected);
        if distance >= 0x8000 {
            return RtpReorderResult::default();
        }
        self.pending
            .entry(sequence)
            .or_insert_with(|| PendingRtpPayload {
                payload: payload.to_vec(),
                arrived: Instant::now(),
            });

        let mut result = RtpReorderResult::default();
        self.drain_ready(Instant::now(), &mut result);

        if self.pending.len() >= self.max_pending && !self.pending.is_empty() {
            let expected = self.expected.unwrap();
            let next = self
                .pending
                .keys()
                .copied()
                .min_by_key(|sequence| sequence.wrapping_sub(expected));
            if let Some(next) = next {
                if next != expected {
                    self.expected = Some(next);
                    result.discontinuity = true;
                }
                self.drain_ready_force(&mut result.payloads);
            }
        }
        result
    }

    fn drain_ready(&mut self, now: Instant, result: &mut RtpReorderResult) {
        while let Some(expected) = self.expected {
            if self
                .pending
                .get(&expected)
                .is_some_and(|packet| now.saturating_duration_since(packet.arrived) < self.latency)
            {
                break;
            }
            if let Some(packet) = self.pending.remove(&expected) {
                result.payloads.push(packet.payload);
                self.expected = Some(expected.wrapping_add(1));
                continue;
            }

            // A zero-latency reorderer preserves the original behaviour:
            // wait for a missing sequence until the bounded window fills.
            // A configured network-buffer delay permits skipping only after
            // the out-of-order packet has aged through that hold interval.
            if self.latency.is_zero() {
                break;
            }
            let next = self
                .pending
                .iter()
                .min_by_key(|(sequence, _)| sequence.wrapping_sub(expected));
            let Some((next_sequence, next_packet)) = next else {
                break;
            };
            if now.saturating_duration_since(next_packet.arrived) < self.latency {
                break;
            }
            self.expected = Some(*next_sequence);
            result.discontinuity = true;
        }
    }

    fn drain_ready_force(&mut self, output: &mut Vec<Vec<u8>>) {
        while let Some(expected) = self.expected {
            let Some(packet) = self.pending.remove(&expected) else {
                break;
            };
            output.push(packet.payload);
            self.expected = Some(expected.wrapping_add(1));
        }
    }
}

/// RAII reservation for a local RTP/RTCP port pair while RTSP SETUP is in flight.
/// Unlike TunerLease, this also covers cancellation before a session is constructed.
struct PortReservation {
    port: Option<u16>,
    available_ports: Arc<Mutex<Vec<u16>>>,
}

impl PortReservation {
    fn new(port: u16, available_ports: Arc<Mutex<Vec<u16>>>) -> Self {
        Self {
            port: Some(port),
            available_ports,
        }
    }

    fn release(mut self) -> u16 {
        self.port.take().expect("reserved tuner port is present")
    }
}

impl Drop for PortReservation {
    fn drop(&mut self) {
        let _ = self.port.take().and_then(|port| {
            self.available_ports
                .lock()
                .ok()
                .map(|mut ports| ports.push(port))
        });
    }
}

/// Limits concurrent tuner sessions and assigns a local RTP/RTCP port pair to each.
#[derive(Clone)]
pub struct TunerPool {
    server: SocketAddr,
    timeout: Duration,
    permits: Arc<Semaphore>,
    // Serializes permit acquisition so secondary leases cannot race a primary tune
    // for the final reserved frontend.
    allocation: Arc<tokio::sync::Mutex<()>>,
    available_ports: Arc<Mutex<Vec<u16>>>,
    capacity: usize,
}

impl TunerPool {
    /// Discover the number of DVB-C frontends advertised by the SAT>IP server.
    /// The SAT>IP SDP session name is authoritative; never guess a tuner count.
    pub async fn discover(server: SocketAddr, first_rtp_port: u16) -> Result<Self, SatIpError> {
        let count = discover_dvbc_frontends(server, Duration::from_secs(5)).await?;
        Self::new(server, count, first_rtp_port)
    }

    pub fn new(
        server: SocketAddr,
        max_tuners: usize,
        first_rtp_port: u16,
    ) -> Result<Self, SatIpError> {
        if max_tuners == 0 {
            return Err(SatIpError::Protocol(
                "tuner pool must contain at least one tuner".into(),
            ));
        }
        let mut ports = Vec::with_capacity(max_tuners);
        for index in 0..max_tuners {
            let offset = u16::try_from(index)
                .ok()
                .and_then(|n| n.checked_mul(2))
                .ok_or_else(|| SatIpError::Protocol("too many tuner slots".into()))?;
            let port = first_rtp_port
                .checked_add(offset)
                .ok_or_else(|| SatIpError::Protocol("RTP port range overflows".into()))?;
            if port == 0 || port == u16::MAX {
                return Err(SatIpError::Protocol("invalid RTP/RTCP port pair".into()));
            }
            ports.push(port);
        }
        Ok(Self {
            server,
            timeout: Duration::from_secs(5),
            permits: Arc::new(Semaphore::new(max_tuners)),
            allocation: Arc::new(tokio::sync::Mutex::new(())),
            available_ports: Arc::new(Mutex::new(ports)),
            capacity: max_tuners,
        })
    }

    /// Number of independently tunable frontends discovered from SAT>IP SDP.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub async fn tune(&self, params: &DvbCParams) -> Result<TunerLease, SatIpError> {
        let allocation = self.allocation.lock().await;
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| SatIpError::Protocol("tuner pool is closed".into()))?;
        let port = self
            .available_ports
            .lock()
            .map_err(|_| SatIpError::Protocol("tuner port allocator is poisoned".into()))?
            .pop()
            .ok_or_else(|| SatIpError::Protocol("tuner port allocator is empty".into()))?;
        // Reserve the local port before awaiting RTSP SETUP. If this future is
        // cancelled (for example, by a rapid channel change), Drop returns the
        // port instead of permanently shrinking the pool.
        let reservation = PortReservation::new(port, self.available_ports.clone());
        drop(allocation);

        let mut target = SatIpTarget::new(self.server, port);
        target.timeout = self.timeout;
        let session = RtspSession::tune(target, params).await?;
        let port = reservation.release();
        Ok(TunerLease {
            session: Some(session),
            port: Some(port),
            available_ports: self.available_ports.clone(),
            _permit: permit,
        })
    }

    /// Acquire a tuner for secondary/background work only when immediately idle,
    /// always leaving one frontend available for primary live playback.
    /// The allocation lock makes the spare-slot check atomic with primary acquisition.
    pub async fn try_tune(&self, params: &DvbCParams) -> Result<Option<TunerLease>, SatIpError> {
        let allocation = self.allocation.lock().await;
        if self.permits.available_permits() <= 1 {
            return Ok(None);
        }
        let permit = match self.permits.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(tokio::sync::TryAcquireError::NoPermits) => return Ok(None),
            Err(tokio::sync::TryAcquireError::Closed) => {
                return Err(SatIpError::Protocol("tuner pool is closed".into()));
            }
        };
        let port = self
            .available_ports
            .lock()
            .map_err(|_| SatIpError::Protocol("tuner port allocator is poisoned".into()))?
            .pop()
            .ok_or_else(|| SatIpError::Protocol("tuner port allocator is empty".into()))?;
        let reservation = PortReservation::new(port, self.available_ports.clone());
        drop(allocation);
        let mut target = SatIpTarget::new(self.server, port);
        target.timeout = self.timeout;
        let session = RtspSession::tune(target, params).await?;
        let port = reservation.release();
        Ok(Some(TunerLease {
            session: Some(session),
            port: Some(port),
            available_ports: self.available_ports.clone(),
            _permit: permit,
        }))
    }
}

/// Owns a live RTSP session and its tuner slot. Dropping it releases local resources.
pub struct TunerLease {
    session: Option<RtspSession>,
    port: Option<u16>,
    available_ports: Arc<Mutex<Vec<u16>>>,
    _permit: OwnedSemaphorePermit,
}

impl TunerLease {
    pub fn session(&self) -> &RtspSession {
        self.session.as_ref().expect("lease session is present")
    }
    pub fn session_mut(&mut self) -> &mut RtspSession {
        self.session.as_mut().expect("lease session is present")
    }

    pub async fn teardown(mut self) -> Result<(), SatIpError> {
        // Channel changes must not wait for a slow or missing TEARDOWN reply.
        // The request is still sent on the existing RTSP control connection;
        // bound the acknowledgement wait so a server that has already stopped
        // streaming cannot hold the next tune behind its control timeout.
        // Taking the session makes the later Drop a no-op for RTSP.
        let Some(mut session) = self.session.take() else {
            return Ok(());
        };
        match timeout(Duration::from_millis(300), session.teardown()).await {
            Ok(result) => result,
            Err(_) => Ok(()),
        }
    }
}

impl Drop for TunerLease {
    fn drop(&mut self) {
        // A lease dropped without teardown (a cancelled or replaced channel
        // task) must still release its FRITZ!Box session. Otherwise the tuner
        // slot stays occupied until the RTSP session times out.
        if let Some(mut session) = self.session.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(async move {
                let _ = timeout(Duration::from_millis(300), session.teardown()).await;
            });
        }
        let _ = self.port.take().and_then(|port| {
            self.available_ports
                .lock()
                .ok()
                .map(|mut ports| ports.push(port))
        });
    }
}

/// Query RTSP DESCRIBE and read the DVB-C frontend count from the
/// SAT>IP SDP session line: s=SatIPServer:1 <sat>,<terr>,<cable>.
pub async fn discover_dvbc_frontends(
    server: SocketAddr,
    wait: Duration,
) -> Result<usize, SatIpError> {
    let mut control = timeout(wait, TcpStream::connect(server))
        .await
        .map_err(|_| SatIpError::Timeout)??;
    let request =
        format!("DESCRIBE rtsp://{server}/ RTSP/1.0\r\nCSeq: 1\r\nAccept: application/sdp\r\n\r\n");
    let response = exchange(&mut control, &request, wait).await?;
    ensure_ok(&response)?;
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .ok_or_else(|| SatIpError::Protocol("SAT>IP DESCRIBE response has no SDP body".into()))?;
    let line = body
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("s=SatIPServer:"))
        .ok_or_else(|| {
            SatIpError::Protocol("SAT>IP SDP does not advertise frontend capacity".into())
        })?;
    let (_, counts) = line
        .split_once(char::is_whitespace)
        .ok_or_else(|| SatIpError::Protocol("invalid SAT>IP frontend declaration".into()))?;
    let mut values = counts.split(',').map(str::trim);
    let _satellite = values
        .next()
        .ok_or_else(|| SatIpError::Protocol("missing satellite frontend count".into()))?;
    let _terrestrial = values
        .next()
        .ok_or_else(|| SatIpError::Protocol("missing terrestrial frontend count".into()))?;
    let cable = values
        .next()
        .ok_or_else(|| SatIpError::Protocol("missing cable frontend count".into()))?;
    let count = cable
        .parse::<usize>()
        .map_err(|_| SatIpError::Protocol("invalid DVB-C frontend count in SAT>IP SDP".into()))?;
    if count == 0 {
        return Err(SatIpError::Protocol(
            "SAT>IP server advertises no DVB-C frontends".into(),
        ));
    }
    Ok(count)
}

async fn exchange(
    stream: &mut TcpStream,
    request: &str,
    wait: Duration,
) -> Result<String, SatIpError> {
    stream.write_all(request.as_bytes()).await?;
    let mut response = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    loop {
        let count = timeout(wait, stream.read(&mut chunk))
            .await
            .map_err(|_| SatIpError::Timeout)??;
        if count == 0 {
            break;
        }
        response.extend_from_slice(&chunk[..count]);
        if response.windows(4).any(|w| w == b"\r\n\r\n") {
            let text = String::from_utf8_lossy(&response).into_owned();
            let content_length = header(&text, "Content-Length")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            let header_end = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            if response.len() >= header_end + content_length {
                break;
            }
        }
        if response.len() > 64 * 1024 {
            return Err(SatIpError::Protocol("response exceeds 64 KiB".into()));
        }
    }
    Ok(String::from_utf8_lossy(&response).into_owned())
}

fn header<'a>(response: &'a str, name: &str) -> Option<&'a str> {
    response.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then_some(value.trim())
    })
}

fn ensure_ok(response: &str) -> Result<(), SatIpError> {
    let status = response.lines().next().unwrap_or_default();
    if status.contains(" 200 ") {
        Ok(())
    } else {
        Err(SatIpError::Rejected(status.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_satip_dvbc_frontend_count() {
        let response = "RTSP/1.0 200 OK\r\nContent-Type: application/sdp\r\n\r\nv=0\r\ns=SatIPServer:1 0,0,4\r\n";
        let body = response.split_once("\r\n\r\n").unwrap().1;
        let line = body
            .lines()
            .find(|line| line.starts_with("s=SatIPServer:"))
            .unwrap();
        let (_, counts) = line.split_once(char::is_whitespace).unwrap();
        assert_eq!(
            counts.split(',').nth(2).unwrap().parse::<usize>().unwrap(),
            4
        );
    }

    #[test]
    fn cancelled_tune_reservation_returns_port() {
        let ports = Arc::new(Mutex::new(vec![15000]));
        {
            let port = ports.lock().unwrap().pop().unwrap();
            let _reservation = PortReservation::new(port, ports.clone());
            assert!(ports.lock().unwrap().is_empty());
        }
        assert_eq!(*ports.lock().unwrap(), vec![15000]);
    }

    #[test]
    fn successful_tune_reservation_transfers_port_without_returning_it() {
        let ports = Arc::new(Mutex::new(vec![15000]));
        let port = ports.lock().unwrap().pop().unwrap();
        let reservation = PortReservation::new(port, ports.clone());
        assert_eq!(reservation.release(), 15000);
        assert!(ports.lock().unwrap().is_empty());
    }

    #[test]
    fn rtp_reorder_buffer_restores_sequence_order_and_ignores_duplicates() {
        let mut reorder = RtpReorderBuffer::new(8);
        assert_eq!(reorder.push(10, b"a").payloads, vec![b"a".to_vec()]);
        assert!(reorder.push(12, b"c").payloads.is_empty());
        assert_eq!(
            reorder.push(11, b"b").payloads,
            vec![b"b".to_vec(), b"c".to_vec()]
        );
        assert!(reorder.push(11, b"duplicate").payloads.is_empty());
    }

    #[test]
    fn rtp_reorder_buffer_handles_sequence_wraparound() {
        let mut reorder = RtpReorderBuffer::new(8);
        assert_eq!(reorder.push(u16::MAX, b"a").payloads, vec![b"a".to_vec()]);
        assert!(reorder.push(1, b"c").payloads.is_empty());
        assert_eq!(
            reorder.push(0, b"b").payloads,
            vec![b"b".to_vec(), b"c".to_vec()]
        );
    }

    #[test]
    fn rtp_reorder_buffer_applies_configured_network_buffer_delay() {
        let mut reorder = RtpReorderBuffer::with_latency(16, Duration::from_millis(10));
        assert!(reorder.push(50, b"a").payloads.is_empty());
        std::thread::sleep(Duration::from_millis(15));
        assert_eq!(reorder.push(51, b"b").payloads, vec![b"a".to_vec()]);
        std::thread::sleep(Duration::from_millis(15));
        assert_eq!(reorder.push(52, b"c").payloads, vec![b"b".to_vec()]);
    }

    #[test]
    fn rtp_reorder_buffer_reports_a_gap_when_window_fills() {
        let mut reorder = RtpReorderBuffer::new(2);
        assert_eq!(reorder.push(100, b"a").payloads, vec![b"a".to_vec()]);
        assert!(reorder.push(102, b"c").payloads.is_empty());
        let result = reorder.push(103, b"d");
        assert!(result.discontinuity);
        assert_eq!(result.payloads, vec![b"c".to_vec(), b"d".to_vec()]);
    }

    #[test]
    fn builds_dvbc_satip_uri() {
        let params = DvbCParams {
            source: 1,
            frequency_mhz: 240,
            symbol_rate: 6900,
            modulation: "256qam".into(),
            pids: "all".into(),
            parameters: Vec::new(),
        };
        let uri = params.satip_uri("192.168.42.1:554".parse().unwrap());
        assert_eq!(
            uri.query_pairs().find(|(k, _)| k == "msys").unwrap().1,
            "dvbc"
        );
        assert_eq!(
            uri.query_pairs().find(|(k, _)| k == "freq").unwrap().1,
            "240"
        );
    }

    #[test]
    fn reads_dvbc_tuning_from_generic_m3u_url() {
        let url = Url::parse(
            "rtsp://192.168.42.1:554/?src=1&freq=240&msys=dvbc&sr=6900&mtype=256qam&pids=all",
        )
        .unwrap();
        let params = DvbCParams::from_satip_url(&url).unwrap().unwrap();
        assert_eq!(params.frequency_mhz, 240);
        assert_eq!(params.symbol_rate, 6900);
        assert_eq!(params.modulation, "256qam");
    }

    #[test]
    fn preserves_fritzbox_vendor_tuning_parameters() {
        let url = Url::parse("rtsp://192.168.42.1:554/?avm=1&freq=386&bw=8&msys=dvbc&mtype=256qam&sr=6900&specinv=0&pids=0,16,17,18,20,5100").unwrap();
        let params = DvbCParams::from_satip_url(&url).unwrap().unwrap();
        let setup_uri = params.satip_uri("192.168.42.1:554".parse().unwrap());
        let pairs: std::collections::HashMap<_, _> = setup_uri.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("avm").map(String::as_str), Some("1"));
        assert_eq!(pairs.get("bw").map(String::as_str), Some("8"));
        assert_eq!(pairs.get("specinv").map(String::as_str), Some("0"));
        assert_eq!(
            pairs.get("pids").map(String::as_str),
            Some("0,16,17,18,20,5100")
        );
        assert!(setup_uri.as_str().contains("pids=0,16,17,18,20,5100"));
        assert!(!setup_uri.as_str().contains("%2C"));
    }

    #[test]
    fn ignores_non_satip_urls() {
        let url = Url::parse("https://example.com/live.ts").unwrap();
        assert!(DvbCParams::from_satip_url(&url).unwrap().is_none());
    }

    #[test]
    fn parses_satip_dvbc_rtcp_app_announcement() {
        let payload = b"ver=1.2;tuner=1,240,1,7,444.00,8,dvbc,256qam,6900,,,,0;pids=0,16";
        let padded = (payload.len() + 3) & !3;
        let packet_len = 16 + padded;
        let mut packet = vec![0u8; packet_len];
        packet[0] = 0x80;
        packet[1] = 204;
        packet[2..4].copy_from_slice(&((packet_len / 4 - 1) as u16).to_be_bytes());
        packet[8..12].copy_from_slice(b"SES1");
        packet[14..16].copy_from_slice(&(payload.len() as u16).to_be_bytes());
        packet[16..16 + payload.len()].copy_from_slice(payload);
        let parsed = SatIpRtcpStatus::parse_compound(&packet).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].tuner_id, 1);
        assert_eq!(parsed[0].level, 240);
        assert!(parsed[0].locked);
        assert_eq!(parsed[0].quality, 7);
        assert_eq!(parsed[0].frequency, "444.00");
        assert_eq!(parsed[0].symbol_rate, "6900");
    }

    #[test]
    fn parses_mpeg_ts_rtp_packet() {
        let mut packet = vec![0u8; 12 + 188];
        packet[0] = 0x80;
        packet[1] = 33;
        packet[2..4].copy_from_slice(&7u16.to_be_bytes());
        packet[4..8].copy_from_slice(&9000u32.to_be_bytes());
        packet[8..12].copy_from_slice(&42u32.to_be_bytes());
        packet[12] = 0x47;
        let parsed = RtpPacket::parse(&packet).unwrap();
        assert_eq!(parsed.sequence_number, 7);
        assert_eq!(parsed.timestamp, 9000);
        assert_eq!(parsed.mpeg_ts().unwrap().len(), 188);
    }

    #[test]
    fn rejects_invalid_ts_sync_byte() {
        let mut packet = vec![0u8; 12 + 188];
        packet[0] = 0x80;
        packet[1] = 33;
        let parsed = RtpPacket::parse(&packet).unwrap();
        assert!(parsed.mpeg_ts().is_err());
    }

    #[test]
    fn allocates_distinct_rtp_pairs_for_four_tuners() {
        let pool = TunerPool::new("192.168.42.1:554".parse().unwrap(), 4, 15000).unwrap();
        assert_eq!(pool.capacity(), 4);
        let ports = pool.available_ports.lock().unwrap();
        assert_eq!(*ports, vec![15000, 15002, 15004, 15006]);
    }

    #[tokio::test]
    async fn secondary_tune_preserves_one_tuner_for_primary_playback() {
        let pool = TunerPool::new("192.168.42.1:554".parse().unwrap(), 2, 15000).unwrap();
        let occupied = pool.permits.clone().acquire_owned().await.unwrap();
        let params = DvbCParams {
            source: 1,
            frequency_mhz: 240,
            symbol_rate: 6900,
            modulation: "256qam".into(),
            pids: "0,18".into(),
            parameters: Vec::new(),
        };
        // One occupied frontend plus one free frontend still means no
        // secondary lease: the free frontend is reserved for primary playback.
        assert!(pool.try_tune(&params).await.unwrap().is_none());
        drop(occupied);
        assert_eq!(pool.permits.available_permits(), 2);

        let single = TunerPool::new("192.168.42.1:554".parse().unwrap(), 1, 15000).unwrap();
        assert!(single.try_tune(&params).await.unwrap().is_none());
    }
}

#[cfg(test)]
mod receive_buffer_tests {
    use super::{RTP_RECEIVE_BUFFER_BYTES, receive_buffer_shortfall};

    #[test]
    fn a_full_grant_produces_no_warning() {
        assert_eq!(
            receive_buffer_shortfall(RTP_RECEIVE_BUFFER_BYTES, RTP_RECEIVE_BUFFER_BYTES),
            None
        );
        assert_eq!(
            receive_buffer_shortfall(RTP_RECEIVE_BUFFER_BYTES * 2, RTP_RECEIVE_BUFFER_BYTES),
            None
        );
    }

    #[test]
    fn a_capped_grant_names_the_sizes_and_the_sysctl() {
        let warning = receive_buffer_shortfall(8 * 1024 * 1024, RTP_RECEIVE_BUFFER_BYTES)
            .expect("a capped grant must warn");
        assert!(warning.contains("8192 KiB"));
        assert!(warning.contains("32 MiB requested"));
        assert!(warning.contains("net.core.rmem_max"));
    }
}
