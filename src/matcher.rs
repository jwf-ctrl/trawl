use crate::fold::{fold, fold_into};
use crate::grams::EDGE;
use crate::near::Similar;
use crate::scan;
use memchr::memmem::Finder;
use regex::bytes::{Regex, RegexBuilder};
use regex_syntax::ParserBuilder;
use regex_syntax::hir::{Class, Hir, HirKind, Look};
use std::ops::Range;
use std::sync::OnceLock;

#[derive(Clone, Debug, PartialEq)]
pub enum Need {
    Any,
    Text(Vec<u8>),
    Ext(Vec<Vec<u8>>),
    All(Vec<Need>),
    One(Vec<Need>),
}

impl Need {
    pub fn all(needs: Vec<Need>) -> Need {
        let mut kept: Vec<Need> = Vec::new();
        for need in needs {
            match need {
                Need::Any => {}
                Need::All(inner) => kept.extend(inner),
                other => kept.push(other),
            }
        }
        match kept.len() {
            0 => Need::Any,
            1 => kept.remove(0),
            _ => Need::All(kept),
        }
    }

    pub fn one(needs: Vec<Need>) -> Need {
        if needs.is_empty() || needs.contains(&Need::Any) { Need::Any } else { Need::One(needs) }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum View {
    Folded,
    Lower,
    Spelled,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Token {
    Byte(u8),
    One,
    Many,
}

enum Kind {
    Contains { finder: Finder<'static>, start: bool, end: bool, word: bool },
    Glob(Vec<Token>, Option<Pieces>),
    Regex(Threads),
    Similar(Similar),
}

struct Pieces {
    texts: Vec<Vec<u8>>,
    start: bool,
    end: bool,
}

impl Pieces {
    fn of(pattern: &[u8]) -> Option<Pieces> {
        let texts = pattern.split(|&byte| byte == b'*').filter(|text| !text.is_empty()).map(<[u8]>::to_vec);
        let (start, end) = (!pattern.starts_with(b"*"), !pattern.ends_with(b"*"));
        (!pattern.contains(&b'?')).then(|| Pieces { texts: texts.collect(), start, end })
    }

    fn are_in(&self, text: &[u8], part: Range<usize>) -> bool {
        let Range { mut start, mut end } = part;
        let mut texts = self.texts.as_slice();
        if self.end && let Some((last, others)) = texts.split_last() {
            if end - start < last.len() || !text[end - last.len()..end].eq_ignore_ascii_case(last) {
                return false;
            }
            end -= last.len();
            texts = others;
        }
        if self.start && let Some((first, others)) = texts.split_first() {
            if end - start < first.len() || !text[start..start + first.len()].eq_ignore_ascii_case(first) {
                return false;
            }
            start += first.len();
            texts = others;
        }
        texts.iter().all(|piece| match scan::find(text, start, end, piece) {
            Some(place) => {
                start += place + piece.len();
                true
            }
            None => false,
        })
    }
}

struct Threads(Vec<OnceLock<Regex>>, Regex);

impl Threads {
    fn new(regex: Regex) -> Threads {
        Threads((0..rayon::current_num_threads()).map(|_| OnceLock::new()).collect(), regex)
    }

    fn own(&self) -> &Regex {
        let slot = rayon::current_thread_index().and_then(|at| self.0.get(at));
        slot.map_or(&self.1, |slot| slot.get_or_init(|| self.1.clone()))
    }
}

#[derive(Clone, Debug)]
pub struct Run {
    bytes: [bool; 256],
    length: usize,
    pub is_enough: bool,
}

const LEAST_RUN: usize = 4;
const MOST_KINDS: usize = 80;

impl Run {
    fn nothing() -> Run {
        Run { bytes: [false; 256], length: 0, is_enough: true }
    }

    fn join(&mut self, other: &Run) {
        self.bytes.iter_mut().zip(&other.bytes).for_each(|(mine, theirs)| *mine |= theirs);
        self.length = self.length.saturating_add(other.length);
        self.is_enough = false;
    }

    fn is_better_than(&self, other: &Run) -> bool {
        self.length > other.length && self.bytes[..0x80].iter().filter(|&&held| held).count() <= MOST_KINDS
    }

    fn of(hir: &Hir) -> (Run, Run) {
        let mut whole = Run::nothing();
        let mut best = Run::nothing();
        match hir.kind() {
            HirKind::Empty | HirKind::Look(_) => whole.is_enough = false,
            HirKind::Literal(literal) => {
                literal.0.iter().for_each(|&byte| whole.bytes[byte as usize] = true);
                whole.length = literal.0.len();
                whole.is_enough = whole.length == 1;
            }
            HirKind::Class(Class::Unicode(class)) => {
                whole.length = 1;
                for range in class.ranges() {
                    (range.start()..=range.end()).take_while(char::is_ascii).for_each(|c| whole.bytes[c as usize] = true);
                    if !range.end().is_ascii() {
                        whole.bytes[0x80..].fill(true);
                    }
                }
            }
            HirKind::Class(Class::Bytes(class)) => {
                whole.length = 1;
                for range in class.ranges() {
                    whole.bytes[range.start() as usize..=range.end() as usize].fill(true);
                }
            }
            HirKind::Repetition(repetition) => {
                let (inner, part) = Run::of(&repetition.sub);
                whole = Run {
                    length: inner.length.saturating_mul(repetition.min as usize),
                    is_enough: inner.is_enough && inner.length == 1,
                    ..inner
                };
                if repetition.min > 0 {
                    best = part;
                }
            }
            HirKind::Capture(capture) => return Run::of(&capture.sub),
            HirKind::Concat(parts) => {
                for part in parts {
                    let (all, part) = Run::of(part);
                    whole.join(&all);
                    if part.is_better_than(&best) {
                        best = part;
                    }
                }
                best.is_enough = false;
            }
            HirKind::Alternation(branches) => {
                let branches: Vec<Run> = branches.iter().map(|branch| Run::of(branch).0).collect();
                branches.iter().for_each(|branch| whole.join(branch));
                whole.length = branches.iter().map(|branch| branch.length).min().unwrap_or(0);
            }
        }
        if whole.is_better_than(&best) {
            best = whole.clone();
        }
        (whole, best)
    }

    fn needed(hir: &Hir) -> Option<Run> {
        Some(Run::of(hir).1).filter(|best| best.length >= LEAST_RUN)
    }

    #[inline]
    pub fn is_in(&self, text: &[u8], part: Range<usize>) -> bool {
        let mut start = part.start;
        while start + self.length <= part.end {
            match (start..start + self.length).rev().find(|&at| !self.bytes[text[at] as usize]) {
                Some(gap) => start = gap + 1,
                None => return true,
            }
        }
        false
    }
}

pub struct Matcher {
    kind: Kind,
    pub view: View,
    pub need: Need,
    pub plain: Option<Vec<u8>>,
    pub least: usize,
    pub run: Option<Run>,
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}

fn is_whole_word(text: &[u8], at: usize, length: usize) -> bool {
    let goes_on = |place: usize| place > 0 && place < text.len() && is_word(text[place - 1]) && is_word(text[place]);
    !goes_on(at) && !goes_on(at + length)
}

fn spell(text: &str, view: View) -> Vec<u8> {
    match view {
        View::Folded => fold(text),
        View::Lower => text.to_lowercase().into_bytes(),
        View::Spelled => text.as_bytes().to_vec(),
    }
}

fn next_char(text: &[u8], at: usize) -> usize {
    let mut next = at + 1;
    while next < text.len() && text[next] & 0xC0 == 0x80 {
        next += 1;
    }
    next
}

fn glob(pattern: &[Token], text: &[u8]) -> bool {
    let (mut p, mut t, mut star, mut mark) = (0, 0, None, 0);
    while t < text.len() {
        match pattern.get(p) {
            Some(Token::Many) => {
                star = Some(p);
                mark = t;
                p += 1;
            }
            Some(Token::One) => {
                p += 1;
                t = next_char(text, t);
            }
            Some(&Token::Byte(byte)) if byte == text[t] => {
                p += 1;
                t += 1;
            }
            _ => {
                let Some(at) = star else { return false };
                p = at + 1;
                mark = next_char(text, mark);
                t = mark;
            }
        }
    }
    pattern[p..].iter().all(|&token| token == Token::Many)
}

fn glob_need(pattern: &str) -> Need {
    let mut needs = Vec::new();
    let mut piece = vec![EDGE];
    let mut close = |piece: &mut Vec<u8>| {
        if piece.iter().any(|&byte| byte != EDGE) {
            needs.push(Need::Text(std::mem::take(piece)));
        }
        piece.clear();
    };
    for part in pattern.split_inclusive(['*', '?']) {
        let literal = part.trim_end_matches(['*', '?']);
        fold_into(literal, &mut piece);
        if literal.len() < part.len() {
            close(&mut piece);
        }
    }
    if !pattern.ends_with(['*', '?']) {
        piece.push(EDGE);
    }
    close(&mut piece);
    Need::all(needs)
}

fn regex_need(hir: &Hir) -> Need {
    fn flush(run: &mut Vec<u8>, needs: &mut Vec<Need>) {
        if run.iter().any(|&byte| byte != EDGE) {
            needs.push(Need::Text(std::mem::take(run)));
        }
        run.clear();
    }
    match hir.kind() {
        HirKind::Literal(literal) => {
            std::str::from_utf8(&literal.0).map_or(Need::Any, |text| Need::Text(fold(text)))
        }
        HirKind::Capture(capture) => regex_need(&capture.sub),
        HirKind::Repetition(repetition) if repetition.min > 0 => regex_need(&repetition.sub),
        HirKind::Alternation(branches) => Need::one(branches.iter().map(regex_need).collect()),
        HirKind::Concat(parts) => {
            let (mut needs, mut run) = (Vec::new(), Vec::new());
            for part in parts {
                match part.kind() {
                    HirKind::Literal(literal) if std::str::from_utf8(&literal.0).is_ok() => {
                        run.extend(fold(&String::from_utf8_lossy(&literal.0)));
                    }
                    HirKind::Look(Look::Start) => {
                        flush(&mut run, &mut needs);
                        run.push(EDGE);
                    }
                    HirKind::Look(Look::End) => {
                        run.push(EDGE);
                        flush(&mut run, &mut needs);
                    }
                    HirKind::Look(_) => {}
                    _ => {
                        flush(&mut run, &mut needs);
                        needs.push(regex_need(part));
                    }
                }
            }
            flush(&mut run, &mut needs);
            Need::all(needs)
        }
        _ => Need::Any,
    }
}

#[derive(Clone, Copy, Default)]
pub struct Place {
    pub start: bool,
    pub end: bool,
    pub word: bool,
}

impl Matcher {
    pub fn text(text: &str, view: View, place: Place) -> Matcher {
        let folded = fold(text);
        let mut framed = Vec::with_capacity(folded.len() + 2);
        framed.extend(place.start.then_some(EDGE));
        framed.extend_from_slice(&folded);
        framed.extend(place.end.then_some(EDGE));
        let finder = Finder::new(&spell(text, view)).into_owned();
        Matcher {
            kind: Kind::Contains { finder, start: place.start, end: place.end, word: place.word },
            view,
            need: if folded.is_empty() { Need::Any } else { Need::Text(framed) },
            plain: Some(folded),
            least: 0,
            run: None,
        }
    }

    pub fn wildcard(pattern: &str, view: View) -> Matcher {
        let inner = pattern.trim_matches('*');
        if !inner.contains(['*', '?']) {
            let place = Place { start: !pattern.starts_with('*'), end: !pattern.ends_with('*'), word: false };
            return Matcher { plain: None, ..Matcher::text(inner, view, place) };
        }
        let tokens = spell(pattern, view)
            .into_iter()
            .map(|byte| match byte {
                b'*' => Token::Many,
                b'?' => Token::One,
                other => Token::Byte(other),
            })
            .collect();
        let kind = Kind::Glob(tokens, Pieces::of(&spell(pattern, view)));
        Matcher { kind, view, need: glob_need(pattern), plain: None, least: 0, run: None }
    }

    pub fn regex(pattern: &str, sensitive: bool) -> Result<Matcher, String> {
        let built = RegexBuilder::new(pattern).case_insensitive(!sensitive).build();
        let regex = built.map_err(|error| {
            let text = error.to_string();
            text.lines().last().unwrap_or_default().trim_start_matches("error: ").to_string()
        })?;
        let need = regex_syntax::parse(pattern).map_or(Need::Any, |hir| regex_need(&hir));
        // Ignoring the case can make a letter shorter.
        let spellings = ParserBuilder::new().case_insensitive(!sensitive).build().parse(pattern);
        let spellings = spellings.ok();
        let least = spellings.as_ref().and_then(|hir| hir.properties().minimum_len()).unwrap_or(0);
        let run = spellings.as_ref().and_then(Run::needed);
        Ok(Matcher { kind: Kind::Regex(Threads::new(regex)), view: View::Spelled, need, plain: None, least, run })
    }

    pub fn similar(text: &str) -> Matcher {
        let similar = Similar::new(&String::from_utf8_lossy(&fold(text)));
        let need = similar.need();
        Matcher { need, kind: Kind::Similar(similar), view: View::Folded, plain: None, least: 0, run: None }
    }

    pub fn is_need_enough(&self) -> bool {
        self.view == View::Folded && matches!(self.kind, Kind::Contains { word: false, .. })
    }

    #[inline]
    pub fn test_ascii(&self, text: &[u8], name: Range<usize>) -> Option<bool> {
        if self.view == View::Spelled {
            return None;
        }
        let (finder, start, end, word) = match &self.kind {
            Kind::Glob(_, Some(pieces)) => return Some(pieces.are_in(text, name)),
            Kind::Contains { finder, start, end, word } if !finder.needle().is_empty() => (finder, start, end, word),
            _ => return None,
        };
        let needle = finder.needle();
        let length = name.len();
        if *start || *end {
            if needle.len() > length || (*start && *end && needle.len() != length) {
                return Some(false);
            }
            if *word {
                return None;
            }
            let from = if *start { name.start } else { name.end - needle.len() };
            return Some(text[from..from + needle.len()].eq_ignore_ascii_case(needle));
        }
        if !*word {
            return Some(scan::find(text, name.start, name.end, needle).is_some());
        }
        let mut from = name.start;
        while let Some(place) = scan::find(text, from, name.end, needle) {
            if is_whole_word(&text[name.clone()], from + place - name.start, needle.len()) {
                return Some(true);
            }
            from += place + 1;
        }
        Some(false)
    }

    #[inline]
    pub fn test(&self, spelled: &[u8], folded: &[u8]) -> bool {
        match self.view {
            View::Folded => self.matches(folded),
            View::Spelled => self.matches(spelled),
            View::Lower => self.matches(String::from_utf8_lossy(spelled).to_lowercase().as_bytes()),
        }
    }

    fn matches(&self, text: &[u8]) -> bool {
        match &self.kind {
            Kind::Contains { finder, start, end, word } => {
                let needle = finder.needle();
                if *word {
                    let mut places = (0..text.len()).filter(|&at| text[at..].starts_with(needle));
                    return places.any(|at| {
                        let fits = (!start || at == 0) && (!end || at + needle.len() == text.len());
                        fits && is_whole_word(text, at, needle.len())
                    });
                }
                match (start, end) {
                    (false, false) => finder.find(text).is_some(),
                    (true, false) => text.starts_with(needle),
                    (false, true) => text.ends_with(needle),
                    (true, true) => text == needle,
                }
            }
            Kind::Glob(tokens, _) => glob(tokens, text),
            Kind::Regex(regex) => regex.own().is_match(text),
            Kind::Similar(similar) => std::str::from_utf8(text).is_ok_and(|text| similar.closest(text).is_some()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> Need {
        Need::Text(text.as_bytes().to_vec())
    }

    fn matches(matcher: &Matcher, name: &str) -> bool {
        matcher.test(name.as_bytes(), &fold(name))
    }

    #[test]
    fn needs_are_what_a_match_must_contain() {
        let need = |pattern: &str| Matcher::regex(pattern, false).unwrap().need;
        assert_eq!(need("report"), text("report"));
        assert_eq!(need(r"^v\d+\.zip$"), Need::All(vec![text("\0v"), text(".zip\0")]));
        assert_eq!(need(r"(foo|bar)\d+"), Need::One(vec![text("foo"), text("bar")]));
        assert_eq!(need("(foo)?x"), text("x"));
        assert_eq!(need(r"\d+"), Need::Any);
        assert_eq!(Matcher::regex("k{4}[0-9]", false).unwrap().least, 5);
        assert_eq!(Matcher::regex("(ab|c)?", false).unwrap().least, 0);
        assert_eq!(Matcher::wildcard("*.LOG", View::Folded).need, text(".log\0"));
        assert_eq!(Matcher::wildcard("a?b*", View::Folded).need, Need::All(vec![text("\0a"), text("b")]));
    }

    #[test]
    fn runs_rule_out_and_never_too_much() {
        let run = |pattern: &str| Matcher::regex(pattern, false).unwrap().run;
        let facts = |pattern: &str| run(pattern).map(|run| (run.length, run.is_enough));
        assert_eq!(facts("[0-9a-f]{32}"), Some((32, true)));
        assert_eq!(facts("([0-9]{5,})"), Some((5, true)));
        assert_eq!(facts("^[0-9]{5}$"), Some((5, false)));
        assert_eq!(facts("([0-9][a-f]){4}"), Some((8, false)));
        assert_eq!(facts("[0-9a-f]{8}-[0-9a-f]{4}-"), Some((14, false)));
        assert_eq!(facts("(?:[0-9]{6}|[a-f]{4})"), Some((4, false)));
        assert_eq!(facts("x?[0-9]{4}.*"), Some((4, false)));
        assert_eq!(facts("[0-9]*"), None);
        assert_eq!(facts(".{9}"), None);
        let names = [
            "", "a", "12345", "x12345", "1234 5678", "1234a", "\u{212A}kkk", "ſsss", "0a1b2c3d", "0a1b2c3d-00ff-",
            "日本1234", "DEADBEEFdeadbeefDEADBEEFdeadbeef", "deadbeefdeadbeefdeadbeefdeadbee", "ab12", "a1b2c3d4e5",
            "999999", "abcdef", "x.1234", "über12",
        ];
        for pattern in [
            "[0-9a-f]{32}", "([0-9]{5,})", "^[0-9]{5}$", "([0-9][a-f]){4}", "[0-9a-f]{8}-[0-9a-f]{4}-", "k{4}", "s{4}",
            "(?:[0-9]{6}|[a-f]{4})", "x?[0-9]{4}.*", "[a-z]{4}", "[0-9]+[a-z]+[0-9]+[a-z]+", r"\d{4}$", r"\w{5}\b",
            r"\w{5}", "(?:[a-c0-9]{2}){2}", "[^x]{4}", "(?:ab|cd){2}",
        ] {
            let matcher = Matcher::regex(pattern, false).unwrap();
            let Some(run) = &matcher.run else { continue };
            for name in names {
                let has = run.is_in(name.as_bytes(), 0..name.len());
                assert!(has || !matches(&matcher, name), "{pattern} on {name}");
                assert!(!has || !run.is_enough || !name.is_ascii() || matches(&matcher, name), "{pattern} on {name}");
            }
        }
    }

    #[test]
    fn wildcards_count_characters_not_bytes() {
        let two = Matcher::wildcard("??.txt", View::Folded);
        assert!(matches(&two, "日本.txt"));
        assert!(!matches(&two, "日.txt"));
        assert!(matches(&Matcher::wildcard("*本*", View::Folded), "日本語"));
    }

    #[test]
    fn accents_and_case_follow_the_view() {
        let find = |needle: &str, view: View, name: &str| matches(&Matcher::text(needle, view, Place::default()), name);
        assert!(find("uber", View::Folded, "Über.txt"));
        assert!(find("Über", View::Folded, "uber.txt"));
        assert!(!find("uber", View::Lower, "Über.txt"));
        assert!(find("über", View::Lower, "Über.txt"));
        assert!(!find("über", View::Spelled, "Über.txt"));
        let word = Matcher::text("art", View::Folded, Place { word: true, ..Place::default() });
        assert!(matches(&word, "my-art.png"));
        assert!(!matches(&word, "start art_x"));
    }
}
