use crate::facts::Fact;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};

type Found = Vec<(Fact, String)>;

const MOST_TEXT: usize = 64 << 10;
const MOST_TAG: u32 = 8 << 20;
const MOST_NOISE: usize = 64 << 10;
const DEEPEST: usize = 8;

const GENRES: [&str; 126] = [
    "Blues", "Classic Rock", "Country", "Dance", "Disco", "Funk", "Grunge", "Hip-Hop", "Jazz", "Metal", "New Age",
    "Oldies", "Other", "Pop", "R&B", "Rap", "Reggae", "Rock", "Techno", "Industrial", "Alternative", "Ska",
    "Death Metal", "Pranks", "Soundtrack", "Euro-Techno", "Ambient", "Trip-Hop", "Vocal", "Jazz+Funk", "Fusion",
    "Trance", "Classical", "Instrumental", "Acid", "House", "Game", "Sound Clip", "Gospel", "Noise", "AlternRock",
    "Bass", "Soul", "Punk", "Space", "Meditative", "Instrumental Pop", "Instrumental Rock", "Ethnic", "Gothic",
    "Darkwave", "Techno-Industrial", "Electronic", "Pop-Folk", "Eurodance", "Dream", "Southern Rock", "Comedy",
    "Cult", "Gangsta", "Top 40", "Christian Rap", "Pop/Funk", "Jungle", "Native American", "Cabaret", "New Wave",
    "Psychadelic", "Rave", "Showtunes", "Trailer", "Lo-Fi", "Tribal", "Acid Punk", "Acid Jazz", "Polka", "Retro",
    "Musical", "Rock & Roll", "Hard Rock", "Folk", "Folk-Rock", "National Folk", "Swing", "Fast Fusion", "Bebop",
    "Latin", "Revival", "Celtic", "Bluegrass", "Avantgarde", "Gothic Rock", "Progressive Rock", "Psychedelic Rock",
    "Symphonic Rock", "Slow Rock", "Big Band", "Chorus", "Easy Listening", "Acoustic", "Humour", "Speech", "Chanson",
    "Opera", "Chamber Music", "Sonata", "Symphony", "Booty Bass", "Primus", "Porn Groove", "Satire", "Slow Jam",
    "Club", "Tango", "Samba", "Folklore", "Ballad", "Power Ballad", "Rhythmic Soul", "Freestyle", "Duet", "Punk Rock",
    "Drum Solo", "A capella", "Euro-House", "Dance Hall",
];

pub fn read(file: &mut (impl Read + Seek), length: u64) -> Option<Found> {
    let mut head = [0; 12];
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_exact(&mut head).ok()?;
    let mut file = BufReader::new(file);
    let mut found = Found::new();
    match &head {
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'A', b'V', b'E'] => wave(&mut file, &mut found)?,
        [b'O', b'g', b'g', b'S', ..] => ogg(&mut file, length, &mut found)?,
        [b'f', b'L', b'a', b'C', ..] => flac(&mut file, 4, &mut found)?,
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => {
            atoms(&mut file, 0, length, 0, &mut found);
            found.iter().find(|(fact, _)| *fact == Fact::Duration)?;
        }
        [b'I', b'D', b'3', ..] | [0xFF, 0xE2..=0xFF, ..] => mp3(&mut file, length, &mut found)?,
        _ => return None,
    }
    Some(found)
}

fn add(found: &mut Found, fact: Fact, value: &str) {
    let value = value.trim_matches(['\0', ' ', '\n', '\r', '\t']);
    let value = match fact {
        Fact::Track | Fact::Year => {
            let digits = value.split(|c: char| !c.is_ascii_digit()).next().unwrap_or("").trim_start_matches('0');
            digits.get(..4).unwrap_or(digits)
        }
        _ => value,
    };
    if !value.is_empty() && !found.iter().any(|(known, _)| *known == fact) {
        found.push((fact, value.replace(['\0', '\n', '\r', '\t'], " ")));
    }
}

fn add_seconds(found: &mut Found, count: u64, per_second: u64) {
    if let Some(seconds) = count.checked_div(per_second) {
        add(found, Fact::Duration, &seconds.to_string());
    }
}

fn genre(text: &str) -> &str {
    let number = text.strip_prefix('(').and_then(|text| text.split_once(')')).map_or(text, |(number, _)| number);
    number.trim().parse().ok().and_then(|number: usize| GENRES.get(number)).copied().unwrap_or(text)
}

