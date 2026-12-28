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

impl EitEvent {
    /// Parse a complete DVB EIT section (table IDs 0x4e through 0x6f).
    /// Programme channel_id is the decimal DVB service ID.
    pub fn parse_section(data: &[u8]) -> Result<Vec<Self>, EitError> {
        if data.len() < 18 { return Err(EitError::InvalidSection); }
        if !(0x4e..=0x6f).contains(&data[0]) { return Err(EitError::UnsupportedTable); }
        let section_len = (((data[1] & 0x0f) as usize) << 8) | data[2] as usize;
        let total = 3usize.checked_add(section_len).ok_or(EitError::InvalidSection)?;
        if total > data.len() || total < 18 { return Err(EitError::InvalidSection); }
        let service = u16::from_be_bytes([data[3], data[4]]);
        let tsid = u16::from_be_bytes([data[8], data[9]]);
        let onid = u16::from_be_bytes([data[10], data[11]]);
        let mut pos = 14usize;
        let end = total - 4;
        let mut result = Vec::new();
        while pos < end {
            if pos + 12 > end { return Err(EitError::InvalidSection); }
            let event_id = u16::from_be_bytes([data[pos], data[pos + 1]]);
            let start = decode_datetime(&data[pos + 2..pos + 7]).ok_or(EitError::InvalidSection)?;
            let duration = decode_bcd(&data[pos + 7..pos + 10]).ok_or(EitError::InvalidSection)?;
            if duration[0] > 23 || duration[1] > 59 || duration[2] > 59 { return Err(EitError::InvalidSection); }
            let seconds = i64::from(duration[0]) * 3600 + i64::from(duration[1]) * 60 + i64::from(duration[2]);
            let len = (((data[pos + 10] & 0x0f) as usize) << 8) | data[pos + 11] as usize;
            pos += 12;
            let desc_end = pos.checked_add(len).ok_or(EitError::InvalidSection)?;
            if desc_end > end { return Err(EitError::InvalidSection); }
            let (title, description, category) = descriptors(&data[pos..desc_end])?;
            pos = desc_end;
            if title.is_empty() || seconds == 0 { continue; }
            result.push(Self {
                service_id: service, transport_stream_id: tsid, original_network_id: onid,
                programme: Programme {
                    id: format!("{service}:{event_id}:{start}"),
                    channel_id: service.to_string(), title, subtitle: None, description, category,
                    start, end: start.saturating_add(seconds),
                },
            });
        }
        Ok(result)
    }
}

fn decode_bcd(data: &[u8]) -> Option<Vec<u8>> {
    data.iter().map(|b| {
        let hi = b >> 4; let lo = b & 0x0f;
        if hi > 9 || lo > 9 { None } else { Some(hi * 10 + lo) }
    }).collect()
}
fn decode_datetime(data: &[u8]) -> Option<i64> {
    if data.len() != 5 { return None; }
    let mjd = u16::from_be_bytes([data[0], data[1]]) as i64;
    let t = decode_bcd(&data[2..])?;
    if t[0] > 23 || t[1] > 59 || t[2] > 59 { return None; }
    Some((mjd - 40587) * 86400 + i64::from(t[0]) * 3600 + i64::from(t[1]) * 60 + i64::from(t[2]))
}
fn decode_text(data: &[u8]) -> String {
    let data = if data.first().is_some_and(|b| (1..=11).contains(b)) { &data[1..] } else { data };
    String::from_utf8_lossy(data).trim().to_owned()
}
fn descriptors(data: &[u8]) -> Result<(String, Option<String>, Option<String>), EitError> {
    let mut pos = 0usize; let mut title = String::new(); let mut desc = None; let mut category = None;
    while pos < data.len() {
        if pos + 2 > data.len() { return Err(EitError::InvalidSection); }
        let tag = data[pos]; let len = data[pos + 1] as usize; pos += 2;
        let end = pos.checked_add(len).ok_or(EitError::InvalidSection)?;
        if end > data.len() { return Err(EitError::InvalidSection); }
        let d = &data[pos..end];
        if tag == 0x4d && d.len() >= 5 {
            let n = d[3] as usize;
            if 4 + n < d.len() {
                title = decode_text(&d[4..4+n]);
                let p = 4+n; let l = d[p] as usize;
                if p+1+l <= d.len() { let s = decode_text(&d[p+1..p+1+l]); if !s.is_empty() { desc = Some(s); } }
            }
        } else if tag == 0x54 && !d.is_empty() {
            category = Some(match d[0] >> 4 {
                1 => "Movie/Drama", 2 => "News/Current Affairs", 3 => "Show/Game Show",
                4 => "Sports", 5 => "Children's/Youth", 6 => "Music/Ballet/Dance",
                7 => "Arts/Culture", 8 => "Social/Political/Economics",
                9 => "Education/Science", 10 => "Leisure/Hobbies", _ => "Other",
            }.to_owned());
        }
        pos = end;
    }
    Ok((title, desc, category))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_non_eit_table() { assert_eq!(EitEvent::parse_section(&[0; 20]), Err(EitError::UnsupportedTable)); }
    #[test]
    fn decodes_bcd() { assert_eq!(decode_bcd(&[0x01,0x30,0x45]).unwrap(), vec![1,30,45]); }
}
