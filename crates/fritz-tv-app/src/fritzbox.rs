use fritz_tv_core::Playlist;
use md5::{Digest, Md5};
use pbkdf2::pbkdf2_hmac;
use sha2::Sha256;
use std::{
    collections::BTreeMap,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::{UdpSocket, lookup_host},
    time::{sleep, timeout},
};
use url::Url;

const SSDP_ADDR: &str = "239.255.255.250:1900";

/// Validate a manually entered FRITZ!Box LAN address.
pub fn validate_manual_address(value: &str) -> Result<String, String> {
    let value = value.trim();
    let address = value.parse::<std::net::Ipv4Addr>().map_err(|_| {
        "Enter a valid FRITZ!Box IPv4 address, for example 192.168.178.1.".to_owned()
    })?;
    if !address.is_private() {
        return Err("The FRITZ!Box address must be a private LAN IPv4 address.".into());
    }
    Ok(address.to_string())
}

/// Discover the FRITZ!Box SAT>IP endpoint using SSDP and the fritz.box DNS fallback.
pub async fn discover_server_with_progress(
    progress: Arc<Mutex<Option<String>>>,
) -> Result<String, String> {
    set_progress(&progress, "Opening a UDP socket for SSDP discovery…");
    let locations = discover_satip_locations(progress.clone()).await?;
    let (base, server_name) = locations
        .into_iter()
        .next()
        .ok_or_else(|| "No FRITZ!Box SAT>IP server was discovered.".to_owned())?;
    let host = base.host_str().unwrap_or("unknown").to_owned();
    // Return the actual IPv4 address, not a display string. Settings can use it directly.
    let _ = server_name;
    Ok(host)
}

async fn discover_satip_locations(
    progress: Arc<Mutex<Option<String>>>,
) -> Result<Vec<(Url, Option<String>)>, String> {
    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|error| error.to_string())?;
    socket
        .set_broadcast(true)
        .map_err(|error| error.to_string())?;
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

    set_progress(
        &progress,
        "SSDP queries sent · listening for SAT>IP and FRITZ!Box replies (up to 3 seconds)…",
    );
    let mut found = BTreeMap::<String, Option<String>>::new();
    let mut replies = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut buffer = [0u8; 8192];
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match timeout(remaining, socket.recv_from(&mut buffer)).await {
            Ok(Ok((length, peer))) => {
                replies += 1;
                set_progress(
                    &progress,
                    &format!(
                        "SSDP listening · {replies} response(s) received · checking for a private-LAN SAT>IP server…"
                    ),
                );
                let response = String::from_utf8_lossy(&buffer[..length]);
                let location = header(&response, "LOCATION");
                let server = header(&response, "SERVER");
                let st = header(&response, "ST").unwrap_or_default();
                let usn = header(&response, "USN").unwrap_or_default();
                let is_satip = response.to_ascii_lowercase().contains("satipserver")
                    || st.to_ascii_lowercase().contains("satipserver")
                    || usn.to_ascii_lowercase().contains("satipserver")
                    || server
                        .as_deref()
                        .is_some_and(|value| value.to_ascii_lowercase().contains("fritz"));
                if location.is_some() && is_satip {
                    // LOCATION is untrusted. Only use the private IPv4 address
                    // of the SSDP responder, never a hostname/IP from the header.
                    if let IpAddr::V4(peer_ip) = peer.ip()
                        && peer_ip.is_private()
                    {
                        let base = Url::parse(&format!("http://{peer_ip}/"))
                            .map_err(|error| error.to_string())?;
                        found.entry(base.to_string()).or_insert(server);
                    }
                }
            }
            Ok(Err(error)) => return Err(error.to_string()),
            Err(_) => break,
        }
    }

    if found.is_empty() {
        set_progress(
            &progress,
            "No SAT>IP SSDP response found · resolving fritz.box as a fallback…",
        );
        if let Ok(addresses) = lookup_host(("fritz.box", 80)).await
            && let Some(address) = addresses.into_iter().find(|address| {
                address.is_ipv4()
                    && match address.ip() {
                        IpAddr::V4(ip) => ip.is_private(),
                        IpAddr::V6(_) => false,
                    }
            })
        {
            let base = Url::parse(&format!("http://{}/", address.ip()))
                .map_err(|error| error.to_string())?;
            found.insert(base.to_string(), Some("FRITZ!Box via fritz.box DNS".into()));
        }
    }

    if found.is_empty() {
        set_progress(
            &progress,
            "Discovery finished · no private-LAN FRITZ!Box SAT>IP server found.",
        );
        return Err(
            "No private-LAN FRITZ!Box SAT>IP responder was found through SSDP or fritz.box DNS."
                .into(),
        );
    }
    set_progress(
        &progress,
        &format!(
            "Discovery complete · {} candidate server(s) found.",
            found.len()
        ),
    );
    Ok(found
        .into_iter()
        .filter_map(|(base, name)| Url::parse(&base).ok().map(|url| (url, name)))
        .collect())
}

