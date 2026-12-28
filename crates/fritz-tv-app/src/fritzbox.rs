use fritz_tv_core::{FritzBoxCatalogue, FritzBoxEndpoints, Playlist};
use std::{collections::BTreeMap, net::IpAddr, time::Duration};
use tokio::{net::{lookup_host, UdpSocket}, time::timeout};
use url::Url;

const SSDP_ADDR: &str = "239.255.255.250:1900";

#[derive(Debug)]
pub struct DiscoveryResult {
    pub catalogue: FritzBoxCatalogue,
    pub playlist: Playlist,
}

pub async fn discover_and_fetch() -> Result<DiscoveryResult, String> {
    let locations = discover_satip_locations().await?;
    if locations.is_empty() {
        return Err("No SAT>IP server was discovered on the local network.".into());
    }

    let mut last_error = "The discovered FRITZ!Box did not expose a readable DVB-C channel list.".to_owned();
    let mut all_diagnostics = Vec::new();
    for (base, server_name) in locations {
        let endpoints = FritzBoxEndpoints::new(base.clone()).map_err(|error| error.to_string())?;
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|error| error.to_string())?;

        let urls = endpoints.all();
        let responses = futures_fetch(&client, &urls).await;
        let mut channels = Vec::new();
        let mut imported_urls = BTreeMap::new();
        let mut success_count = 0usize;
        let mut diagnostics = Vec::new();

        for (index, response) in responses.into_iter().enumerate() {
            let body = match response {
                Ok(body) => body,
                Err(error) => {
                    diagnostics.push(format!("{}: {}", urls[index], error));
                    continue;
                }
            };
            if body.trim().is_empty() {
                diagnostics.push(format!("{}: empty response", urls[index]));
                continue;
            }
            let playlist_base = urls[index].clone();
            match Playlist::parse_with_base(&body, Some(&playlist_base)) {
                Ok(playlist) => {
                    success_count += 1;
                    for mut channel in playlist.channels {
                        channel.kind = if index == 2 { fritz_tv_core::ChannelKind::Radio } else { fritz_tv_core::ChannelKind::Tv };
                        if imported_urls.insert(channel.url.to_string(), ()).is_none() {
                            channels.push(channel);
                        }
                    }
                }
                Err(error) => {
                    last_error = error.to_string();
                    diagnostics.push(format!("{}: invalid playlist: {}", urls[index], error));
                },
            }
        }

        all_diagnostics.extend(diagnostics);
        if success_count > 0 && !channels.is_empty() {
            let mut catalogue = FritzBoxCatalogue {
                device_name: server_name,
                model: None,
                base_url: Some(base.clone()),
                tv_hd_url: Some(endpoints.tv_hd()),
                tv_sd_url: Some(endpoints.tv_sd()),
                radio_url: Some(endpoints.radio()),
                channels_imported: channels.len(),
            };
            // Keep the catalogue host URL, not an arbitrary SSDP description URL.
            catalogue.base_url = Some(base);
            return Ok(DiscoveryResult { catalogue, playlist: Playlist { channels } });
        }
    }

    if all_diagnostics.is_empty() {
        Err(format!("{} The discovered FRITZ!Box returned no channels from its DVB-C playlist endpoints.", last_error))
    } else {
        Err(format!("Could not import FRITZ!Box channel lists:\n{}", all_diagnostics.join("\n")))
    }
}

async fn futures_fetch(client: &reqwest::Client, urls: &[Url; 3]) -> Vec<Result<String, String>> {
    let tasks = urls.iter().map(|url| async move {
        let response = client.get(url.clone()).send().await
            .map_err(|error| format!("request failed: {error}"))?;
        let status = response.status();
        let final_url = response.url().clone();
        let content_type = response.headers().get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()).unwrap_or("unknown").to_owned();
        if !status.is_success() {
            return Err(format!("HTTP {status} (final URL: {final_url}, content-type: {content_type})"));
        }
        let body = response.text().await
            .map_err(|error| format!("could not read response body: {error}"))?;
        let _ = (final_url, content_type);
        Ok(body)
    });
    futures_util::future::join_all(tasks).await
}

async fn discover_satip_locations() -> Result<Vec<(Url, Option<String>)>, String> {
    let socket = UdpSocket::bind("0.0.0.0:0").await.map_err(|error| error.to_string())?;
    socket.set_broadcast(true).map_err(|error| error.to_string())?;
    let targets = [
        "urn:ses-com:device:SatIPServer:1",
        "upnp:rootdevice",
        "ssdp:all",
    ];
    for target in targets {
        let request = format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: {SSDP_ADDR}\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {target}\r\n\r\n"
        );
        let _ = socket.send_to(request.as_bytes(), SSDP_ADDR).await;
    }

    let mut found = BTreeMap::<String, Option<String>>::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut buffer = [0u8; 8192];
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() { break; }
        match timeout(remaining, socket.recv_from(&mut buffer)).await {
            Ok(Ok((length, peer))) => {
                let response = String::from_utf8_lossy(&buffer[..length]);
                let location = header(&response, "LOCATION");
                let server = header(&response, "SERVER");
                if let Some(location) = location {
                    if let Ok(url) = Url::parse(&location) {
                        let is_satip = response.to_ascii_lowercase().contains("satipserver")
                            || server.as_deref().is_some_and(|value| value.to_ascii_lowercase().contains("fritz"));
                        // SSDP LOCATION is untrusted input. Some devices or
                        // network components advertise a public/WAN address here.
                        // Only accept private IPv4 LAN responders and contact the
                        // responding peer, never the host advertised in LOCATION.
                        if is_satip {
                            if let IpAddr::V4(peer_ip) = peer.ip() {
                                if peer_ip.is_private() {
                                    let base = Url::parse(&format!("http://{peer_ip}/"))
                                        .map_err(|error| error.to_string())?;
                                    found.entry(base.to_string()).or_insert(server);
                                }
                            }
                        }
                    }
                }
            }
            Ok(Err(error)) => return Err(error.to_string()),
            Err(_) => break,
        }
    }

    // Some FRITZ!OS versions identify themselves through the UPnP root device
    // while the SAT>IP search response is filtered by intermediate Wi-Fi gear.
    // Accept a FRITZ!Box root-device response, but never arbitrary DLNA devices.
    if found.is_empty() {
        if let Ok(addresses) = lookup_host(("fritz.box", 80)).await {
            if let Some(address) = addresses.into_iter().find(|address| address.is_ipv4()) {
                let base = Url::parse(&format!("http://{}/", address.ip())).map_err(|error| error.to_string())?;
                found.insert(base.to_string(), Some("FRITZ!Box via fritz.box DNS".into()));
            }
        }
    }
    if found.is_empty() {
        return Err("No FRITZ!Box SAT>IP server was found through SSDP or fritz.box DNS.".into());
    }
    Ok(found.into_iter().filter_map(|(base, name)| Url::parse(&base).ok().map(|url| (url, name))).collect())
}

fn header<'a>(response: &'a str, name: &str) -> Option<String> {
    response.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_owned())
    })
}
