use flate2::Crc;
use flate2::read::DeflateDecoder;
use std::io::{Read, Write};
use trawl::bytes::{u16_at, u32_at};

const STYLES: &[u8] = b"word/styles.xml";
const MARK: &str = "<w:noProof/>";
const LIMIT: u64 = 64 << 20;
const DEFLATED: u16 = 8;
const SIZES_LATER: u16 = 8;

struct Tag {
    start: usize,
    end: usize,
    is_empty: bool,
}

fn tag(text: &str, name: &str, from: usize, to: usize) -> Option<Tag> {
    let opening = format!("<w:{name}");
    let is_whole = |&at: &usize| text[at + opening.len()..].starts_with(|next: char| next.is_whitespace() || "/>".contains(next));
    let start = text[from..to].match_indices(&opening).map(|(at, _)| from + at).find(is_whole)?;
    let end = start + text[start..to].find('>')? + 1;
    Some(Tag { start, end, is_empty: text[..end].ends_with("/>") })
}

fn marked(styles: &str) -> Option<String> {
    let mut outer = tag(styles, "styles", 0, styles.len()).filter(|tag| !tag.is_empty)?;
    let mut end = styles.len();
    let names = ["docDefaults", "rPrDefault", "rPr"];
    let put = |from: usize, to: usize, addition: &str| Some([&styles[..from], addition, &styles[to..]].concat());
    for (depth, name) in names.iter().enumerate() {
        let missing = || names[depth..].iter().rev().fold(MARK.to_string(), |inner, name| format!("<w:{name}>{inner}</w:{name}>"));
        match tag(styles, name, outer.end, end) {
            None => return put(outer.end, outer.end, &missing()),
            Some(tag) if tag.is_empty => return put(tag.start, tag.end, &missing()),
            Some(tag) => outer = tag,
        }
        end = outer.end + styles[outer.end..end].find(&format!("</w:{name}>"))?;
    }
    let fonts = tag(styles, "rFonts", outer.end, end);
    let at = match fonts {
        None => outer.end,
        Some(fonts) if fonts.is_empty => fonts.end,
        Some(fonts) => fonts.end + styles[fonts.end..end].find("</w:rFonts>")? + "</w:rFonts>".len(),
    };
    put(at, at, MARK)
}