/// Fetch FRITZ!Box DVB-C playlists. These endpoints are commonly exposed
/// by FRITZ!OS but are not part of AVM's documented public API.
pub async fn fetch_channel_playlist(
    address: &str,
    username: &str,
    password: &str,
) -> Result<Playlist, String> {
    let address = validate_manual_address(address)?;
    let base = format!("http://{address}");
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(12))
        .tcp_keepalive(Duration::from_secs(20))
        .pool_idle_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())?;
    let sid = if !username.trim().is_empty() || !password.is_empty() {
        Some(login(&client, &base, username.trim(), password).await?)
    } else {
        None
    };

    let mut combined = Playlist::default();
    let mut successes = Vec::new();
    let mut failures = Vec::new();
    for name in ["tvhd.m3u", "tvsd.m3u"] {
        let url = format!("{base}/dvb/m3u/{name}");
        let mut request = client.get(&url);
        if let Some(sid) = sid.as_deref() {
            request = request.query(&[("sid", sid)]);
        }
        // Retry only transient transport/server failures. A 4xx response is
        // an endpoint/authentication issue and should not be hidden by retries.
        let mut response_result = None;
        let mut last_error = String::new();
        for attempt in 0..3 {
            match request
                .try_clone()
                .ok_or_else(|| "FRITZ!Box request could not be cloned".to_owned())
            {
                Ok(retry) => match retry.send().await {
                    Ok(response) if response.status().is_server_error() && attempt < 2 => {
                        last_error = format!("HTTP {}", response.status());
                        sleep(Duration::from_millis(250 * (attempt + 1))).await;
                    }
                    Ok(response) => {
                        response_result = Some(Ok(response));
                        break;
                    }
                    Err(error) if attempt < 2 => {
                        last_error = error.to_string();
                        sleep(Duration::from_millis(250 * (attempt + 1))).await;
                    }
                    Err(error) => {
                        response_result = Some(Err(error.to_string()));
                        break;
                    }
                },
                Err(error) => {
                    response_result = Some(Err(error));
                    break;
                }
            }
        }
        let response = match response_result {
            Some(Ok(response)) => response,
            Some(Err(error)) => {
                failures.push(format!("{name}: connection failed after retries: {error}"));
                continue;
            }
            None => {
                failures.push(format!(
                    "{name}: server kept returning errors after retries: {last_error}"
                ));
                continue;
            }
        };
        let status = response.status();
        if !status.is_success() {
            failures.push(format!("{name}: HTTP {status}"));
            continue;
        }
        let body = match response.text().await {
            Ok(body) => body,
            Err(error) => {
                failures.push(format!("{name}: response body read failed: {error}"));
                continue;
            }
        };
        if !body
            .trim_start_matches('\u{feff}')
            .trim_start()
            .starts_with("#EXTM3U")
        {
            failures.push(format!("{name}: response was not an M3U playlist"));
            continue;
        }
        let base_url = Url::parse(&url).map_err(|error| error.to_string())?;
        match Playlist::parse_with_base(&body, Some(&base_url)) {
            Ok(mut playlist) => {
                for channel in &mut playlist.channels {
                    let quality = match name {
                        "tvhd.m3u" => {
                            channel
                                .attributes
                                .insert("cosmic-fritz-tv-quality".into(), "hd".into());
                            "hd"
                        }
                        _ => {
                            channel
                                .attributes
                                .insert("cosmic-fritz-tv-quality".into(), "sd".into());
                            "sd"
                        }
                    };
                    // FRITZ!Box's own DVB-C UI and FRITZ!App TV use AVM-hosted
                    // station artwork. The playlist endpoints omit tvg-logo,
                    // so construct AVM's conventional logo path from the
                    // station name unless an explicit logo was supplied.
                    if channel.logo.is_none()
                        && let Some(filename) = avm_logo_filename(&channel.name)
                    {
                        let path = if quality == "hd" {
                            format!("hd/{filename}")
                        } else {
                            filename
                        };
                        if let Ok(logo) =
                            Url::parse(&format!("https://download.avm.de/tv/logos/{path}"))
                        {
                            channel.logo = Some(logo);
                        }
                    }
                }
                successes.push(format!("{name} ({} channels)", playlist.channels.len()));
                combined.channels.append(&mut playlist.channels);
            }
            Err(error) => failures.push(format!("{name}: {error}")),
        }
    }
    if combined.channels.is_empty() {
        if sid.is_none()
            && failures.iter().any(|failure| {
                failure.contains("401") || failure.contains("403") || failure.contains("not an M3U")
            })
        {
            return Err("No channel list was readable without login. Enter an optional FRITZ!Box username and password, then try again. Details: ".to_owned() + &failures.join("; "));
        }
        return Err(format!(
            "No channel lists could be imported. {}",
            failures.join("; ")
        ));
    }
    Ok(combined)
}

