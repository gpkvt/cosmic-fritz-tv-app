use crate::Programme;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EitEvent {
    pub service_id: u16,
    pub transport_stream_id: u16,
    pub original_network_id: u16,
    pub programme: Programme,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum EitError {
    #[error("not a supported DVB EIT table")]
    UnsupportedTable,
    #[error("truncated or malformed DVB EIT section")]
    InvalidSection,
}

/// Reassembles DVB EIT sections from 188-byte MPEG-TS packets on PID 0x0012.
#[derive(Debug, Clone)]
pub struct EitSectionAssembler {
    buffer: Vec<u8>,
    pid: u16,
}
impl Default for EitSectionAssembler {
    fn default() -> Self {
        Self {
            buffer: Vec::new(),
            pid: 0x0012,
        }
    }
}
impl EitSectionAssembler {
    pub fn for_pid(pid: u16) -> Self {
        Self {
            buffer: Vec::new(),
            pid,
        }
    }
    pub fn push_ts_packet(&mut self, packet: &[u8]) -> Result<Vec<Vec<u8>>, EitError> {
        if packet.len() != 188 || packet[0] != 0x47 {
            return Err(EitError::InvalidSection);
        }
        let pid = (((packet[1] & 0x1f) as u16) << 8) | packet[2] as u16;
        if pid != self.pid {
            return Ok(Vec::new());
        }
        let control = (packet[3] >> 4) & 3;
        if control == 0 {
            return Err(EitError::InvalidSection);
        }
        if control == 2 {
            return Ok(Vec::new());
        }
        let mut offset = 4usize;
        if control == 3 {
            offset = 5 + packet[4] as usize;
            if offset > 188 {
                return Err(EitError::InvalidSection);
            }
        }
        if offset >= 188 {
            return Ok(Vec::new());
        }
        let payload = &packet[offset..];
        if packet[1] & 0x40 != 0 {
            if payload.is_empty() {
                return Err(EitError::InvalidSection);
            }
            let pointer = payload[0] as usize;
            if pointer + 1 > payload.len() {
                return Err(EitError::InvalidSection);
            }
            self.buffer.extend_from_slice(&payload[1..1 + pointer]);
            let mut sections = self.take_complete_sections()?;
            self.buffer.clear();
            self.buffer.extend_from_slice(&payload[1 + pointer..]);
            sections.extend(self.take_complete_sections()?);
            Ok(sections)
        } else {
            self.buffer.extend_from_slice(payload);
            self.take_complete_sections()
        }
    }
    fn take_complete_sections(&mut self) -> Result<Vec<Vec<u8>>, EitError> {
        let mut sections = Vec::new();
        loop {
            while self.buffer.first() == Some(&0xff) {
                self.buffer.remove(0);
            }
            if self.buffer.len() < 3 {
                break;
            }
            let len = (((self.buffer[1] & 0x0f) as usize) << 8) | self.buffer[2] as usize;
            let total = 3usize.checked_add(len).ok_or(EitError::InvalidSection)?;
            if total > 4096 {
                self.buffer.clear();
                return Err(EitError::InvalidSection);
            }
            if self.buffer.len() < total {
                break;
            }
            sections.push(self.buffer.drain(..total).collect());
        }
        Ok(sections)
    }
}

/// DVB service identity decoded from an SDT (Service Description Table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DvbService {
    pub service_id: u16,
    pub transport_stream_id: u16,
    pub original_network_id: u16,
    pub name: String,
}

