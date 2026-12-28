use std::{net::SocketAddr, time::Duration};
use thiserror::Error;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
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
            timeout: Duration::from_secs(5),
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
}

impl DvbCParams {
    pub fn satip_uri(&self, server: SocketAddr) -> Url {
        let mut url = Url::parse(&format!("rtsp://{server}/")).expect("socket address makes valid URL");
        url.query_pairs_mut()
            .append_pair("src", &self.source.to_string())
            .append_pair("freq", &self.frequency_mhz.to_string())
            .append_pair("msys", "dvbc")
            .append_pair("mtype", &self.modulation)
            .append_pair("sr", &self.symbol_rate.to_string())
            .append_pair("pids", &self.pids);
        url
    }
}

#[derive(Debug, Error)]
pub enum SatIpError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("RTSP response timed out")]
    Timeout,
    #[error("RTSP server returned an invalid response: {0}")]
    Protocol(String),
    #[error("RTSP request failed: {0}")]
    Rejected(String),
}

pub struct RtspSession {
    control: TcpStream,
    target: SatIpTarget,
    cseq: u32,
    session_id: String,
    stream_id: u32,
    pub rtp: UdpSocket,
    pub rtcp: UdpSocket,
}

impl RtspSession {
    pub async fn tune(target: SatIpTarget, params: &DvbCParams) -> Result<Self, SatIpError> {
        let rtp = UdpSocket::bind(("0.0.0.0", target.rtp_port)).await?;
        let rtcp = UdpSocket::bind(("0.0.0.0", target.rtcp_port)).await?;
        let mut control = timeout(target.timeout, TcpStream::connect(target.server))
            .await.map_err(|_| SatIpError::Timeout)??;

        let uri = params.satip_uri(target.server).to_string();
        let setup = format!(
            "SETUP {uri} RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP;unicast;client_port={}-{}\r\n\r\n",
            target.rtp_port, target.rtcp_port
        );
        let response = exchange(&mut control, &setup, target.timeout).await?;
        ensure_ok(&response)?;

        let session_id = header(&response, "Session")
            .ok_or_else(|| SatIpError::Protocol("missing Session header".into()))?
            .split(';').next().unwrap().trim().to_owned();

        let stream_id = header(&response, "com.ses.streamID")
            .ok_or_else(|| SatIpError::Protocol("missing com.ses.streamID header".into()))?
            .parse::<u32>()
            .map_err(|_| SatIpError::Protocol("invalid stream ID".into()))?;

        let mut session = Self {
            control, target, cseq: 1, session_id, stream_id, rtp, rtcp,
        };
        session.play().await?;
        Ok(session)
    }

    pub fn stream_id(&self) -> u32 { self.stream_id }

    pub async fn play(&mut self) -> Result<(), SatIpError> {
        self.cseq += 1;
        let uri = format!("rtsp://{}/stream={}", self.target.server, self.stream_id);
        let req = format!(
            "PLAY {uri} RTSP/1.0\r\nCSeq: {}\r\nSession: {}\r\n\r\n",
            self.cseq, self.session_id
        );
        let response = exchange(&mut self.control, &req, self.target.timeout).await?;
        ensure_ok(&response)
    }

    pub async fn teardown(&mut self) -> Result<(), SatIpError> {
        self.cseq += 1;
        let uri = format!("rtsp://{}/stream={}", self.target.server, self.stream_id);
        let req = format!(
            "TEARDOWN {uri} RTSP/1.0\r\nCSeq: {}\r\nSession: {}\r\n\r\n",
            self.cseq, self.session_id
        );
        let response = exchange(&mut self.control, &req, self.target.timeout).await?;
        ensure_ok(&response)
    }

    pub async fn receive_rtp(&self, buffer: &mut [u8]) -> Result<(usize, SocketAddr), std::io::Error> {
        self.rtp.recv_from(buffer).await
    }
}

async fn exchange(stream: &mut TcpStream, request: &str, wait: Duration) -> Result<String, SatIpError> {
    stream.write_all(request.as_bytes()).await?;
    let mut response = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    loop {
        let count = timeout(wait, stream.read(&mut chunk)).await.map_err(|_| SatIpError::Timeout)??;
        if count == 0 { break; }
        response.extend_from_slice(&chunk[..count]);
        if response.windows(4).any(|w| w == b"\r\n\r\n") {
            let text = String::from_utf8_lossy(&response).into_owned();
            let content_length = header(&text, "Content-Length")
                .and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
            let header_end = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            if response.len() >= header_end + content_length { break; }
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
    if status.contains(" 200 ") { Ok(()) } else { Err(SatIpError::Rejected(status.to_owned())) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_dvbc_satip_uri() {
        let p = DvbCParams {
            source: 1, frequency_mhz: 240, symbol_rate: 6900,
            modulation: "256qam".into(), pids: "all".into(),
        };
        let uri = p.satip_uri("192.168.42.1:554".parse().unwrap());
        assert_eq!(uri.query_pairs().find(|(k, _)| k == "msys").unwrap().1, "dvbc");
        assert_eq!(uri.query_pairs().find(|(k, _)| k == "freq").unwrap().1, "240");
    }
}