/// Build the conventional AVM DVB-C logo filename from a station name.
/// Examples from AVM logo collections use names such as das_erste_hd.png
/// and wdr_koeln_hd.png.
/// Resolve a FRITZ!Box channel label to AVM's known logo filename convention.
pub(crate) fn avm_logo_url(name: &str, quality: &str) -> Option<Url> {
    let lower = name.to_ascii_lowercase();
    // Strip a quality suffix only when it is a separate trailing token.
    // Removing "uhd" from a compact name like "kabeleinsdokuhd" would
    // accidentally consume the final "u" in "doku" as part of the suffix.
    let suffix = lower.split_whitespace().last().unwrap_or_default();
    let is_hd = quality == "hd" || matches!(suffix, "hd" | "uhd" | "fhd" | "1080p" | "720p");
    let base_name = if matches!(suffix, "uhd" | "fhd" | "1080p" | "720p" | "hd" | "sd") {
        let suffix_start = lower.rfind(suffix).unwrap_or(lower.len());
        &lower[..suffix_start]
    } else {
        lower.as_str()
    };
    let compact: String = base_name
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect();
    if compact.is_empty() {
        return None;
    }

    // AVM's archive is a curated catalogue, not a mechanical transliteration
    // of DVB service labels. These aliases cover its published names.
    let aliases = [
        ("one", "ard_one"),
        ("ardone", "ard_one"),
        ("123tv", "einszweidrei_tv"),
        ("123tvhd", "einszweidrei_tv"),
        ("bbcworldnews", "bbc_world"),
        ("bbcworld", "bbc_world"),
        ("aljazeeraenglish", "aljazeera"),
        ("aljazeera", "aljazeera"),
        ("deutschewelle", "deutsche_welle"),
        ("dw", "deutsche_welle"),
        ("tv5monde", "tv5_monde"),
        ("euronews", "euronews"),
        ("qvcbeautyandstyle", "qvc"),
        ("qvcbeautystyle", "qvc"),
        ("qvc", "qvc"),
        ("qvcplus", "qvc_plus"),
        ("hse24extra", "hse24_extra"),
        ("hse24", "hse24"),
        ("channel21", "channel21"),
        ("juwelo", "juwelo"),
        ("sonnenklar", "sonnenklar"),
        ("sonnenklartv", "sonnenklar"),
        ("welt", "n24"),
        ("n24doku", "n24"),
        ("rtl", "rtl"),
        ("sat1", "sat1"),
        ("kabel1", "kabel1"),
        ("kabel1doku", "kabel1_doku"),
        ("kabeleinsdoku", "kabel1_doku"),
        ("ntv", "ntv"),
        ("cnn", "cnn"),
        ("bloomberg", "bloomberg"),
        ("ardalpha", "ard_alpha"),
        ("zdfneo", "zdf_neo"),
        ("zdfinfo", "zdf_info"),
        // These names are used by FRITZ!Box's legacy compact logo endpoint;
        // the public archive does not currently list corresponding flat assets.
        ("df1", "df1"),
        ("kbsworld", "kbsworld"),
        ("shoplc", "shoplc"),
        ("tunisia1", "tunisia1"),
        ("dokusat", "dokusat"),
        ("france2", "france2"),
        ("france3", "france3"),
        ("france5", "france5"),
        ("11international", "11international"),
        ("tvr", "tvr"),
        ("deluxemusic", "deluxemusic"),
        ("schlagerdeluxe", "schlagerdeluxe"),
        ("spirittv", "spirittv"),
        ("ewtntv", "ewtn"),
    ];
    // The archive distinguishes the SD and HD ONE assets: its SD file is
    // one_tv.png, while the HD file is ard_one_hd.png. A single alias for
    // both qualities produces a valid-looking URL that returns 404 for SD.
    let canonical = if compact == "one" {
        Some(if is_hd { "ard_one" } else { "one_tv" })
    } else {
        aliases
            .iter()
            .find(|(alias, _)| compact == *alias)
            .map(|(_, filename)| *filename)
    }
        .or_else(|| {
            ["wdr", "ndr", "swr", "mdr", "rbb", "hr", "br", "sr"]
                .into_iter()
                .find(|brand| compact.starts_with(brand))
        })
        .map(str::to_owned)
        .unwrap_or_else(|| {
            // Keep the original label's words separated for AVM's public archive.
            let mut value = String::new();
            let mut previous_separator = false;
            for ch in lower.chars() {
                if ch.is_ascii_alphanumeric() {
                    value.push(ch);
                    previous_separator = false;
                } else if !previous_separator && !value.is_empty() {
                    value.push('_');
                    previous_separator = true;
                }
            }
            value.trim_matches('_').to_owned()
        });
    if canonical.is_empty() {
        return None;
    }
    let filename = if is_hd {
        format!("{canonical}_hd.png")
    } else {
        format!("{canonical}.png")
    };
    let path = if is_hd {
        format!("hd/{filename}")
    } else {
        filename
    };
    Url::parse(&format!("https://download.avm.de/tv/logos/{path}")).ok()
}

