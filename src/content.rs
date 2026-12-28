use crate::document;
use crate::facts::{self, Fact, Facts};
use crate::memory::{Memory, Stamp};
use crate::protocol::Row;
use crate::query::{Content, Range, Sought, Words};
use crate::trace::Trace;
use memchr::memchr;
use regex::bytes::{Regex, RegexBuilder};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

const MAX_BYTES: u64 = 64 << 20;
const SAMPLE: usize = 8192;
const SHOWN_LINES: usize = 3;
const SHOWN_CHARS: usize = 160;
const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
pub const CLOUD_OR_OFFLINE: u32 = 0x1000 | 0x0004_0000 | 0x0040_0000;

struct Test {
    regex: Regex,
    negated: bool,
    word: Option<String>,
}

enum Wanted {
    Text(Fact, Regex),
    Number(Fact, Range),
    Measures(Range, Range),
    Shape(Ordering),
}

impl Wanted {
    fn is_met(&self, facts: &Facts) -> bool {
        let holds = |fact, range: &Range| facts.number(fact).is_some_and(|number| range.holds(number));
        match self {
            Wanted::Text(fact, regex) => facts.text(*fact).is_some_and(|text| regex.is_match(text.as_bytes())),
            Wanted::Number(fact, range) => holds(*fact, range),
            Wanted::Measures(width, height) => holds(Fact::Width, width) && holds(Fact::Height, height),
            Wanted::Shape(shape) => {
                let size = facts.number(Fact::Width).zip(facts.number(Fact::Height));
                size.is_some_and(|(width, height)| width.cmp(&height) == *shape)
            }
        }
    }
}

pub(crate) struct Tests {
    words: Vec<Test>,
    facts: Vec<(Wanted, bool)>,
}

static TRACES: Memory<Option<Trace>> = Memory::new(64 << 20);

pub fn next_round() {
    TRACES.next_round();
    facts::next_round();
}

pub fn forget() {
    TRACES.forget();
    facts::forget();
}

pub type Lines = Vec<(usize, String)>;