fn bytes(file: &mut impl Read, length: usize) -> Option<Vec<u8>> {
    let mut out = vec![0; length];
    file.read_exact(&mut out).ok().map(|()| out)
}

fn array<const N: usize>(file: &mut impl Read) -> Option<[u8; N]> {
    let mut out = [0; N];
    file.read_exact(&mut out).ok().map(|()| out)
}

fn wave<R: Read + Seek>(file: &mut BufReader<R>, found: &mut Found) -> Option<()> {
    const NAMES: [(&[u8; 4], Fact); 7] = [
        (b"INAM", Fact::Title), (b"IART", Fact::Artist), (b"IPRD", Fact::Album), (b"IGNR", Fact::Genre),
        (b"ICRD", Fact::Year), (b"ICMT", Fact::Comment), (b"ITRK", Fact::Track),
    ];
    let mut rate = 0;
    while let Some(head) = array::<8>(file) {
        let length = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
        let mut rest = length as i64 + (length & 1) as i64;
        match &head[..4] {
            b"fmt " if length >= 16 => {
                let format = array::<16>(file)?;
                rate = u32::from_le_bytes([format[8], format[9], format[10], format[11]]);
                rest -= 16;
            }
            b"data" => add_seconds(found, length as u64, rate as u64),
            b"LIST" if (4..=MOST_TEXT as u32).contains(&length) => {
                let list = bytes(file, rest as usize)?;
                let mut entries = list.strip_prefix(b"INFO").unwrap_or_default();
                while let Some((head, after)) = entries.split_first_chunk::<8>() {
                    let long = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
                    let Some(value) = after.get(..long) else { break };
                    if let Some((_, fact)) = NAMES.iter().find(|(name, _)| name[..] == head[..4]) {
                        add(found, *fact, &plain(value));
                    }
                    entries = after.get(long + (long & 1)..).unwrap_or_default();
                }
                rest = 0;
            }
            _ => {}
        }
        file.seek_relative(rest).ok()?;
    }
    Some(())
}

fn plain(text: &[u8]) -> String {
    match std::str::from_utf8(text) {
        Ok(text) => text.to_string(),
        Err(_) => text.iter().map(|&byte| byte as char).collect(),
    }
}

fn flac<R: Read + Seek>(file: &mut BufReader<R>, start: u64, found: &mut Found) -> Option<()> {
    file.seek(SeekFrom::Start(start)).ok()?;
    loop {
        let head = array::<4>(file)?;
        let length = u32::from_be_bytes([0, head[1], head[2], head[3]]) as usize;
        match head[0] & 0x7F {
            0 if length >= 18 => {
                let block = bytes(file, length)?;
                let packed = u64::from_be_bytes(block[10..18].try_into().ok()?);
                add_seconds(found, packed & 0xF_FFFF_FFFF, packed >> 44);
            }
            4 if length <= MOST_TAG as usize => comments(&bytes(file, length)?, found)?,
            _ => file.seek_relative(length as i64).ok()?,
        }
        if head[0] & 0x80 != 0 {
            return Some(());
        }
    }
}

fn comments(block: &[u8], found: &mut Found) -> Option<()> {
    const NAMES: [(&str, Fact); 9] = [
        ("TITLE", Fact::Title), ("ARTIST", Fact::Artist), ("ALBUM", Fact::Album), ("GENRE", Fact::Genre),
        ("TRACKNUMBER", Fact::Track), ("DATE", Fact::Year), ("YEAR", Fact::Year), ("COMMENT", Fact::Comment),
        ("DESCRIPTION", Fact::Comment),
    ];
    fn next<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
        let (length, after) = rest.split_first_chunk::<4>()?;
        let (value, after) = after.split_at_checked(u32::from_le_bytes(*length) as usize)?;
        *rest = after;
        Some(value)
    }
    let mut rest = block;
    next(&mut rest)?;
    rest = rest.get(4..)?;
    let lines: Vec<String> = std::iter::from_fn(|| next(&mut rest)).map(plain).collect();
    for (name, fact) in NAMES {
        let pairs = lines.iter().filter_map(|line| line.split_once('='));
        let values: Vec<&str> = pairs.filter(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value).collect();
        add(found, fact, &values.join("; "));
    }
    Some(())
}