/// Build the same legacy logo URL used by the FRITZ!Box DVB-C web UI.
/// AVM's DVB-C UI uses compact service-name filenames on tv.avm.de rather
/// than the curated, underscored public download archive.
pub(crate) fn fritzbox_logo_url(name: &str, quality: &str) -> Option<Url> {
    let lower = name.to_ascii_lowercase();
    let mut filename = String::new();
    let chars = lower.chars().peekable();
    for ch in chars {
        if ch == '&' {
            filename.push_str("and");
        } else if ch.is_ascii_alphanumeric() {
            filename.push(ch);
        }
        // AVM's legacy naming omits spaces, punctuation and non-ASCII
        // characters rather than transliterating them.
    }
    if filename.is_empty() {
        return None;
    }
    if quality == "hd"
        && !["hd", "uhd", "fhd"]
            .iter()
            .any(|suffix| filename.ends_with(suffix))
    {
        filename.push_str("hd");
    }
    filename.push_str(".png");
    let path = if quality == "hd" {
        format!("/tvapp/logos/hd/{filename}")
    } else {
        format!("/tvapp/logos/{filename}")
    };
    Url::parse(&format!("http://tv.avm.de{path}")).ok()
}

fn avm_logo_filename(name: &str) -> Option<String> {
    avm_logo_url(
        name,
        if name.to_ascii_lowercase().ends_with(" hd") {
            "hd"
        } else {
            "sd"
        },
    )
    .and_then(|url| url.path_segments()?.next_back().map(str::to_owned))
}

