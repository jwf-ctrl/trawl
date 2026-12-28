use crate::content::CLOUD_OR_OFFLINE;
use crate::document;
use crate::memory::{Memory, Stamp};
use crate::protocol::Row;
use crate::query::TYPES;
use crate::tags;
use crate::win;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::os::windows::fs::MetadataExt;
use std::sync::Arc;
use windows_sys::core::GUID;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fact {
    Width,
    Height,
    Bits,
    Duration,
    Title,
    Artist,
    Album,
    Genre,
    Track,
    Year,
    Author,
    Comment,
}

pub const KEYS: [(Fact, GUID, u32); 14] = [
    (Fact::Width, GUID::from_u128(0x6444048f_4c8b_11d1_8b70_080036b11a03), 3),
    (Fact::Height, GUID::from_u128(0x6444048f_4c8b_11d1_8b70_080036b11a03), 4),
    (Fact::Bits, GUID::from_u128(0x6444048f_4c8b_11d1_8b70_080036b11a03), 7),
    (Fact::Width, GUID::from_u128(0x64440491_4c8b_11d1_8b70_080036b11a03), 3),
    (Fact::Height, GUID::from_u128(0x64440491_4c8b_11d1_8b70_080036b11a03), 4),
    (Fact::Duration, GUID::from_u128(0x64440490_4c8b_11d1_8b70_080036b11a03), 3),
    (Fact::Title, GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9), 2),
    (Fact::Author, GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9), 4),
    (Fact::Comment, GUID::from_u128(0xf29f85e0_4ff9_1068_ab91_08002b27b3d9), 6),
    (Fact::Artist, GUID::from_u128(0x56a3372e_ce9c_11d2_9f0e_006097c686f6), 2),
    (Fact::Album, GUID::from_u128(0x56a3372e_ce9c_11d2_9f0e_006097c686f6), 4),
    (Fact::Year, GUID::from_u128(0x56a3372e_ce9c_11d2_9f0e_006097c686f6), 5),
    (Fact::Track, GUID::from_u128(0x56a3372e_ce9c_11d2_9f0e_006097c686f6), 7),
    (Fact::Genre, GUID::from_u128(0x56a3372e_ce9c_11d2_9f0e_006097c686f6), 11),
];
const MOST_BYTES: usize = 16 << 20;

#[derive(Default, Debug, PartialEq)]
pub struct Facts(Vec<(Fact, String)>);

static KNOWN: Memory<Arc<Facts>> = Memory::new(MOST_BYTES);

pub fn next_round() {
    KNOWN.next_round();
}

pub fn forget() {
    KNOWN.forget();
}

impl Facts {
    pub fn of(row: &Row) -> Option<Arc<Facts>> {
        if let Some(facts) = KNOWN.recall(row, |facts| Some(facts.clone())) {
            return Some(facts);
        }
        let mut file = File::open(&row.path).ok()?;
        let metadata = file.metadata().ok()?;
        if metadata.file_attributes() & CLOUD_OR_OFFLINE != 0 {
            return None;
        }
        let facts = match measured(&mut file) {
            Some((width, height, bits)) => {
                let numbers = [(Fact::Width, width), (Fact::Height, height), (Fact::Bits, bits)];
                Facts(numbers.map(|(fact, number)| (fact, number.to_string())).to_vec())
            }
            None => match tags::read(&mut file, metadata.len()) {
                Some(found) => Facts(found),
                None => {
                    drop(file);
                    Facts::told(&document::properties(&row.path)?)
                }
            },
        };
        let facts = Arc::new(facts);
        if let Some(stamp) = Stamp::of(row, &metadata) {
            let bytes = facts.0.iter().map(|(_, value)| size_of::<(Fact, String)>() + value.len()).sum();
            KNOWN.keep(stamp, facts.clone(), bytes);
        }
        Some(facts)
    }

    pub fn are_in(path: &str) -> bool {
        let extension = path.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase()).unwrap_or_default();
        let is_media = |(kind, extensions): &(&str, &str)| {
            matches!(*kind, "audio" | "video" | "image") && extensions.split(';').any(|known| known == extension)
        };
        TYPES.iter().any(is_media) || document::is_one(path)
    }

    fn told(lines: &str) -> Facts {
        let mut facts = Facts::default();
        for (key, value) in lines.lines().filter_map(|line| line.split_once('\t')) {
            let Some(&(fact, ..)) = key.parse().ok().and_then(|key: usize| KEYS.get(key)) else { continue };
            if value.trim().is_empty() || facts.text(fact).is_some() {
                continue;
            }
            let value = match (fact, value.parse::<u64>()) {
                (Fact::Duration, Ok(ticks)) => (ticks / win::TICKS_PER_SECOND).to_string(),
                _ => value.trim().to_string(),
            };
            facts.0.push((fact, value));
        }
        facts
    }

    pub fn text(&self, wanted: Fact) -> Option<&str> {
        self.0.iter().find(|(fact, _)| *fact == wanted).map(|(_, value)| value.as_str())
    }

    pub fn number(&self, wanted: Fact) -> Option<u64> {
        self.text(wanted)?.parse().ok()
    }

    pub fn summary(&self) -> String {
        let text = |fact| self.text(fact).map(str::to_string);
        let size = self.number(Fact::Width).zip(self.number(Fact::Height)).filter(|size| size.0 > 0);
        let title = [text(Fact::Artist).or_else(|| text(Fact::Author)), text(Fact::Title)];
        let title = title.into_iter().flatten().collect::<Vec<_>>().join(" – ");
        let time = self.number(Fact::Duration).map(|seconds| match (seconds / 3600, seconds / 60 % 60, seconds % 60) {
            (0, minutes, seconds) => format!("{minutes}:{seconds:02}"),
            (hours, minutes, seconds) => format!("{hours}:{minutes:02}:{seconds:02}"),
        });
        let parts = [
            Some(title).filter(|title| !title.is_empty()),
            text(Fact::Album),
            text(Fact::Year),
            size.map(|(width, height)| format!("{width} × {height}")),
            self.number(Fact::Bits).map(|bits| format!("{bits} bit")),
            time,
            text(Fact::Genre),
            text(Fact::Comment),
        ];
        parts.into_iter().flatten().collect::<Vec<_>>().join("  ·  ")
    }
}

