const FEWEST_BITS: usize = 512;
const MOST_BITS: usize = 1 << 19;
const LIKE_ASCII: [&str; 2] = ["\u{212A}", "\u{17F}"];

pub struct Trace(Box<[u64]>);

const SHORT: usize = 3;
const LONG: usize = 5;

fn piece<const LENGTH: usize>(bytes: u64) -> usize {
    let piece = (bytes & ((1 << (LENGTH * 8)) - 1)) + LENGTH as u64;
    (piece.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as usize
}

fn joined(bytes: u64, next: &u8) -> u64 {
    bytes << 8 | next.to_ascii_lowercase() as u64
}

impl Trace {
    fn has(&self, piece: usize) -> bool {
        let at = piece & (self.0.len() * 64 - 1);
        self.0[at / 64] >> (at % 64) & 1 != 0
    }

    pub fn of(text: &[u8]) -> Option<Trace> {
        if LIKE_ASCII.iter().any(|letter| memchr::memmem::find(text, letter.as_bytes()).is_some()) {
            return None;
        }
        let bits = (text.len() * 2).next_power_of_two().clamp(FEWEST_BITS, MOST_BITS);
        let mut words = vec![0u64; bits / 64];
        let mut set = |piece: usize| words[(piece & (bits - 1)) / 64] |= 1 << (piece % 64);
        let mut last = 0;
        for byte in text {
            last = joined(last, byte);
            set(piece::<SHORT>(last));
            set(piece::<LONG>(last));
        }
        while words.len() * 64 > FEWEST_BITS
            && words.iter().map(|word| word.count_ones() as usize).sum::<usize>() * 12 < words.len() * 64
        {
            let upper = words.split_off(words.len() / 2);
            words.iter_mut().zip(upper).for_each(|(word, other)| *word |= other);
        }
        Some(Trace(words.into()))
    }

    pub fn bytes(&self) -> usize {
        self.0.len() * 8
    }

    pub fn rules_out(&self, word: &str) -> bool {
        fn lacks<const LENGTH: usize>(trace: &Trace, word: &str) -> bool {
            let mut plain = word.as_bytes().windows(LENGTH).filter(|bytes| bytes.is_ascii());
            plain.any(|bytes| !trace.has(piece::<LENGTH>(bytes.iter().fold(0, joined))))
        }
        lacks::<SHORT>(self, word) || lacks::<LONG>(self, word)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trace_never_rules_out_what_is_there() {
        let text = "Das Größte an Trawl: it finds NetService, and häufig much more. ".repeat(40);
        let trace = Trace::of(text.as_bytes()).unwrap();
        for word in ["trawl", "NETSERVICE", "größte", "häufig much", "fi", "an trawl: it"] {
            assert!(!trace.rules_out(word), "{word}");
        }
        for word in ["trawler", "networkservice", "nothing", "it lost"] {
            assert!(trace.rules_out(word), "{word}");
        }
        assert!(trace.0.len() * 64 < text.len());
        assert!(Trace::of("300 \u{212A}elvin".as_bytes()).is_none());
        assert!(!Trace::of(b"").unwrap().rules_out("a") && Trace::of(b"").unwrap().rules_out("abc"));
    }
}