async fn login(
    client: &reqwest::Client,
    base: &str,
    username: &str,
    password: &str,
) -> Result<String, String> {
    if password.is_empty() {
        return Err("Enter a password when supplying a FRITZ!Box username.".into());
    }
    let challenge_url = format!("{base}/login_sid.lua?version=2");
    let challenge_response = client
        .get(&challenge_url)
        .send()
        .await
        .map_err(|error| format!("Could not request FRITZ!Box login challenge: {error}"))?;
    if !challenge_response.status().is_success() {
        return Err(format!(
            "FRITZ!Box login challenge returned HTTP {}.",
            challenge_response.status()
        ));
    }
    let xml = challenge_response
        .text()
        .await
        .map_err(|error| error.to_string())?;
    let challenge =
        xml_tag(&xml, "Challenge").ok_or("FRITZ!Box did not return a login challenge.")?;
    let block_time = xml_tag(&xml, "BlockTime")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    if block_time > 0 {
        sleep(Duration::from_secs(block_time.min(30))).await;
    }
    let response = challenge_response_value(&challenge, password)?;
    let login_response = client
        .post(&challenge_url)
        .form(&[("username", username), ("response", response.as_str())])
        .send()
        .await
        .map_err(|error| format!("FRITZ!Box login request failed: {error}"))?;
    if !login_response.status().is_success() {
        return Err(format!(
            "FRITZ!Box login returned HTTP {}.",
            login_response.status()
        ));
    }
    let xml = login_response
        .text()
        .await
        .map_err(|error| error.to_string())?;
    let sid =
        xml_tag(&xml, "SID").ok_or("FRITZ!Box login response did not contain a session ID.")?;
    if sid == "0000000000000000" {
        return Err("FRITZ!Box rejected the username or password.".into());
    }
    Ok(sid)
}

fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].trim().to_owned())
}

fn challenge_response_value(challenge: &str, password: &str) -> Result<String, String> {
    if let Some(rest) = challenge.strip_prefix("2$") {
        let parts: Vec<_> = rest.split('$').collect();
        if parts.len() != 4 {
            return Err("FRITZ!Box returned an unsupported PBKDF2 challenge.".into());
        }
        let iterations1 = parts[0]
            .parse::<u32>()
            .map_err(|_| "Invalid PBKDF2 iteration count.")?;
        let salt1 = decode_hex(parts[1])?;
        let iterations2 = parts[2]
            .parse::<u32>()
            .map_err(|_| "Invalid PBKDF2 iteration count.")?;
        let salt2 = decode_hex(parts[3])?;
        if iterations1 == 0
            || iterations2 == 0
            || iterations1 > 1_000_000
            || iterations2 > 1_000_000
        {
            return Err("FRITZ!Box PBKDF2 iteration count is outside the supported range.".into());
        }
        let mut first = [0u8; 32];
        pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt1, iterations1, &mut first);
        let mut second = [0u8; 32];
        pbkdf2_hmac::<Sha256>(&first, &salt2, iterations2, &mut second);
        Ok(format!("{}{}{}", parts[3], "$", encode_hex(&second)))
    } else {
        let input = format!("{challenge}-{password}");
        let mut utf16le = Vec::new();
        for ch in input.chars() {
            let compatible = if ch as u32 > 255 { '.' } else { ch };
            let mut units = [0u16; 2];
            for unit in compatible.encode_utf16(&mut units).iter() {
                utf16le.extend_from_slice(&unit.to_le_bytes());
            }
        }
        let digest = Md5::digest(&utf16le);
        Ok(format!("{challenge}-{}", encode_hex(&digest)))
    }
}