fn measured(file: &mut (impl Read + Seek)) -> Option<(u32, u32, u32)> {
    let mut head = [0; 32];
    let length = file.read(&mut head).ok()?;
    let word = |at: usize| u16::from_le_bytes([head[at], head[at + 1]]) as u32;
    let long = |at: usize| u32::from_le_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
    match &head[..length] {
        [0x89, b'P', b'N', b'G', ..] if length == head.len() => {
            let samples = [1, 0, 3, 1, 2, 0, 4].get(head[25] as usize)?;
            Some((long(16).swap_bytes(), long(20).swap_bytes(), head[24] as u32 * samples))
        }
        [b'G', b'I', b'F', b'8', ..] if length == head.len() => Some((word(6), word(8), 8)),
        [b'B', b'M', ..] if length == head.len() && long(14) >= 40 => {
            Some((long(18), (long(22) as i32).unsigned_abs(), word(28)))
        }
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', b'V', b'P', b'8', kind, ..]
            if length == head.len() =>
        {
            let three = |at: usize| (long(at) & 0xFF_FFFF) + 1;
            match kind {
                b'X' => Some((three(24), three(27), if head[20] & 16 != 0 { 32 } else { 24 })),
                b'L' => Some(((long(21) & 0x3FFF) + 1, (long(21) >> 14 & 0x3FFF) + 1, if long(21) >> 28 & 1 != 0 { 32 } else { 24 })),
                _ => Some((word(26) & 0x3FFF, word(28) & 0x3FFF, 24)),
            }
        }
        [0xFF, 0xD8, 0xFF, ..] => frame(file),
        _ => None,
    }
}

fn frame(file: &mut (impl Read + Seek)) -> Option<(u32, u32, u32)> {
    let mut file = BufReader::new(file);
    file.seek(SeekFrom::Start(2)).ok()?;
    loop {
        let mut marker = [0; 4];
        file.read_exact(&mut marker[..2]).ok()?;
        while marker[1] == 0xFF {
            file.read_exact(&mut marker[1..2]).ok()?;
        }
        if marker[0] != 0xFF {
            return None;
        }
        file.read_exact(&mut marker[2..]).ok()?;
        let length = u16::from_be_bytes([marker[2], marker[3]]) as i64;
        if matches!(marker[1], 0xC0..=0xCF) && !matches!(marker[1], 0xC4 | 0xC8 | 0xCC) {
            let mut frame = [0; 6];
            file.read_exact(&mut frame).ok()?;
            let pair = |at: usize| u16::from_be_bytes([frame[at], frame[at + 1]]) as u32;
            return Some((pair(3), pair(1), frame[0] as u32 * frame[5] as u32));
        }
        file.seek_relative(length - 2).ok()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn size(bytes: &[u8]) -> Option<(u32, u32, u32)> {
        let mut padded = bytes.to_vec();
        padded.resize(bytes.len().max(64), 0);
        measured(&mut Cursor::new(padded))
    }

    #[test]
    fn pictures_tell_their_size() {
        let png = [b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".as_slice(), &[0, 0, 7, 128, 0, 0, 4, 56, 8, 6]].concat();
        assert_eq!(size(&png), Some((1920, 1080, 32)));
        assert_eq!(size(b"GIF89a\x40\x01\xC8\x00\xF7"), Some((320, 200, 8)));
        let mut bmp = [0; 40];
        bmp[..2].copy_from_slice(b"BM");
        (bmp[14], bmp[18], bmp[28]) = (40, 100, 24);
        bmp[22..26].copy_from_slice(&(-50i32).to_le_bytes());
        assert_eq!(size(&bmp), Some((100, 50, 24)));
        let webp = [b"RIFF\0\0\0\0WEBPVP8X\x0A\0\0\0\x10\0\0\0".as_slice(), &[0x7F, 0x07, 0, 0x37, 0x04, 0]].concat();
        assert_eq!(size(&webp), Some((1920, 1080, 32)));
        let jpeg = b"\xFF\xD8\xFF\xE1\x00\x06Exif\xFF\xFF\xC4\x00\x03\x00\xFF\xC2\x00\x11\x08\x04\x38\x07\x80\x03";
        assert_eq!(size(jpeg), Some((1920, 1080, 24)));
        assert_eq!(size(b"\xFF\xD8\xFF\xE1\xFF\xFF"), None);
        assert_eq!(size(b"plain text"), None);
        assert_eq!(measured(&mut Cursor::new(b"\x89PNG")), None);
    }

    #[test]
    fn what_windows_tells_is_understood() {
        let facts = Facts::told("6\tHeroes\n9\tDavid Bowie\n5\t3705000000\n6\tother\n10\t \n99\tx\n0\t1\n");
        assert_eq!(facts.number(Fact::Duration), Some(370));
        assert_eq!((facts.text(Fact::Title), facts.text(Fact::Album)), (Some("Heroes"), None));
        assert_eq!(facts.summary(), "David Bowie – Heroes  ·  6:10");
    }
}
