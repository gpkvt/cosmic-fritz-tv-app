use fritz_tv_core::{DvbCParams, RtpPacket, TunerPool};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{io::AsyncWriteExt, sync::oneshot};

pub fn rename_recording(filename: &str, requested_title: &str) -> Result<String, String> {
    let source_name = completed_recording_name(filename)?;
    let title = safe_name(requested_title.trim());
    if requested_title.trim().is_empty() {
        return Err("Recording title cannot be empty".into());
    }
    let directory = recordings_dir()?;
    let source = directory.join(source_name);
    if !source.is_file() {
        return Err("Recording file no longer exists".into());
    }
    let requested_destination = directory.join(format!("{title}.ts"));
    if requested_destination == source {
        return Ok(source_name.to_owned());
    }
    let destination = if requested_destination.exists() {
        unique_path(&directory, &title, "ts")
    } else {
        requested_destination
    };
    let destination_name = destination
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or("Could not construct recording filename")?
        .to_owned();
    std::fs::rename(&source, &destination)
        .map_err(|error| format!("Could not rename recording: {error}"))?;
    Ok(destination_name)
}

pub fn recording_path(filename: &str) -> Result<PathBuf, String> {
    let source_name = Path::new(filename)
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or("Invalid recording filename")?;
    if source_name != filename
        || !(source_name.ends_with(".ts")
            || source_name.ends_with(".partial.ts")
            || source_name.ends_with(".part"))
        || source_name.is_empty()
    {
        return Err("Invalid recording filename".into());
    }
    let path = recordings_dir()?.join(source_name);
    let metadata = std::fs::symlink_metadata(&path)
        .map_err(|error| format!("Could not access recording: {error}"))?;
    if !metadata.file_type().is_file() {
        return Err("Recording path is not a regular file".into());
    }
    Ok(path)
}

pub fn delete_recording(filename: &str) -> Result<(), String> {
    let path = recording_path(filename)?;
    std::fs::remove_file(&path).map_err(|error| format!("Could not delete recording: {error}"))
}

pub fn list_recordings() -> Vec<(String, u64)> {
    let Ok(directory) = recordings_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut files = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            if !(name.ends_with(".ts") || name.ends_with(".part")) {
                return None;
            }
            let metadata = entry.metadata().ok()?;
            if !metadata.is_file() {
                return None;
            }
            Some((
                path.file_name()?.to_string_lossy().into_owned(),
                metadata.len(),
                metadata.modified().ok(),
            ))
        })
        .collect::<Vec<_>>();
    files.sort_by_key(|(_, _, modified)| *modified);
    files
        .into_iter()
        .rev()
        .map(|(name, size, _)| (name, size))
        .collect()
}

fn completed_recording_name(filename: &str) -> Result<&str, &'static str> {
    let source_name = Path::new(filename)
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or("Invalid recording filename")?;
    if source_name != filename
        || !source_name.ends_with(".ts")
        || source_name.ends_with(".partial.ts")
    {
        return Err("Only completed recording files can be renamed");
    }
    Ok(source_name)
}

fn safe_name(value: &str) -> String {
    let mut name = String::new();
    let mut previous_space = false;
    for ch in value.chars() {
        let allowed = ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.' | ' ');
        let normalized = if allowed { ch } else { '_' };
        if normalized.is_whitespace() {
            if !previous_space {
                name.push(' ');
            }
            previous_space = true;
        } else {
            name.push(normalized);
            previous_space = false;
        }
    }
    let name = name.trim_matches(|ch| matches!(ch, '.' | '_' | '-' | ' '));
    if name.is_empty() {
        "Recording".into()
    } else {
        name.chars().take(100).collect()
    }
}

fn recordings_dir() -> Result<PathBuf, String> {
    let base = std::env::var_os("XDG_VIDEOS_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Videos")))
        .ok_or("Neither XDG_VIDEOS_DIR nor HOME is set")?;
    Ok(base.join("COSMIC FRITZ TV"))
}

fn negotiated_rtp_port(transport: &str) -> Option<u16> {
    let value = transport
        .split(';')
        .find_map(|part| part.trim().strip_prefix("server_port="))?;
    value.split('-').next()?.parse().ok()
}