fn decode_hex(value: &str) -> Result<Vec<u8>, String> {
    if !value.len().is_multiple_of(2) {
        return Err("Invalid hexadecimal salt in FRITZ!Box challenge.".into());
    }
    (0..value.len())
        .step_by(2)
        .map(|index| {
            u8::from_str_radix(&value[index..index + 2], 16)
                .map_err(|_| "Invalid hexadecimal salt in FRITZ!Box challenge.".to_owned())
        })
        .collect()
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn set_progress(progress: &Arc<Mutex<Option<String>>>, message: &str) {
    if let Ok(mut current) = progress.lock() {
        *current = Some(message.to_owned());
    }
}

fn header(response: &str, name: &str) -> Option<String> {
    response.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_the_same_compact_logo_paths_as_the_fritzbox_tv_ui() {
        assert_eq!(
            fritzbox_logo_url("Kabel Eins Doku HD", "hd")
                .unwrap()
                .as_str(),
            "http://tv.avm.de/tvapp/logos/hd/kabeleinsdokuhd.png"
        );
        assert_eq!(
            fritzbox_logo_url("WDR Köln HD", "hd").unwrap().as_str(),
            "http://tv.avm.de/tvapp/logos/hd/wdrklnhd.png"
        );
        assert_eq!(
            fritzbox_logo_url("QVC Beauty & Style HD", "hd")
                .unwrap()
                .as_str(),
            "http://tv.avm.de/tvapp/logos/hd/qvcbeautyandstylehd.png"
        );
    }

    #[test]
    fn resolves_avm_aliases_for_hd_international_and_shopping_channels() {
        assert_eq!(
            avm_logo_url("ONE", "sd").unwrap().path(),
            "/tv/logos/one_tv.png"
        );
        assert_eq!(
            avm_logo_url("ONE HD", "hd").unwrap().path(),
            "/tv/logos/hd/ard_one_hd.png"
        );
        assert_eq!(
            avm_logo_url("BBC World News HD", "hd").unwrap().path(),
            "/tv/logos/hd/bbc_world_hd.png"
        );
        assert_eq!(
            avm_logo_url("QVC Beauty & Style HD", "hd").unwrap().path(),
            "/tv/logos/hd/qvc_hd.png"
        );
        assert_eq!(
            avm_logo_url("1-2-3.TV HD", "hd").unwrap().path(),
            "/tv/logos/hd/einszweidrei_tv_hd.png"
        );
    }

    #[test]
    fn resolves_additional_german_and_international_channel_aliases() {
        let cases = [
            ("RTL", "/tv/logos/rtl.png"),
            ("SAT.1", "/tv/logos/sat1.png"),
            ("Kabel 1", "/tv/logos/kabel1.png"),
            ("N24 Doku", "/tv/logos/n24.png"),
            ("Kabel 1 Doku", "/tv/logos/kabel1_doku.png"),
            ("Kabel Eins Doku", "/tv/logos/kabel1_doku.png"),
            ("Kabel Eins Doku HD", "/tv/logos/hd/kabel1_doku_hd.png"),
            ("France 2", "/tv/logos/france2.png"),
            ("Tunisia 1", "/tv/logos/tunisia1.png"),
            ("1+1 International", "/tv/logos/11international.png"),
            ("Deluxe Music", "/tv/logos/deluxemusic.png"),
            ("EWTN TV", "/tv/logos/ewtn.png"),
        ];
        for (name, expected) in cases {
            assert_eq!(avm_logo_url(name, "sd").unwrap().path(), expected, "{name}");
        }
    }

    #[test]
    fn validates_private_manual_addresses() {
        assert_eq!(
            validate_manual_address("192.168.42.1").unwrap(),
            "192.168.42.1"
        );
        assert!(validate_manual_address("example.com").is_err());
        assert!(validate_manual_address("8.8.8.8").is_err());
    }

    #[test]
    fn calculates_avm_pbkdf2_challenge_response() {
        let challenge = "2$10000$5A1711$2000$5A1722";
        let response = challenge_response_value(challenge, "1example!").unwrap();
        assert_eq!(
            response,
            "5A1722$1798a1672bca7c6463d6b245f82b53703b0f50813401b03e4045a5861e689adb"
        );
    }

    #[test]
    fn extracts_session_xml_fields() {
        let xml = "<SessionInfo><SID>0123456789abcdef</SID><Challenge>2$1$aa$1$bb</Challenge></SessionInfo>";
        assert_eq!(xml_tag(xml, "SID").as_deref(), Some("0123456789abcdef"));
        assert_eq!(xml_tag(xml, "Challenge").as_deref(), Some("2$1$aa$1$bb"));
    }

    #[test]
    fn parses_ssdp_headers_case_insensitively() {
        let response = "HTTP/1.1 200 OK\r\nLOCATION: http://192.168.42.1:49000/igddesc.xml\r\nSERVER: FRITZ!Box\r\n\r\n";
        assert_eq!(
            header(response, "location").as_deref(),
            Some("http://192.168.42.1:49000/igddesc.xml")
        );
        assert_eq!(header(response, "server").as_deref(), Some("FRITZ!Box"));
    }
}