impl DvbService {
    /// Parse DVB SDT actual/other sections (table IDs 0x42 and 0x46).
    pub fn parse_sdt_section(data: &[u8]) -> Result<Vec<Self>, EitError> {
        if data.len() < 15 {
            return Err(EitError::InvalidSection);
        }
        if data[0] != 0x42 && data[0] != 0x46 {
            return Err(EitError::UnsupportedTable);
        }
        let section_len = (((data[1] & 0x0f) as usize) << 8) | data[2] as usize;
        let total = 3usize
            .checked_add(section_len)
            .ok_or(EitError::InvalidSection)?;
        if total > data.len() || total < 15 {
            return Err(EitError::InvalidSection);
        }
        let transport_stream_id = u16::from_be_bytes([data[3], data[4]]);
        let original_network_id = u16::from_be_bytes([data[8], data[9]]);
        let mut pos = 11usize;
        let end = total - 4;
        let mut services = Vec::new();
        while pos < end {
            if pos + 5 > end {
                return Err(EitError::InvalidSection);
            }
            let service_id = u16::from_be_bytes([data[pos], data[pos + 1]]);
            let descriptor_len = (((data[pos + 3] & 0x0f) as usize) << 8) | data[pos + 4] as usize;
            pos += 5;
            let descriptor_end = pos
                .checked_add(descriptor_len)
                .ok_or(EitError::InvalidSection)?;
            if descriptor_end > end {
                return Err(EitError::InvalidSection);
            }
            let mut descriptor_pos = pos;
            let mut name = String::new();
            while descriptor_pos < descriptor_end {
                if descriptor_pos + 2 > descriptor_end {
                    return Err(EitError::InvalidSection);
                }
                let tag = data[descriptor_pos];
                let len = data[descriptor_pos + 1] as usize;
                descriptor_pos += 2;
                let next = descriptor_pos
                    .checked_add(len)
                    .ok_or(EitError::InvalidSection)?;
                if next > descriptor_end {
                    return Err(EitError::InvalidSection);
                }
                let descriptor = &data[descriptor_pos..next];
                if tag == 0x48 && descriptor.len() >= 3 {
                    let provider_len = descriptor[1] as usize;
                    let name_len_pos = 2usize
                        .checked_add(provider_len)
                        .ok_or(EitError::InvalidSection)?;
                    if name_len_pos < descriptor.len() {
                        let name_len = descriptor[name_len_pos] as usize;
                        if name_len_pos + 1 + name_len <= descriptor.len() {
                            name = decode_text(
                                &descriptor[name_len_pos + 1..name_len_pos + 1 + name_len],
                            );
                        }
                    }
                }
                descriptor_pos = next;
            }
            if !name.is_empty() {
                services.push(Self {
                    service_id,
                    transport_stream_id,
                    original_network_id,
                    name,
                });
            }
            pos = descriptor_end;
        }
        Ok(services)
    }
}

impl EitEvent {
    /// Parse a complete DVB EIT section (table IDs 0x4e through 0x6f).
    /// Programme channel_id is the decimal DVB service ID.
    pub fn parse_section(data: &[u8]) -> Result<Vec<Self>, EitError> {
        if data.len() < 18 {
            return Err(EitError::InvalidSection);
        }
        if !(0x4e..=0x6f).contains(&data[0]) {
            return Err(EitError::UnsupportedTable);
        }
        let section_len = (((data[1] & 0x0f) as usize) << 8) | data[2] as usize;
        let total = 3usize
            .checked_add(section_len)
            .ok_or(EitError::InvalidSection)?;
        if total > data.len() || total < 18 {
            return Err(EitError::InvalidSection);
        }
        let service = u16::from_be_bytes([data[3], data[4]]);
        let tsid = u16::from_be_bytes([data[8], data[9]]);
        let onid = u16::from_be_bytes([data[10], data[11]]);
        let mut pos = 14usize;
        let end = total - 4;
        let mut result = Vec::new();
        while pos < end {
            if pos + 12 > end {
                return Err(EitError::InvalidSection);
            }
            let event_id = u16::from_be_bytes([data[pos], data[pos + 1]]);
            let start = decode_datetime(&data[pos + 2..pos + 7]).ok_or(EitError::InvalidSection)?;
            let duration = decode_bcd(&data[pos + 7..pos + 10]).ok_or(EitError::InvalidSection)?;
            if duration[0] > 23 || duration[1] > 59 || duration[2] > 59 {
                return Err(EitError::InvalidSection);
            }
            let seconds = i64::from(duration[0]) * 3600
                + i64::from(duration[1]) * 60
                + i64::from(duration[2]);
            let len = (((data[pos + 10] & 0x0f) as usize) << 8) | data[pos + 11] as usize;
            pos += 12;
            let desc_end = pos.checked_add(len).ok_or(EitError::InvalidSection)?;
            if desc_end > end {
                return Err(EitError::InvalidSection);
            }
            let (title, description, category) = descriptors(&data[pos..desc_end])?;
            pos = desc_end;
            if title.is_empty() || seconds == 0 {
                continue;
            }
            result.push(Self {
                service_id: service,
                transport_stream_id: tsid,
                original_network_id: onid,
                programme: Programme {
                    id: format!("{onid}:{tsid}:{service}:{event_id}:{start}"),
                    channel_id: service.to_string(),
                    title,
                    subtitle: None,
                    description,
                    category,
                    start,
                    end: start.saturating_add(seconds),
                },
            });
        }
        Ok(result)
    }
}