/// Vorbis and Opus: the first packet has the rate, the second one the comments, the last page the length.
fn ogg<R: Read + Seek>(file: &mut BufReader<R>, length: u64, found: &mut Found) -> Option<()> {
    file.seek(SeekFrom::Start(0)).ok()?;
    let (mut packets, mut packet) = (Vec::new(), Vec::new());
    while packets.len() < 2 && packet.len() < MOST_TAG as usize {
        let head = array::<27>(file)?;
        if !head.starts_with(b"OggS") {
            return None;
        }
        for size in bytes(file, head[26] as usize)? {
            packet.extend(bytes(file, size as usize)?);
            if size < 255 {
                packets.push(std::mem::take(&mut packet));
            }
        }
    }
    let [first, second, ..] = packets.as_slice() else { return None };
    let (rate, early) = match first.as_slice() {
        [1, b'v', b'o', b'r', b'b', b'i', b's', _, _, _, _, _, a, b, c, d, ..] => (u32::from_le_bytes([*a, *b, *c, *d]), 0),
        [b'O', b'p', b'u', b's', b'H', b'e', b'a', b'd', _, _, a, b, ..] => (48_000, u16::from_le_bytes([*a, *b])),
        _ => return None,
    };
    comments(second.get(if early == 0 && first[0] == 1 { 7 } else { 8 }..)?, found);
    file.seek(SeekFrom::Start(length.saturating_sub(MOST_NOISE as u64))).ok()?;
    let mut end = Vec::new();
    file.take(MOST_NOISE as u64).read_to_end(&mut end).ok()?;
    let last = end.get(memchr::memmem::rfind(&end, b"OggS")? + 6..)?.first_chunk::<8>()?;
    add_seconds(found, u64::from_le_bytes(*last).saturating_sub(early as u64), rate as u64);
    Some(())
}