thread_local! {
    static BUFFER: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

impl Tests {
    pub fn new(conditions: &[Content]) -> Result<Tests, String> {
        let build = |words: &Words| {
            let pattern = if words.regex { words.text.clone() } else { regex::escape(&words.text) };
            let built = RegexBuilder::new(&pattern).case_insensitive(!words.sensitive).multi_line(true).build();
            built.map_err(|error| format!("content: {error}"))
        };
        let mut tests = Tests { words: Vec::new(), facts: Vec::new() };
        for Content { sought, negated } in conditions {
            let wanted = match sought {
                Sought::Text(words) => {
                    let word = (!words.regex).then(|| words.text.clone());
                    tests.words.push(Test { regex: build(words)?, negated: *negated, word });
                    continue;
                }
                Sought::Fact(fact, words) => Wanted::Text(*fact, build(words)?),
                Sought::Number(fact, range) => Wanted::Number(*fact, *range),
                Sought::Measures(width, height) => Wanted::Measures(*width, *height),
                Sought::Shape(shape) => Wanted::Shape(*shape),
            };
            tests.facts.push((wanted, *negated));
        }
        Ok(tests)
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty() && self.facts.is_empty()
    }

    pub fn check(&self, row: &Row) -> Option<Lines> {
        if row.dir {
            return None;
        }
        let mut lines = Lines::new();
        if !self.facts.is_empty() {
            let facts = Facts::of(row)?;
            if !self.facts.iter().all(|(wanted, negated)| wanted.is_met(&facts) != *negated) {
                return None;
            }
            lines.push((0, facts.summary()));
        }
        if !self.words.is_empty() {
            lines.extend(self.look_into(row)?);
        }
        Some(lines)
    }

    fn look_into(&self, row: &Row) -> Option<Lines> {
        if row.size > MAX_BYTES {
            return None;
        }
        if let Some(verdict) = TRACES.recall(row, |trace| self.judge(trace.as_ref())) {
            return verdict;
        }
        BUFFER.with_borrow_mut(|buffer| {
            buffer.clear();
            let mut file = OpenOptions::new().read(true).custom_flags(FILE_FLAG_SEQUENTIAL_SCAN).open(&row.path).ok()?;
            let metadata = file.metadata().ok()?;
            if metadata.file_attributes() & CLOUD_OR_OFFLINE != 0 || metadata.len() > MAX_BYTES {
                return None;
            }
            let stamp = Stamp::of(row, &metadata);
            if document::is_one(&row.path)
                && let Some(text) = document::text(&row.path)
            {
                return self.read(stamp, text.as_bytes());
            }
            buffer.reserve(metadata.len() as usize + 1);
            (&mut file).take(SAMPLE as u64).read_to_end(buffer).ok()?;
            let is_wide = buffer.starts_with(&[0xFF, 0xFE]) || buffer.starts_with(&[0xFE, 0xFF]);
            if !is_wide && memchr(0, buffer).is_some() {
                if let Some(stamp) = stamp {
                    TRACES.keep(stamp, None, 0);
                }
                return None;
            }
            file.read_to_end(buffer).ok()?;
            if is_wide { self.read(stamp, widened(buffer).as_bytes()) } else { self.read(stamp, buffer) }
        })
    }

    fn judge(&self, trace: Option<&Trace>) -> Option<Option<Lines>> {
        let Some(trace) = trace else { return Some(None) };
        let is_absent = |test: &Test| test.word.as_ref().is_some_and(|word| trace.rules_out(word));
        if self.words.iter().any(|test| !test.negated && is_absent(test)) {
            return Some(None);
        }
        self.words.iter().all(|test| test.negated && is_absent(test)).then(|| Some(Lines::new()))
    }

    fn read(&self, stamp: Option<Stamp>, text: &[u8]) -> Option<Lines> {
        if let Some(stamp) = stamp
            && let Some(trace) = Trace::of(text)
        {
            let bytes = trace.bytes();
            TRACES.keep(stamp, Some(trace), bytes);
        }
        self.lines(text)
    }

    fn lines(&self, text: &[u8]) -> Option<Lines> {
        if !self.words.iter().all(|test| test.regex.is_match(text) != test.negated) {
            return None;
        }
        let mut starts: Vec<usize> = self
            .words
            .iter()
            .filter(|test| !test.negated)
            .flat_map(|Test { regex, .. }| {
                let mut from = 0;
                std::iter::from_fn(move || {
                    let found = regex.find_at(text, from)?;
                    from = memchr(b'\n', &text[found.end()..]).map_or(text.len(), |at| found.end() + at + 1);
                    Some(memchr::memrchr(b'\n', &text[..found.start()]).map_or(0, |at| at + 1))
                })
                .take(SHOWN_LINES)
            })
            .collect();
        starts.sort_unstable();
        starts.dedup();
        starts.truncate(SHOWN_LINES);
        let (mut number, mut counted) = (1, 0);
        let shown = starts.into_iter().map(|start| {
            number += memchr::memchr_iter(b'\n', &text[counted..start]).count();
            counted = start;
            let end = memchr(b'\n', &text[start..]).map_or(text.len(), |at| start + at);
            let line = String::from_utf8_lossy(&text[start..end.min(start + SHOWN_CHARS * 8)]);
            let line = line.trim();
            let cut: String = line.chars().take(SHOWN_CHARS).collect();
            (number, if cut.len() < line.len() { format!("{cut}…") } else { cut })
        });
        Some(shown.collect())
    }
}

fn widened(bytes: &[u8]) -> String {
    let is_little = bytes[0] == 0xFF;
    let units: Vec<u16> = bytes[2..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| if is_little { u16::from_le_bytes(pair) } else { u16::from_be_bytes(pair) })
        .collect();
    String::from_utf16_lossy(&units)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(conditions: &str, text: &str) -> Option<Lines> {
        let query = crate::query::Query::parse(conditions).unwrap();
        Tests::new(&query.content).unwrap().lines(text.as_bytes())
    }

    #[test]
    fn shows_the_lines_that_match() {
        let text = "one\nTwo tasks\r\nthree\ntodo: two\nTWO\nzwei two";
        let expected = [(2, "Two tasks".to_string()), (4, "todo: two".into()), (5, "TWO".into())];
        assert_eq!(lines("content:two", text), Some(expected.to_vec()));
        assert_eq!(lines("case:content:Two", text), Some(expected[..1].to_vec()));
        assert_eq!(lines("regex:content:^t[a-z]+:", text), Some(expected[1..2].to_vec()));
        assert_eq!(lines("content:two !content:four", text).map(|lines| lines.len()), Some(3));
        assert_eq!(lines("content:two !content:one", text), None);
        assert_eq!(lines("content:one content:five", text), None);
        assert_eq!(lines("content:one content:three", text).map(|lines| lines.len()), Some(2));
    }
}
