//! A zip file that is sent while it is made. Its files are not compressed, as sound and pictures can not get smaller.
//! Files of more than 4 GB and zip files of any size are possible.
use crc32fast::Hasher;
use std::io::{Read, Result, Write};

/// From this size on, the longer form is used. A file can grow a little while it is read.
const LARGE: u64 = 0xf000_0000;
const NO_ROOM: u32 = u32::MAX;
/// Names in UTF-8, and sizes that come after the content
const FLAGS: u16 = 0x0808;

struct Entry {
    name: String,
    time: (u16, u16),
    crc: u32,
    size: u64,
    start: u64,
    large: bool,
}

pub struct ZipOut<W: Write> {
    out: W,
    written: u64,
    entries: Vec<Entry>,
}

/// Date and time as zip files have them
fn dos_time(modified: i64) -> (u16, u16) {
    use chrono::{Datelike, Timelike};
    let date = chrono::DateTime::from_timestamp_millis(modified).unwrap_or_default().with_timezone(&chrono::Local);
    if !(1980..2108).contains(&date.year()) {
        return (0, 0x21);
    }
    let day = (((date.year() - 1980) as u16) << 9) | ((date.month() as u16) << 5) | date.day() as u16;
    (((date.hour() as u16) << 11) | ((date.minute() as u16) << 5) | (date.second() as u16 / 2), day)
}

/// Numbers as bytes, the lowest first
struct Bytes(Vec<u8>);

impl Bytes {
    fn two(mut self, values: &[u16]) -> Bytes {
        values.iter().for_each(|v| self.0.extend(v.to_le_bytes()));
        self
    }
    fn four(mut self, values: &[u32]) -> Bytes {
        values.iter().for_each(|v| self.0.extend(v.to_le_bytes()));
        self
    }
    fn eight(mut self, values: &[u64]) -> Bytes {
        values.iter().for_each(|v| self.0.extend(v.to_le_bytes()));
        self
    }
    fn raw(mut self, data: &[u8]) -> Bytes {
        self.0.extend(data);
        self
    }
}

fn start() -> Bytes {
    Bytes(vec![])
}

impl<W: Write> ZipOut<W> {
    pub fn new(out: W) -> ZipOut<W> {
        ZipOut { out, written: 0, entries: vec![] }
    }

    fn send(&mut self, data: &Bytes) -> Result<()> {
        self.written += data.0.len() as u64;
        self.out.write_all(&data.0)
    }

    /// `size` is what the drive says about the file
    pub fn add(&mut self, name: &str, modified: i64, size: u64, mut file: impl Read) -> Result<()> {
        let (time, large, start_at) = (dos_time(modified), size > LARGE, self.written);
        let (room, extra) = if large { (NO_ROOM, 20) } else { (0, 0) };
        let mut head = start().raw(b"PK\x03\x04").two(&[if large { 45 } else { 20 }, FLAGS, 0, time.0, time.1]).four(&[0, room, room]).two(&[name.len() as u16, extra]).raw(name.as_bytes());
        if large {
            head = head.two(&[1, 16]).eight(&[0, 0]);
        }
        self.send(&head)?;
        let (mut crc, mut sent, mut buffer) = (Hasher::new(), 0, vec![0; 64 * 1024]);
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            crc.update(&buffer[..count]);
            self.out.write_all(&buffer[..count])?;
            sent += count as u64;
        }
        self.written += sent;
        if !large && sent > NO_ROOM as u64 {
            return Err(std::io::Error::other(format!("\"{name}\" has become much larger while it was read")));
        }
        let crc = crc.finalize();
        let end = start().raw(b"PK\x07\x08").four(&[crc]);
        self.send(&if large { end.eight(&[sent, sent]) } else { end.four(&[sent as u32, sent as u32]) })?;
        self.entries.push(Entry { name: name.into(), time, crc, size: sent, start: start_at, large });
        Ok(())
    }

    /// The list of all files, which is at the end of a zip file
    pub fn finish(mut self) -> Result<W> {
        let list_at = self.written;
        let entries = std::mem::take(&mut self.entries);
        for entry in &entries {
            let far = entry.start >= NO_ROOM as u64;
            let mut long = vec![];
            if entry.large {
                long.extend([entry.size, entry.size]);
            }
            if far {
                long.push(entry.start);
            }
            let version = if long.is_empty() { 20 } else { 45 };
            let size = if entry.large { NO_ROOM } else { entry.size as u32 };
            let mut row = start()
                .raw(b"PK\x01\x02")
                .two(&[version, version, FLAGS, 0, entry.time.0, entry.time.1])
                .four(&[entry.crc, size, size])
                .two(&[entry.name.len() as u16, if long.is_empty() { 0 } else { 4 + 8 * long.len() as u16 }, 0, 0, 0])
                .four(&[0, if far { NO_ROOM } else { entry.start as u32 }])
                .raw(entry.name.as_bytes());
            if !long.is_empty() {
                row = row.two(&[1, 8 * long.len() as u16]).eight(&long);
            }
            self.send(&row)?;
        }
        let (count, length, end_at) = (entries.len() as u64, self.written - list_at, self.written);
        let is_long = count >= u16::MAX as u64 || length >= NO_ROOM as u64 || list_at >= NO_ROOM as u64;
        if is_long {
            let end = start().raw(b"PK\x06\x06").eight(&[44]).two(&[45, 45]).four(&[0, 0]).eight(&[count, count, length, list_at]);
            self.send(&end.raw(b"PK\x06\x07").four(&[0]).eight(&[end_at]).four(&[1]))?;
        }
        let (count, length, list_at) = if is_long { (u16::MAX, NO_ROOM, NO_ROOM) } else { (count as u16, length as u32, list_at as u32) };
        self.send(&start().raw(b"PK\x05\x06").two(&[0, 0, count, count]).four(&[length, list_at]).two(&[0]))?;
        Ok(self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readable() {
        let mut zip = ZipOut::new(vec![]);
        zip.add("CD 1/Ä.mp3", 1_700_000_000_000, 5, &b"12345"[..]).unwrap();
        // In the long form, as for a file of more than 4 GB
        zip.add("b.txt", 0, LARGE + 1, &b"text"[..]).unwrap();
        zip.add("empty", 1_700_000_000_000, 0, &b""[..]).unwrap();
        let data = zip.finish().unwrap();
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(data)).unwrap();
        let mut found = vec![];
        for i in 0..zip.len() {
            let mut file = zip.by_index(i).unwrap();
            let mut text = String::new();
            file.read_to_string(&mut text).unwrap();
            found.push((file.name().to_string(), text));
        }
        assert_eq!(found, [("CD 1/Ä.mp3".to_string(), "12345".to_string()), ("b.txt".into(), "text".into()), ("empty".into(), String::new())]);
    }
}
