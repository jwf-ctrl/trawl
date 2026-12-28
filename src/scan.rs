#[inline]
pub fn find(text: &[u8], from: usize, to: usize, needle: &[u8]) -> Option<usize> {
    let length = to - from;
    if needle.len() > length {
        return None;
    }
    #[cfg(target_arch = "x86_64")]
    if to + needle.len() + 16 <= text.len() {
        return unsafe { find_wide(text, from, length, needle) };
    }
    text[from..to].windows(needle.len()).position(|window| window.eq_ignore_ascii_case(needle))
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn find_wide(text: &[u8], from: usize, length: usize, needle: &[u8]) -> Option<usize> {
    use std::arch::x86_64::*;
    let last = needle.len() - 1;
    let places = length - last;
    let mut at = 0;
    unsafe {
        let start = text.as_ptr().add(from);
        let (first_byte, last_byte) = (_mm_set1_epi8(needle[0] as i8), _mm_set1_epi8(needle[last] as i8));
        let lower = |bytes: __m128i| {
            let moved = _mm_add_epi8(bytes, _mm_set1_epi8((128 - b'A') as i8));
            let capital = _mm_cmplt_epi8(moved, _mm_set1_epi8(-128 + 26));
            _mm_or_si128(bytes, _mm_and_si128(capital, _mm_set1_epi8(0x20)))
        };
        while at < places {
            let heads = _mm_cmpeq_epi8(lower(_mm_loadu_si128(start.add(at).cast())), first_byte);
            let tails = _mm_cmpeq_epi8(lower(_mm_loadu_si128(start.add(at + last).cast())), last_byte);
            let mut hits = _mm_movemask_epi8(_mm_and_si128(heads, tails)) as u32;
            if places - at < 16 {
                hits &= (1 << (places - at)) - 1;
            }
            while hits != 0 {
                let place = at + hits.trailing_zeros() as usize;
                if text[from + place..from + place + needle.len()].eq_ignore_ascii_case(needle) {
                    return Some(place);
                }
                hits &= hits - 1;
            }
            at += 16;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::find;

    #[test]
    fn finds_what_a_plain_search_finds() {
        let text = b"Report_2026-FINAL.PDF[index]@Zz.\xC3\x84`{|}~the quick BROWN fox jumps over 0123456789 the lazy DOG reports";
        for from in 0..text.len() {
            for to in from..text.len() {
                let lower = text[from..to].to_ascii_lowercase();
                for needle in [&b"r"[..], b"re", b"report", b".pdf", b"the", b"`", b"[", b"@z", b"dog", b"0123456789 the lazy dog"] {
                    let plain = lower.windows(needle.len()).position(|window| window == needle);
                    assert_eq!(find(text, from, to, needle), plain, "{from}..{to} {:?}", std::str::from_utf8(needle));
                }
            }
        }
    }
}