pub async fn record(
    raw_url: String,
    title: String,
    pools: Arc<Mutex<std::collections::HashMap<SocketAddr, TunerPool>>>,
    mut stop: oneshot::Receiver<()>,
    status: Arc<Mutex<String>>,
    current_path: Arc<Mutex<Option<PathBuf>>>,
    growing: Arc<std::sync::atomic::AtomicBool>,
) -> Result<PathBuf, String> {
    let url = url::Url::parse(&raw_url).map_err(|error| error.to_string())?;
    let mut params = DvbCParams::from_satip_url(&url)
        .map_err(|error| error.to_string())?
        .ok_or("Direct recording currently requires a SAT>IP DVB-C channel")?;
    // Request every PID on the tuned multiplex so the recording retains
    // Teletext (including page 888) and DVB subtitle streams, even when the
    // imported channel URL only listed video/audio and EPG PIDs.
    params.pids = "all".into();
    let host = url
        .host_str()
        .ok_or("SAT>IP URL has no server host")?
        .to_owned();
    let port = url.port().unwrap_or(554);
    let mut addresses = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|error| format!("Could not resolve SAT>IP server: {error}"))?;
    let server = addresses
        .find(SocketAddr::is_ipv4)
        .ok_or("SAT>IP server has no IPv4 address")?;
    let pool = crate::app::shared_tuner_pool(&pools, server).await?;
    // Live viewing holds its own lease in this same pool. try_tune only
    // succeeds when another frontend is free; it never queues behind playback
    // and can therefore never take over the viewer's tuner.
    let lease = tokio::select! {
        result = pool.try_tune(&params) => result
            .map_err(|error| format!("Could not acquire recording tuner: {error}"))?
            .ok_or("No spare FRITZ!Box tuner is available; recording was not started so live viewing can continue")?,
        _ = &mut stop => return Err("Recording cancelled before tuner allocation".into()),
    };
    let transport = lease
        .session()
        .negotiated_transport
        .as_deref()
        .unwrap_or("");
    let Some(server_rtp_port) = negotiated_rtp_port(transport) else {
        let error = format!("SAT>IP did not negotiate a server RTP port: {transport}");
        let _ = lease.teardown().await;
        return Err(error);
    };
    let expected_rtp = SocketAddr::new(server.ip(), server_rtp_port);
    let directory = match recordings_dir() {
        Ok(directory) => directory,
        Err(error) => {
            let _ = lease.teardown().await;
            return Err(error);
        }
    };
    if let Err(error) = std::fs::create_dir_all(&directory) {
        let _ = lease.teardown().await;
        return Err(format!(
            "Cannot create recording directory {}: {error}",
            directory.display()
        ));
    }
    let timestamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let stem = format!("{}-{timestamp}", safe_name(&title));
    let temporary = unique_path(&directory, &stem, "part");
    let final_path = temporary.with_extension("ts");
    let mut file = match tokio::fs::File::create(&temporary).await {
        Ok(file) => file,
        Err(error) => {
            let _ = lease.teardown().await;
            return Err(format!("Cannot create {}: {error}", temporary.display()));
        }
    };
    if let Ok(mut path) = current_path.lock() {
        *path = Some(temporary.clone());
    }
    growing.store(true, std::sync::atomic::Ordering::Release);
    if let Ok(mut value) = status.lock() {
        *value = format!("Recording {} · acquiring transport", title);
    }

    let mut buffer = vec![0u8; 65536];
    let mut rtcp_buffer = vec![0u8; 8192];
    let mut keepalive = tokio::time::interval(Duration::from_secs(25));
    keepalive.tick().await;
    let mut last_status = Instant::now();
    let mut last_packet = Instant::now();
    let mut watchdog = tokio::time::interval(Duration::from_secs(5));
    watchdog.tick().await;
    let mut bytes_written = 0u64;
    let mut failure = None;
    loop {
        tokio::select! {
            _ = &mut stop => break,
            _ = keepalive.tick() => {
                if let Err(error) = lease.session().keep_alive().await {
                    failure = Some(format!("SAT>IP recording keepalive failed: {error}"));
                    break;
                }
            }
            _ = watchdog.tick() => {
                if last_packet.elapsed() >= Duration::from_secs(15) {
                    failure = Some("SAT>IP recording stopped receiving valid MPEG-TS packets for 15 seconds".into());
                    break;
                }
            }
            result = lease.session().receive_rtcp(&mut rtcp_buffer) => {
                if let Err(error) = result {
                    failure = Some(format!("SAT>IP RTCP receive failed: {error}"));
                    break;
                }
            }
            result = lease.session().receive_rtp(&mut buffer) => {
                match result {
                    Ok((length, source)) if source == expected_rtp => {
                        let packet = match RtpPacket::parse(&buffer[..length]) {
                            Ok(packet) => packet,
                            Err(_) => continue,
                        };
                        let transport_stream = match packet.mpeg_ts() {
                            Ok(data) => data,
                            Err(_) => continue,
                        };
                        if let Err(error) = file.write_all(transport_stream).await {
                            failure = Some(format!("Writing recording failed: {error}"));
                            break;
                        }
                        last_packet = Instant::now();
                        bytes_written = bytes_written.saturating_add(transport_stream.len() as u64);
                        if last_status.elapsed() >= Duration::from_secs(2) {
                            if let Ok(mut value) = status.lock() {
                                *value = format!("Recording {} · {:.2} GB · {}",
                                    title, bytes_written as f64 / 1_000_000_000.0, temporary.display());
                            }
                            last_status = Instant::now();
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        failure = Some(format!("SAT>IP recording receive failed: {error}"));
                        break;
                    }
                }
            }
        }
    }

    file.flush()
        .await
        .map_err(|error| format!("Could not flush recording: {error}"))?;
    file.sync_all()
        .await
        .map_err(|error| format!("Could not sync recording: {error}"))?;
    drop(file);
    let _ = lease.teardown().await;
    if bytes_written == 0 {
        let _ = tokio::fs::remove_file(&temporary).await;
        growing.store(false, std::sync::atomic::Ordering::Release);
        if let Ok(mut path) = current_path.lock() {
            *path = None;
        }
        return Err(failure.unwrap_or_else(|| {
            "No valid MPEG-TS data was received; empty recording discarded".into()
        }));
    }
    if let Some(error) = failure {
        let partial = temporary.with_extension("partial.ts");
        tokio::fs::rename(&temporary, &partial)
            .await
            .map_err(|rename| format!("{error}; could not preserve partial file: {rename}"))?;
        growing.store(false, std::sync::atomic::Ordering::Release);
        if let Ok(mut path) = current_path.lock() {
            *path = Some(partial.clone());
        }
        return Err(format!(
            "{error}; partial recording saved to {}",
            partial.display()
        ));
    }
    tokio::fs::rename(&temporary, &final_path)
        .await
        .map_err(|error| {
            format!(
                "Could not finalize recording {}: {error}",
                final_path.display()
            )
        })?;
    growing.store(false, std::sync::atomic::Ordering::Release);
    if let Ok(mut path) = current_path.lock() {
        *path = Some(final_path.clone());
    }
    Ok(final_path)
}