pub fn copy(document: &[u8], out: &mut impl Write) -> Option<()> {
    let last = document.len().checked_sub(22)?;
    let end = (last.saturating_sub(0xffff)..=last).rev().find(|&at| document[at..].starts_with(b"PK\x05\x06"))?;
    let count = u16_at(document, end + 10)?;
    let mut at = u32_at(document, end + 16)? as usize;
    let (mut written, mut directory, mut is_marked) = (0usize, Vec::new(), false);
    for _ in 0..count {
        let mut entry = document.get(at..at.checked_add(46)?)?.to_vec();
        if !entry.starts_with(b"PK\x01\x02") {
            return None;
        }
        let lengths = [u16_at(&entry, 28)?, u16_at(&entry, 30)?, u16_at(&entry, 32)?].map(usize::from);
        let name = document.get(at + 46..at + 46 + lengths[0])?;
        at += 46 + lengths.iter().sum::<usize>();
        let start = u32_at(&entry, 42)? as usize;
        let skip = 30 + u16_at(document, start.checked_add(26)?)? as usize + u16_at(document, start + 28)? as usize;
        let data = document.get(start + skip..(start + skip).checked_add(u32_at(&entry, 20)? as usize)?)?;
        let mut fresh = None;
        if name.starts_with(b"word/styles") && name.ends_with(b".xml") {
            let mut styles = String::new();
            match u16_at(&entry, 10)? {
                0 => styles.push_str(str::from_utf8(data).ok()?),
                DEFLATED => drop(DeflateDecoder::new(data).take(LIMIT + 1).read_to_string(&mut styles).ok()?),
                _ => return None,
            }
            let is_main = name == STYLES;
            let styles = Some(styles).filter(|styles| styles.len() as u64 <= LIMIT).and_then(|styles| marked(&styles));
            if styles.is_none() && is_main {
                return None;
            }
            fresh = styles.map(String::into_bytes);
        }
        if let Some(styles) = &fresh {
            let mut sum = Crc::new();
            sum.update(styles);
            let size = u32::try_from(styles.len()).ok()?;
            entry[10..12].fill(0);
            for (at, value) in [(16, sum.sum()), (20, size), (24, size)] {
                entry[at..at + 4].copy_from_slice(&value.to_le_bytes());
            }
            is_marked = true;
        }
        let data = fresh.as_deref().unwrap_or(data);
        let flags = u16_at(&entry, 8)? & !SIZES_LATER;
        entry[8..10].copy_from_slice(&flags.to_le_bytes());
        entry[30..34].fill(0);
        entry[42..46].copy_from_slice(&u32::try_from(written).ok()?.to_le_bytes());
        let head = [b"PK\x03\x04", &entry[6..30], &[0, 0], name].concat();
        out.write_all(&head).and_then(|()| out.write_all(data)).ok()?;
        written += head.len() + data.len();
        directory.extend_from_slice(&entry);
        directory.extend_from_slice(name);
    }
    let sizes = [directory.len(), written].map(|size| (size as u32).to_le_bytes());
    let count = count.to_le_bytes();
    let tail = [b"PK\x05\x06", &[0; 4][..], &count, &count, &sizes[0], &sizes[1], &[0, 0]].concat();
    u32::try_from(written + directory.len()).ok()?;
    out.write_all(&directory).and_then(|()| out.write_all(&tail)).ok()?;
    is_marked.then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::DeflateEncoder};

    #[test]
    fn marks_what_all_text_starts_out_with() {
        let is = |styles: &str, expected: &str| assert_eq!(marked(styles).as_deref(), Some(expected));
        let all = |inner: &str| format!("<w:styles x=\"1\">{inner}<w:style><w:rPr><w:rFonts/></w:rPr></w:style></w:styles>");
        let defaults = |inner: &str| all(&format!("<w:docDefaults><w:rPrDefault>{inner}</w:rPrDefault><w:pPrDefault/></w:docDefaults>"));
        for (before, after) in [
            ("<w:rPr/>", "<w:rPr><w:noProof/></w:rPr>"),
            ("", "<w:rPr><w:noProof/></w:rPr>"),
            ("<w:rPr><w:lang/></w:rPr>", "<w:rPr><w:noProof/><w:lang/></w:rPr>"),
            ("\n <w:rPr>\n <w:rFonts a=\"A\"/><w:sz/></w:rPr>", "\n <w:rPr>\n <w:rFonts a=\"A\"/><w:noProof/><w:sz/></w:rPr>"),
            ("<w:rPr><w:rFonts a=\"A\"></w:rFonts><w:sz/></w:rPr>", "<w:rPr><w:rFonts a=\"A\"></w:rFonts><w:noProof/><w:sz/></w:rPr>"),
        ] {
            is(&defaults(before), &defaults(after));
        }
        let whole = "<w:docDefaults><w:rPrDefault><w:rPr><w:noProof/></w:rPr></w:rPrDefault></w:docDefaults>";
        is(&all(""), &all(whole));
        is(&all("<w:docDefaults/>"), &all(whole));
        is(&all("<w:docDefaults><w:rPrDefault /></w:docDefaults>"), &all(whole));
        assert_eq!(marked("<w:styles/>"), None);
        assert_eq!(marked("<styles></styles>"), None);
    }

    fn archive(files: &[(&[u8], &str)]) -> Vec<u8> {
        let (mut out, mut directory) = (Vec::new(), Vec::new());
        for (name, text) in files {
            let mut packer = DeflateEncoder::new(Vec::new(), Compression::default());
            packer.write_all(text.as_bytes()).unwrap();
            let data = packer.finish().unwrap();
            let mut entry = vec![0u8; 46];
            entry[..4].copy_from_slice(b"PK\x01\x02");
            entry[10] = DEFLATED as u8;
            entry[20..24].copy_from_slice(&(data.len() as u32).to_le_bytes());
            entry[28] = name.len() as u8;
            entry[42..46].copy_from_slice(&(out.len() as u32).to_le_bytes());
            directory.extend([&entry, *name].concat());
            out.extend([b"PK\x03\x04", &entry[6..30], &[0, 0], name, &data].concat());
        }
        let (size, start) = (directory.len() as u32, out.len() as u32);
        let count = [files.len() as u8, 0];
        out.extend(directory);
        out.extend([b"PK\x05\x06", &[0; 4][..], &count, &count, &size.to_le_bytes(), &start.to_le_bytes(), &[0, 0]].concat());
        out
    }

    #[test]
    fn copies_everything_else_as_it_is() {
        let styles = "<w:styles><w:style/></w:styles>";
        let document = archive(&[(b"a.xml", "first"), (STYLES, styles), (b"b.xml", "last")]);
        let mut copied = Vec::new();
        copy(&document, &mut copied).unwrap();
        let holds = |text: &[u8]| copied.windows(text.len()).any(|part| part == text);
        assert!(holds(marked(styles).unwrap().as_bytes()));
        let packed = |text: &str| {
            let mut packer = DeflateEncoder::new(Vec::new(), Compression::default());
            packer.write_all(text.as_bytes()).unwrap();
            packer.finish().unwrap()
        };
        assert!(holds(&packed("first")) && holds(&packed("last")));

        let mut nothing = Vec::new();
        assert!(copy(&archive(&[(b"a.xml", "first")]), &mut nothing).is_none());
        for length in 0..document.len() {
            assert!(copy(&document[..length], &mut nothing).is_none());
        }
        for at in 0..document.len() {
            let mut damaged = document.clone();
            damaged[at] ^= 0xff;
            let _ = copy(&damaged, &mut nothing);
        }
    }
}
