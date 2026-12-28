use std::ops::Range;
use unicode_normalization::char::decompose_canonical;

fn is_mark(c: char) -> bool {
    ('\u{300}'..='\u{36F}').contains(&c)
}

fn is_hangul(c: char) -> bool {
    ('\u{AC00}'..='\u{D7A3}').contains(&c)
}

fn push(out: &mut Vec<u8>, c: char) {
    out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
}

pub fn fold_into(text: &str, out: &mut Vec<u8>) {
    if text.is_ascii() {
        let from = out.len();
        out.extend_from_slice(text.as_bytes());
        out[from..].make_ascii_lowercase();
        return;
    }
    for c in text.chars() {
        if c.is_ascii() {
            out.push(c.to_ascii_lowercase() as u8);
        } else if is_hangul(c) {
            push(out, c);
        } else {
            decompose_canonical(c, |part| {
                if !is_mark(part) {
                    part.to_lowercase().filter(|&lower| !is_mark(lower)).for_each(|lower| push(out, lower));
                }
            });
        }
    }
}

pub fn fold(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    fold_into(text, &mut out);
    out
}

pub fn spans(name: &str, words: &[String]) -> Vec<Range<usize>> {
    let (mut folded, mut origins) = (Vec::new(), Vec::<Range<usize>>::new());
    for (at, c) in name.char_indices() {
        let end = at + c.len_utf8();
        fold_into(c.encode_utf8(&mut [0; 4]), &mut folded);
        if origins.len() == folded.len()
            && let Some(letter) = origins.last_mut()
        {
            letter.end = end;
        }
        origins.resize(folded.len(), at..end);
    }
    let mut found: Vec<Range<usize>> = Vec::new();
    for word in words.iter().filter(|word| !word.is_empty()) {
        let places = memchr::memmem::find_iter(&folded, word.as_bytes());
        found.extend(places.map(|at| origins[at].start..origins[at + word.len() - 1].end));
    }
    found.sort_by_key(|span| (span.start, span.end));
    found.dedup_by(|next, last| {
        let joined = next.start <= last.end;
        if joined {
            last.end = last.end.max(next.end);
        }
        joined
    });
    found
}

pub fn collate_into(folded: &[u8], out: &mut Vec<u8>) {
    let (mut at, mut runs, mut padded) = (0, 0usize, false);
    while at < folded.len() {
        if !folded[at].is_ascii_digit() {
            out.push(folded[at]);
            at += 1;
            continue;
        }
        let run = digits(&folded[at..]);
        out.push(b'0');
        out.push(run.value.len().min(255) as u8);
        out.extend_from_slice(run.value);
        padded |= run.padding > 0;
        runs += 1;
        at += run.length;
    }
    if !padded {
        return;
    }
    out.push(0);
    at = 0;
    while runs > 0 {
        if folded[at].is_ascii_digit() {
            let run = digits(&folded[at..]);
            out.push(run.padding.min(255) as u8);
            at += run.length;
            runs -= 1;
        } else {
            at += 1;
        }
    }
}

struct Digits<'a> {
    value: &'a [u8],
    padding: usize,
    length: usize,
}

fn digits(text: &[u8]) -> Digits<'_> {
    let length = text.iter().position(|b| !b.is_ascii_digit()).unwrap_or(text.len());
    let zeros = text[..length].iter().take_while(|&&b| b == b'0').count();
    Digits { value: &text[zeros..length], padding: zeros - (zeros == length) as usize, length }
}

pub fn collate(folded: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(folded.len() + 8);
    collate_into(folded, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_point_into_the_name_as_it_is_written() {
        let words = |list: &[&str]| list.iter().map(|word| word.to_string()).collect::<Vec<_>>();
        let marked = |name: &str, list: &[&str]| -> Vec<String> {
            spans(name, &words(list)).into_iter().map(|span| name[span].to_string()).collect()
        };
        assert_eq!(marked("Übersicht ÜBER.txt", &["uber"]), ["Über", "ÜBER"]);
        assert_eq!(marked("Report final report", &["port", "report", "al"]), ["Report", "al", "report"]);
        assert_eq!(marked("e\u{301}te\u{301}", &["te"]), ["te\u{301}"]);
        assert!(marked("abc", &["", "x"]).is_empty());
    }

    #[test]
    fn natural_order() {
        let names = ["a", "a0", "a00", "a1", "a01", "a1b", "a01b", "a2", "a10", "a10.txt", "ab", "b"];
        let keys: Vec<Vec<u8>> = names.iter().map(|name| collate(name.as_bytes())).collect();
        assert!(keys.is_sorted_by(|a, b| a < b), "{keys:?}");
    }

    #[test]
    fn folding_drops_case_and_accents() {
        assert_eq!(fold("ÜBER Straße É"), "uber straße e".as_bytes());
        assert_eq!(fold("İX"), b"ix");
        assert_eq!(fold("한글"), "한글".as_bytes());
    }
}