fn atoms<R: Read + Seek>(file: &mut BufReader<R>, start: u64, end: u64, depth: usize, found: &mut Found) {
    const NAMES: [(&[u8; 4], Fact); 6] = [
        (b"\xA9nam", Fact::Title), (b"\xA9ART", Fact::Artist), (b"\xA9alb", Fact::Album), (b"\xA9gen", Fact::Genre),
        (b"\xA9day", Fact::Year), (b"\xA9cmt", Fact::Comment),
    ];
    let mut at = start;
    while at + 8 <= end && depth < DEEPEST {
        if file.seek(SeekFrom::Start(at)).is_err() {
            return;
        }
        let Some(head) = array::<8>(file) else { return };
        let mut from = at + 8;
        let mut length = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as u64;
        if length == 1 {
            let Some(long) = array::<8>(file) else { return };
            (length, from) = (u64::from_be_bytes(long), at + 16);
        } else if length == 0 {
            length = end - at;
        }
        let Some(next) = at.checked_add(length).filter(|&next| next >= from && next <= end) else { return };
        let room = next - from;
        let kind = &[head[4], head[5], head[6], head[7]];
        match kind {
            b"moov" | b"trak" | b"udta" | b"ilst" => atoms(file, from, next, depth + 1, found),
            b"meta" => atoms(file, from + 4, next, depth + 1, found),
            b"mvhd" if room >= 32 => {
                let Some(head) = array::<32>(file) else { return };
                let long = |at: usize| u32::from_be_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]) as u64;
                let (scale, count) = if head[0] == 1 { (long(20), long(24) << 32 | long(28)) } else { (long(12), long(16)) };
                if count > 0 {
                    add_seconds(found, count, scale);
                }
            }
            b"tkhd" if (84..=96).contains(&room) => {
                let Some(track) = bytes(file, room as usize) else { return };
                let side = |from_end: usize| {
                    let at = track.len() - from_end;
                    u16::from_be_bytes([track[at], track[at + 1]])
                };
                if side(8) > 0 && side(4) > 0 {
                    add(found, Fact::Width, &side(8).to_string());
                    add(found, Fact::Height, &side(4).to_string());
                }
            }
            _ if (17..=MOST_TEXT as u64).contains(&room) => {
                let known = NAMES.iter().find(|(name, _)| *name == kind).map(|(_, fact)| *fact);
                if known.is_some() || matches!(kind, b"trkn" | b"gnre") {
                    let Some(data) = bytes(file, room as usize) else { return };
                    let value = &data[16..];
                    match (known, value) {
                        _ if &data[4..8] != b"data" => {}
                        (Some(fact), _) => add(found, fact, &plain(value)),
                        (None, [_, _, high, low, ..]) => {
                            add(found, Fact::Track, &u16::from_be_bytes([*high, *low]).to_string());
                        }
                        (None, &[high, low]) => {
                            let number = u16::from_be_bytes([high, low]) as usize;
                            add(found, Fact::Genre, number.checked_sub(1).and_then(|at| GENRES.get(at)).unwrap_or(&""));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        at = next;
    }
}

fn mp3<R: Read + Seek>(file: &mut BufReader<R>, length: u64, found: &mut Found) -> Option<()> {
    let mut start = 0;
    file.seek(SeekFrom::Start(0)).ok()?;
    let head = array::<10>(file)?;
    if head.starts_with(b"ID3") {
        let size = syncsafe(&head[6..10]);
        start = 10 + size as u64;
        let (version, is_unsynced) = (head[3], head[5] & 0x80 != 0);
        if is_unsynced && version < 4 && size <= MOST_TAG {
            let whole = without_sync_padding(&bytes(file, size as usize)?);
            let end = whole.len() as u64;
            frames(&mut BufReader::new(Cursor::new(whole)), version, head[5], end, found);
        } else if !is_unsynced || version == 4 {
            frames(file, version, head[5], start, found);
        }
        file.seek(SeekFrom::Start(start)).ok()?;
        if array::<4>(file).as_ref() == Some(b"fLaC") {
            return flac(file, start + 4, found);
        }
    }
    let has_old_tag = length >= 128 && file.seek(SeekFrom::Start(length - 128)).is_ok() && {
        let tag = array::<128>(file)?;
        let is_one = tag.starts_with(b"TAG");
        if is_one {
            let part = |from: usize, to: usize| tag[from..to].iter().take_while(|&&byte| byte != 0).map(|&byte| byte as char);
            add(found, Fact::Title, &part(3, 33).collect::<String>());
            add(found, Fact::Artist, &part(33, 63).collect::<String>());
            add(found, Fact::Album, &part(63, 93).collect::<String>());
            add(found, Fact::Year, &part(93, 97).collect::<String>());
            add(found, Fact::Comment, &part(97, 125).collect::<String>());
            if tag[125] == 0 {
                add(found, Fact::Track, &tag[126].to_string());
            }
            add(found, Fact::Genre, GENRES.get(tag[127] as usize).unwrap_or(&""));
        }
        is_one
    };
    let end = length - if has_old_tag { 128 } else { 0 };
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut sound = Vec::new();
    file.take(MOST_NOISE as u64).read_to_end(&mut sound).ok()?;
    if let Some(seconds) = sounding(&sound, end.saturating_sub(start)) {
        add(found, Fact::Duration, &seconds.to_string());
    }
    Some(())
}

fn syncsafe(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0, |sum, byte| sum << 7 | (byte & 0x7F) as u32)
}

fn without_sync_padding(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut last = 0;
    for &byte in bytes {
        if !(last == 0xFF && byte == 0) {
            out.push(byte);
        }
        last = byte;
    }
    out
}

fn frames<R: Read + Seek>(file: &mut BufReader<R>, version: u8, flags: u8, end: u64, found: &mut Found) -> Option<()> {
    const NAMES: [(&str, &str, Fact); 8] = [
        ("TIT2", "TT2", Fact::Title), ("TPE1", "TP1", Fact::Artist), ("TALB", "TAL", Fact::Album),
        ("TCON", "TCO", Fact::Genre), ("TRCK", "TRK", Fact::Track), ("TYER", "TYE", Fact::Year),
        ("TDRC", "TYE", Fact::Year), ("COMM", "COM", Fact::Comment),
    ];
    if flags & 0x40 != 0 && version > 2 {
        let size = array::<4>(file)?;
        let rest = if version == 4 { (syncsafe(&size) as i64 - 4).max(0) } else { u32::from_be_bytes(size) as i64 };
        file.seek_relative(rest).ok()?;
    }
    let head_size = if version == 2 { 6 } else { 10 };
    while file.stream_position().ok()? + head_size < end {
        let mut head = [0; 10];
        file.read_exact(&mut head[..head_size as usize]).ok()?;
        let (name, size) = match version {
            2 => (&head[..3], u32::from_be_bytes([0, head[3], head[4], head[5]])),
            3 => (&head[..4], u32::from_be_bytes([head[4], head[5], head[6], head[7]])),
            _ => (&head[..4], syncsafe(&head[4..8])),
        };
        if name[0] == 0 {
            break;
        }
        let known = NAMES.iter().find(|(long, short, _)| name == if version == 2 { short.as_bytes() } else { long.as_bytes() });
        let Some((_, _, fact)) = known.filter(|_| (2..=MOST_TEXT as u32).contains(&size)) else {
            file.seek_relative(size as i64).ok()?;
            continue;
        };
        let mut text = bytes(file, size as usize)?;
        if version == 4 && (head[9] & 2 != 0 || flags & 0x80 != 0) {
            text = without_sync_padding(&text);
        }
        if version == 4 && head[9] & 1 != 0 {
            text.drain(..text.len().min(4));
        }
        let (Some(&letters), is_comment) = (text.first(), *fact == Fact::Comment) else { continue };
        let text = lettered(text.get(if is_comment { 4 } else { 1 }..).unwrap_or_default(), letters);
        let text = text.trim_end_matches('\0');
        match fact {
            // A comment starts with a description. Programs put a name there for data of their own.
            Fact::Comment => match text.split_once('\0') {
                Some(("" | "\u{FEFF}", comment)) => add(found, *fact, comment.trim_start_matches('\u{FEFF}')),
                Some(_) => {}
                None => add(found, *fact, text),
            },
            Fact::Genre => add(found, *fact, genre(text)),
            _ => add(found, *fact, &text.replace('\0', "; ")),
        }
    }
    Some(())
}

fn lettered(text: &[u8], letters: u8) -> String {
    let wide = |text: &[u8], read: fn([u8; 2]) -> u16| {
        String::from_utf16_lossy(&text.as_chunks::<2>().0.iter().map(|&pair| read(pair)).collect::<Vec<_>>())
    };
    match (letters, text) {
        (0, _) => text.iter().map(|&byte| byte as char).collect(),
        (1, [0xFE, 0xFF, rest @ ..]) => wide(rest, u16::from_be_bytes),
        (1, [0xFF, 0xFE, rest @ ..]) | (1, rest) => wide(rest, u16::from_le_bytes),
        (2, _) => wide(text, u16::from_be_bytes),
        _ => String::from_utf8_lossy(text).into_owned(),
    }
}

fn sounding(sound: &[u8], size: u64) -> Option<u64> {
    const RATES: [[u32; 15]; 5] = [
        [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448],
        [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384],
        [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320],
        [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256],
        [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
    ];
    struct Head {
        rate: u32,
        samples: u32,
        per_second: u32,
        size: usize,
        is_old: bool,
        is_mono: bool,
    }
    let head = |at: usize| {
        let bytes = sound.get(at..at + 4)?;
        let (version, layer) = (bytes[1] >> 3 & 3, 4 - (bytes[1] >> 1 & 3) as usize);
        if bytes[0] != 0xFF || bytes[1] & 0xE0 != 0xE0 || version == 1 || layer == 4 {
            return None;
        }
        let is_old = version != 3;
        let table = if is_old { [3, 4, 4][layer - 1] } else { layer - 1 };
        let rate = *RATES[table].get((bytes[2] >> 4) as usize).filter(|&&rate| rate > 0)?;
        let per_second = *[44_100, 48_000, 32_000].get((bytes[2] >> 2 & 3) as usize)? >> [2, 0, 1, 0][version as usize];
        let samples = match (layer, is_old) {
            (1, _) => 384,
            (3, true) => 576,
            _ => 1152,
        };
        let padding = (bytes[2] >> 1 & 1) as u32 * if layer == 1 { 4 } else { 1 };
        let size = (samples / 8 * rate * 1000 / per_second + padding) as usize;
        Some(Head { rate, samples, per_second, size, is_old, is_mono: bytes[3] >> 6 == 3 })
    };
    let (at, first) = (0..sound.len().saturating_sub(4))
        .filter_map(|at| head(at).map(|first| (at, first)))
        .find(|(at, first)| at + first.size + 4 > sound.len() || head(at + first.size).is_some())?;
    let count = |at: usize| Some(u32::from_be_bytes(*sound.get(at..)?.first_chunk::<4>()?));
    let extra = at + match (first.is_old, first.is_mono) {
        (false, false) => 36,
        (false, true) | (true, false) => 21,
        (true, true) => 13,
    };
    let frames = match sound.get(extra..extra + 4) {
        Some(b"Xing" | b"Info") if count(extra + 4)? & 1 != 0 => count(extra + 8),
        _ if sound.get(at + 36..at + 40) == Some(b"VBRI") => count(at + 50),
        _ => None,
    };
    Some(match frames.filter(|&frames| frames > 0) {
        Some(frames) => frames as u64 * first.samples as u64 / first.per_second as u64,
        None => size.saturating_sub(at as u64) * 8 / (first.rate as u64 * 1000),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(bytes: &[u8]) -> Option<Vec<(Fact, String)>> {
        let mut found = read(&mut Cursor::new(bytes), bytes.len() as u64)?;
        found.sort_by_key(|(fact, _)| *fact as usize);
        Some(found)
    }

    fn expected(facts: &[(Fact, &str)]) -> Option<Vec<(Fact, String)>> {
        Some(facts.iter().map(|(fact, value)| (*fact, value.to_string())).collect())
    }

    fn frame(name: &str, text: &[u8]) -> Vec<u8> {
        [name.as_bytes(), &(text.len() as u32).to_be_bytes(), &[0, 0], text].concat()
    }

    fn wide(text: &str) -> Vec<u8> {
        [0xFF, 0xFE].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect()
    }

    fn sound(frames: usize) -> Vec<u8> {
        let mut frame = vec![0; 417];
        frame[..4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        frame.repeat(frames)
    }

    #[test]
    fn songs_with_new_and_old_tags() {
        let comment = [b"\x01eng".as_slice(), &wide("\0"), &wide("from vinyl")].concat();
        let about = [b"\0engiTunNORM\0".as_slice(), b"0000"].concat();
        let frames = [
            frame("TIT2", &[&[1], wide("Jóga").as_slice()].concat()),
            frame("APIC", &[7; 3000]),
            frame("TPE1", b"\0Bj\xF6rk"),
            frame("TRCK", b"\x0003/10"),
            frame("TCON", b"\0(101)"),
            frame("COMM", &about),
            frame("COMM", &comment),
        ]
        .concat();
        let size = frames.len() as u32 + 100;
        let seven = [size >> 21, size >> 14 & 127, size >> 7 & 127, size & 127].map(|part| part as u8);
        let song = [b"ID3\x03\0\0".as_slice(), &seven, &frames, &[0; 100], &sound(1000)].concat();
        let facts = [
            (Fact::Duration, "26"), (Fact::Title, "Jóga"), (Fact::Artist, "Björk"), (Fact::Genre, "Speech"),
            (Fact::Track, "3"), (Fact::Comment, "from vinyl"),
        ];
        assert_eq!(said(&song), expected(&facts));

        let mut old = [0; 128];
        old[..7].copy_from_slice(b"TAGHunt");
        old[93..97].copy_from_slice(b"1997");
        (old[126], old[127]) = (9, 12);
        let song = [sound(100).as_slice(), &old].concat();
        let facts =
            [(Fact::Duration, "2"), (Fact::Title, "Hunt"), (Fact::Genre, "Other"), (Fact::Track, "9"), (Fact::Year, "1997")];
        assert_eq!(said(&song), expected(&facts));

        // With a variable bit rate, the first frame holds the number of frames.
        let mut song = sound(100);
        song[36..40].copy_from_slice(b"Xing");
        (song[43], song[46]) = (1, 100);
        assert_eq!(said(&song), expected(&[(Fact::Duration, "668")]));
    }

    #[test]
    fn songs_without_loss() {
        let mut stream = [0; 34];
        stream[10..18].copy_from_slice(&(44_100u64 << 44 | (44_100 * 61)).to_be_bytes());
        let entry = |text: &str| [&(text.len() as u32).to_le_bytes(), text.as_bytes()].concat();
        let lines = [entry("maker"), vec![2, 0, 0, 0], entry("title=One"), entry("ARTIST=A"), entry("Artist=B")].concat();
        let song = [b"fLaC\0\0\0\x22".as_slice(), &stream, &[0x84, 0, 0, lines.len() as u8], &lines].concat();
        assert_eq!(said(&song), expected(&[(Fact::Duration, "61"), (Fact::Title, "One"), (Fact::Artist, "A; B")]));

        let list = b"INFOINAM\x03\0\0\0Two\0IPRD\x04\0\0\0Disk";
        let mut format = [0; 16];
        format[8..12].copy_from_slice(&1000u32.to_le_bytes());
        let song = [
            b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0".as_slice(),
            &format,
            &[b"LIST".as_slice(), &(list.len() as u32).to_le_bytes(), list].concat(),
            b"data\x88\x13\0\0",
        ]
        .concat();
        assert_eq!(said(&song), expected(&[(Fact::Duration, "5"), (Fact::Title, "Two"), (Fact::Album, "Disk")]));
    }

    #[test]
    fn songs_in_pages() {
        let page = |count: u64, sizes: &[u8], inside: &[u8]| {
            [b"OggS\0\0".as_slice(), &count.to_le_bytes(), &[0; 12], &[sizes.len() as u8], sizes, inside].concat()
        };
        let entry = |text: &str| [&(text.len() as u32).to_le_bytes(), text.as_bytes()].concat();
        let long = "x".repeat(300);
        let lines = [entry("maker"), vec![2, 0, 0, 0], entry(&format!("junk={long}")), entry("title=Far")].concat();
        let song = |first: &[u8], second: &[u8], count: u64| {
            let second = [second, &lines].concat();
            let (some, rest) = second.split_at(255);
            let pages = [
                page(0, &[first.len() as u8], first),
                page(0, &[255], some),
                page(0, &[rest.len() as u8], rest),
                page(count, &[3], b"end"),
            ];
            pages.concat()
        };
        let facts = expected(&[(Fact::Duration, "90"), (Fact::Title, "Far")]);
        let vorbis = b"\x01vorbis\0\0\0\0\x02\x44\xAC\0\0";
        assert_eq!(said(&song(vorbis, b"\x03vorbis", 44_100 * 90)), facts);
        assert_eq!(said(&song(b"OpusHead\x01\x02\x38\x01\0\0", b"OpusTags", 48_000 * 90 + 312)), facts);
        assert_eq!(said(&page(0, &[3], b"abc")), None);
    }

    #[test]
    fn films() {
        let atom = |kind: &[u8], inside: &[u8]| [&(inside.len() as u32 + 8).to_be_bytes(), kind, inside].concat();
        let (mut head, mut track) = ([0; 100], [0; 84]);
        (head[14], head[15], head[18], head[19]) = (3, 0xE8, 0x27, 0x10);
        track[76..78].copy_from_slice(&1920u16.to_be_bytes());
        track[80..82].copy_from_slice(&1080u16.to_be_bytes());
        let data = |value: &[u8]| atom(b"data", &[&[0, 0, 0, 1, 0, 0, 0, 0], value].concat());
        let list = [atom(b"\xA9nam", &data("Größe".as_bytes())), atom(b"trkn", &data(&[0, 0, 0, 7, 0, 9, 0, 0]))].concat();
        let meta = atom(b"meta", &[&[0; 4], atom(b"ilst", &list).as_slice()].concat());
        let inside = [atom(b"mvhd", &head), atom(b"trak", &atom(b"tkhd", &track)), atom(b"udta", &meta)].concat();
        let film = [atom(b"ftyp", b"isom"), atom(b"mdat", &[1; 50]), atom(b"moov", &inside)].concat();
        let facts = [
            (Fact::Width, "1920"), (Fact::Height, "1080"), (Fact::Duration, "10"), (Fact::Title, "Größe"), (Fact::Track, "7"),
        ];
        assert_eq!(said(&film), expected(&facts));
        assert_eq!(said(&film[..film.len() - 200]), None);
    }

    #[test]
    fn damaged_files_do_no_harm() {
        let mut seed = 7u64;
        let heads: [&[u8]; 6] = [b"ID3\x03\0\0\0\0\x7F\x7FTIT2", b"ID3\x04\x80\x40\0\0\x7F\x7F", b"fLaC\0\0\0\x22", b"\0\0\0\x0Cftypisom", b"RIFF\0\0\0\0WAVE", b"OggS\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x02\x01\x10"];
        for round in 0..5_000 {
            let mut bytes = heads[round % heads.len()].to_vec();
            for _ in 0..round % 700 {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let words: [&[u8]; 6] = [&[(seed >> 40) as u8], &[0, 0, 0, 16], b"moov", b"trak", b"LIST", &[0xFF, 0xFB, 0x90, 0]];
                bytes.extend(words[(seed >> 50) as usize % 24 % 6]);
            }
            let _ = said(&bytes);
        }
    }
}