fn decode_bcd(data: &[u8]) -> Option<Vec<u8>> {
    data.iter()
        .map(|b| {
            let hi = b >> 4;
            let lo = b & 0x0f;
            if hi > 9 || lo > 9 {
                None
            } else {
                Some(hi * 10 + lo)
            }
        })
        .collect()
}
fn decode_datetime(data: &[u8]) -> Option<i64> {
    if data.len() != 5 {
        return None;
    }
    let mjd = u16::from_be_bytes([data[0], data[1]]) as i64;
    let t = decode_bcd(&data[2..])?;
    if t[0] > 23 || t[1] > 59 || t[2] > 59 {
        return None;
    }
    Some((mjd - 40587) * 86400 + i64::from(t[0]) * 3600 + i64::from(t[1]) * 60 + i64::from(t[2]))
}
/// Decode DVB SI text fields according to ETSI EN 300 468.
fn decode_text(data: &[u8]) -> String {
    if data.is_empty() {
        return String::new();
    }
    match data[0] {
        0x15 => String::from_utf8_lossy(&data[1..]).trim().to_owned(),
        0x11 => {
            let units = data[1..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                .collect::<Vec<_>>();
            String::from_utf16_lossy(&units).trim().to_owned()
        }
        0x01..=0x0b => {
            let iso = match data[0] {
                0x01 => 5,
                0x02 => 6,
                0x03 => 7,
                0x04 => 8,
                0x05 => 9,
                0x06 => 10,
                0x07 => 11,
                0x09 => 13,
                0x0a => 14,
                0x0b => 15,
                _ => 0,
            };
            if iso == 0 {
                return decode_iso6937(&data[1..]).trim().to_owned();
            }
            let label = format!("iso-8859-{iso}");
            let encoding = encoding_rs::Encoding::for_label(label.as_bytes())
                .unwrap_or(encoding_rs::WINDOWS_1252);
            encoding
                .decode_without_bom_handling(&data[1..])
                .0
                .trim()
                .to_owned()
        }
        0x10 if data.len() >= 3 && data[1] == 0x00 => {
            let label = format!("iso-8859-{}", data[2]);
            let encoding = encoding_rs::Encoding::for_label(label.as_bytes())
                .unwrap_or(encoding_rs::WINDOWS_1252);
            encoding
                .decode_without_bom_handling(&data[3..])
                .0
                .trim()
                .to_owned()
        }
        _ => decode_iso6937(data).trim().to_owned(),
    }
}

/// DVB's default ISO-6937 repertoire uses accent-prefix sequences.
fn decode_iso6937(data: &[u8]) -> String {
    let mut output = String::new();
    let mut index = 0;
    while index < data.len() {
        let byte = data[index];
        if byte == 0x8a {
            output.push('\n');
            index += 1;
            continue;
        }
        if byte == 0x86 || byte == 0x87 || byte < 0x20 || (0x80..=0x9f).contains(&byte) {
            index += 1;
            continue;
        }
        let combining = match byte {
            0xc1 => Some('\u{0300}'),
            0xc2 => Some('\u{0301}'),
            0xc3 => Some('\u{0302}'),
            0xc4 => Some('\u{0303}'),
            0xc5 => Some('\u{0304}'),
            0xc6 => Some('\u{0306}'),
            0xc7 => Some('\u{0307}'),
            0xc8 => Some('\u{0308}'),
            0xca => Some('\u{030a}'),
            0xcb => Some('\u{0327}'),
            0xcd => Some('\u{030b}'),
            0xce => Some('\u{0328}'),
            0xcf => Some('\u{030c}'),
            _ => None,
        };
        if let Some(mark) = combining {
            index += 1;
            if let Some(&base) = data.get(index) {
                let encoded = [base];
                let (decoded, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(&encoded);
                output.push_str(&decoded);
                output.push(mark);
                index += 1;
            }
            continue;
        }
        let encoded = [byte];
        let (decoded, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(&encoded);
        output.push_str(&decoded);
        index += 1;
    }
    output
}
fn descriptors(data: &[u8]) -> Result<(String, Option<String>, Option<String>), EitError> {
    let mut pos = 0usize;
    let mut title = String::new();
    let mut desc = None;
    let mut category = None;
    while pos < data.len() {
        if pos + 2 > data.len() {
            return Err(EitError::InvalidSection);
        }
        let tag = data[pos];
        let len = data[pos + 1] as usize;
        pos += 2;
        let end = pos.checked_add(len).ok_or(EitError::InvalidSection)?;
        if end > data.len() {
            return Err(EitError::InvalidSection);
        }
        let d = &data[pos..end];
        if tag == 0x4d && d.len() >= 5 {
            let n = d[3] as usize;
            if 4 + n < d.len() {
                title = decode_text(&d[4..4 + n]);
                let p = 4 + n;
                let l = d[p] as usize;
                if p + 1 + l <= d.len() {
                    let s = decode_text(&d[p + 1..p + 1 + l]);
                    if !s.is_empty() {
                        desc = Some(s);
                    }
                }
            }
        } else if tag == 0x54 && !d.is_empty() {
            category = Some(
                match d[0] >> 4 {
                    1 => "Movie/Drama",
                    2 => "News/Current Affairs",
                    3 => "Show/Game Show",
                    4 => "Sports",
                    5 => "Children's/Youth",
                    6 => "Music/Ballet/Dance",
                    7 => "Arts/Culture",
                    8 => "Social/Political/Economics",
                    9 => "Education/Science",
                    10 => "Leisure/Hobbies",
                    _ => "Other",
                }
                .to_owned(),
            );
        }
        pos = end;
    }
    Ok((title, desc, category))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sdt_service_name() {
        // SDT service descriptor: service type 1, empty provider, name "News HD".
        let section = [
            0x42, 0xb0, 0x1d, 0x00, 0x01, 0xc1, 0x00, 0x00, 0x00, 0x01, 0xff, 0x00, 0x2a, 0xff,
            0xf0, 0x0c, 0x48, 0x0a, 0x01, 0x00, 0x07, b'N', b'e', b'w', b's', b' ', b'H', b'D',
            0x00, 0x00, 0x00, 0x00,
        ];
        let services = DvbService::parse_sdt_section(&section).unwrap();
        assert_eq!(
            services,
            vec![DvbService {
                service_id: 42,
                transport_stream_id: 1,
                original_network_id: 1,
                name: "News HD".into()
            }]
        );
    }

    #[test]
    fn decodes_default_dvb_iso6937_accented_text() {
        assert_eq!(decode_text(&[b'C', 0xc2, b'e', b'f', b'e']), "Ce\u{0301}fe");
    }

    #[test]
    fn decodes_dvb_utf8_selector() {
        assert_eq!(decode_text(&[0x15, 0x43, 0x61, 0x66, 0xc3, 0xa9]), "Café");
    }

    #[test]
    fn decodes_dvb_iso_8859_9_selector() {
        assert_eq!(
            decode_text(&[0x05, 0xdd, 0x73, 0x74, 0x61, 0x6e, 0x62, 0x75, 0x6c]),
            "İstanbul"
        );
    }

    #[test]
    fn rejects_non_eit_table() {
        assert_eq!(
            EitEvent::parse_section(&[0; 20]),
            Err(EitError::UnsupportedTable)
        );
    }
    #[test]
    fn decodes_bcd() {
        assert_eq!(decode_bcd(&[0x01, 0x30, 0x45]).unwrap(), vec![1, 30, 45]);
    }
    #[test]
    fn parses_short_event_descriptor_and_duration() {
        let section = [
            0x4e, 0xb0, 0x29, 0x00, 0x01, 0xc1, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x4e,
            0x00, 0x02, 0x9e, 0x8b, 0x12, 0x00, 0x00, 0x01, 0x00, 0x00, 0x80, 0x0e, 0x4d, 0x0c,
            b'e', b'n', b'g', 0x04, b'N', b'e', b'w', b's', 0x03, b'N', b'o', b'w', 0x00, 0x00,
            0x00, 0x00,
        ];
        let events = EitEvent::parse_section(&section).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].programme.title, "News");
        assert_eq!(events[0].programme.description.as_deref(), Some("Now"));
        assert_eq!(events[0].programme.duration_seconds(), 3600);

        // DVB event IDs are scoped to a service, and service IDs are scoped
        // to a transport stream/network. The programme key must retain all
        // three identity fields so equal event IDs on different multiplexes
        // cannot collide in the shared EIT queue.
        let mut other_multiplex = section;
        other_multiplex[8] = 0x02; // transport_stream_id
        let other_events = EitEvent::parse_section(&other_multiplex).unwrap();
        assert_ne!(events[0].programme.id, other_events[0].programme.id);
    }

    #[test]
    fn reassembles_eit_section_from_transport_packet() {
        let section = [
            0x4e, 0xb0, 0x0f, 0, 1, 0xc1, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0,
        ];
        let mut packet = [0xff; 188];
        packet[0] = 0x47;
        packet[1] = 0x40;
        packet[2] = 0x12;
        packet[3] = 0x10;
        packet[4] = 0;
        packet[5..5 + section.len()].copy_from_slice(&section);
        let mut assembler = EitSectionAssembler::default();
        let sections = assembler.push_ts_packet(&packet).unwrap();
        assert_eq!(sections, vec![section.to_vec()]);
        assert!(EitEvent::parse_section(&sections[0]).unwrap().is_empty());
    }
}