fn unique_path(directory: &Path, stem: &str, extension: &str) -> PathBuf {
    let first = directory.join(format!("{stem}.{extension}"));
    if !first.exists() {
        return first;
    }
    for suffix in 1..10_000 {
        let candidate = directory.join(format!("{stem}-{suffix}.{extension}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    directory.join(format!("{stem}-{}.{}", std::process::id(), extension))
}

#[cfg(test)]
mod regression_tests {
    use super::*;

    #[test]
    fn recording_names_are_safe_and_bounded() {
        assert_eq!(safe_name("  News / Tonight  "), "News _ Tonight");
        assert_eq!(safe_name("../../"), "Recording");
        assert!(safe_name(&"x".repeat(150)).len() <= 100);
    }

    #[test]
    fn negotiated_rtp_port_uses_server_port_not_client_port() {
        assert_eq!(
            negotiated_rtp_port("RTP/AVP;unicast;client_port=15004-15005;server_port=5006-5007"),
            Some(5006)
        );
        assert_eq!(
            negotiated_rtp_port("RTP/AVP;unicast;client_port=15004-15005"),
            None
        );
        assert_eq!(
            negotiated_rtp_port("RTP/AVP;server_port=invalid-5007"),
            None
        );
    }

    #[test]
    fn recording_filename_accepts_only_completed_ts_files_in_recordings_directory() {
        assert_eq!(completed_recording_name("recording.ts"), Ok("recording.ts"));
        for filename in [
            "folder/recording.ts",
            "../recording.ts",
            "recording.partial.ts",
            "recording.mp4",
        ] {
            assert!(completed_recording_name(filename).is_err(), "{filename}");
        }
    }
}
