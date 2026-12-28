use std::{collections::BTreeMap, net::IpAddr, sync::{Arc, Mutex}, time::Duration};
use tokio::{net::{lookup_host, UdpSocket}, time::timeout};
use url::Url;

const SSDP_ADDR: &str = "239.255.255.250:1900";

/// Validate a manually entered FRITZ!Box LAN address.
pub fn validate_manual_address(value: &str) -> Result<String, String> {
    let value = value.trim();
    let address = value.parse::<std::net::Ipv4Addr>()
        .map_err(|_| "Enter a valid FRITZ!Box IPv4 address, for example 192.168.178.1.".to_owned())?;
    if !address.is_private() {
        return Err("The FRITZ!Box address must be a private LAN IPv4 address.".into());
    }
    Ok(address.to_string())
}

/// Discover the FRITZ!Box SAT>IP endpoint without guessing private HTTP
/// playlist URLs. AVM documents downloading tv.m3u from the web interface;
/// that file is then imported through the regular M3U importer.
pub async fn discover_server_with_progress(progress: Arc<Mutex<Option<String>>>) -> Result<String, String> {
    set_progress(&progress, "Opening a UDP socket for SSDP discovery…");
    let locations = discover_satip_locations(progress.clone()).await?;
    let (base, server_name) = locations.into_iter().next()
        .ok_or_else(|| "No FRITZ!Box SAT>IP server was discovered.".to_owned())?;
    let host = base.host_str().unwrap_or("unknown").to_owned();
    Ok(server_name.map(|name| format!("{name} ({host})")).unwrap_or(host))
}

async fn discover_satip_locations(progress: Arc<Mutex<Option<String>>>) -> Result<Vec<(Url, Option<String>)>, String> {
    let socket = UdpSocket::bind("0.0.0.0:0").await.map_err(|error| error.to_string())?;
    socket.set_broadcast(true).map_err(|error| error.to_string())?;
    let targets = [
        "urn:ses-com:device:SatIPServer:1",
        "upnp:rootdevice",
        "ssdp:all",
    ];
    for target in targets {
        set_progress(&progress, &format!("Sending SSDP M-SEARCH for {target}…"));
        let request = format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: {SSDP_ADDR}\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {target}\r\n\r\n"
        );
        let _ = socket.send_to(request.as_bytes(), SSDP_ADDR).await;
    }

    set_progress(&progress, "SSDP queries sent · listening for SAT>IP and FRITZ!Box replies (up to 3 seconds)…");
    let mut found = BTreeMap::<String, Option<String>>::new();
    let mut replies = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut buffer = [0u8; 8192];
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() { break; }
        match timeout(remaining, socket.recv_from(&mut buffer)).await {
            Ok(Ok((length, peer))) => {
                replies += 1;
                set_progress(&progress, &format!("SSDP listening · {replies} response(s) received · checking for a private-LAN SAT>IP server…"));
                let response = String::from_utf8_lossy(&buffer[..length]);
                let location = header(&response, "LOCATION");
                let server = header(&response, "SERVER");
                let st = header(&response, "ST").unwrap_or_default();
                let usn = header(&response, "USN").unwrap_or_default();
                let is_satip = response.to_ascii_lowercase().contains("satipserver")
                    || st.to_ascii_lowercase().contains("satipserver")
                    || usn.to_ascii_lowercase().contains("satipserver")
                    || server.as_deref().is_some_and(|value| value.to_ascii_lowercase().contains("fritz"));
                if location.is_some() && is_satip {
                    // LOCATION is untrusted. Only use the private IPv4 address
                    // of the SSDP responder, never a hostname/IP from the header.
                    if let IpAddr::V4(peer_ip) = peer.ip() {
                        if peer_ip.is_private() {
                            let base = Url::parse(&format!("http://{peer_ip}/"))
                                .map_err(|error| error.to_string())?;
                            found.entry(base.to_string()).or_insert(server);
                        }
                    }
                }
            }
            Ok(Err(error)) => return Err(error.to_string()),
            Err(_) => break,
        }
    }

    if found.is_empty() {
        set_progress(&progress, "No SAT>IP SSDP response found · resolving fritz.box as a fallback…");
        if let Ok(addresses) = lookup_host(("fritz.box", 80)).await {
            if let Some(address) = addresses.into_iter().find(|address| {
                address.is_ipv4() && match address.ip() {
                    IpAddr::V4(ip) => ip.is_private(),
                    IpAddr::V6(_) => false,
                }
            }) {
                let base = Url::parse(&format!("http://{}/", address.ip()))
                    .map_err(|error| error.to_string())?;
                found.insert(base.to_string(), Some("FRITZ!Box via fritz.box DNS".into()));
            }
        }
    }

    if found.is_empty() {
        set_progress(&progress, "Discovery finished · no private-LAN FRITZ!Box SAT>IP server found.");
        return Err("No private-LAN FRITZ!Box SAT>IP responder was found through SSDP or fritz.box DNS.".into());
    }
    set_progress(&progress, &format!("Discovery complete · {} candidate server(s) found.", found.len()));
    Ok(found.into_iter().filter_map(|(base, name)| {
        Url::parse(&base).ok().map(|url| (url, name))
    }).collect())
}

fn set_progress(progress: &Arc<Mutex<Option<String>>>, message: &str) {
    if let Ok(mut current) = progress.lock() {
        *current = Some(message.to_owned());
    }
}

fn header<'a>(response: &'a str, name: &str) -> Option<String> {
    response.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_private_manual_addresses() {
        assert_eq!(validate_manual_address("192.168.42.1").unwrap(), "192.168.42.1");
        assert!(validate_manual_address("example.com").is_err());
        assert!(validate_manual_address("8.8.8.8").is_err());
    }

    #[test]
    fn parses_ssdp_headers_case_insensitively() {
        let response = "HTTP/1.1 200 OK\r\nLOCATION: http://192.168.42.1:49000/igddesc.xml\r\nSERVER: FRITZ!Box\r\n\r\n";
        assert_eq!(header(response, "location").as_deref(), Some("http://192.168.42.1:49000/igddesc.xml"));
        assert_eq!(header(response, "server").as_deref(), Some("FRITZ!Box"));
    }
}
