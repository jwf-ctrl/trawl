use crate::attr;
use crate::base::NONE;
use crate::facts::Fact;
use crate::fold::fold;
use crate::index::{Index, Key};
use crate::matcher::{Matcher, Place, View};
use crate::range::Point;
use crate::when;
use crate::win;
use std::cmp::Ordering;
use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    pub column: usize,
    pub message: String,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (column {})", self.message, self.column)
    }
}

pub use crate::range::Range;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kids {
    Any,
    Files,
    Folders,
}

pub enum Pred {
    Text { matcher: Matcher, path: bool },
    Ext(Vec<Vec<u8>>),
    Size(Range),
    FolderSize(Range),
    Modified(Range),
    Created(Range),
    Depth(Range),
    Length(Range),
    Dir(bool),
    Attributes(u16),
    Below { path: String, direct: bool, dir: u32, column: usize },
    Empty,
    Children(Kids, Range),
    ChildNamed(Matcher),
    SameName,
    SameStem,
    Same(Key),
}

pub enum Node {
    All(Vec<Node>),
    Any(Vec<Node>),
    Not(Box<Node>),
    Leaf(Pred),
}

impl Node {
    fn each_leaf(&mut self, visit: &mut impl FnMut(&mut Pred)) {
        match self {
            Node::All(nodes) | Node::Any(nodes) => nodes.iter_mut().for_each(|node| node.each_leaf(visit)),
            Node::Not(node) => node.each_leaf(visit),
            Node::Leaf(pred) => visit(pred),
        }
    }

    fn weigh_folders_if_asked_for(&mut self) {
        let mut asks_for_folders = false;
        self.each_leaf(&mut |pred| asks_for_folders |= matches!(pred, Pred::Dir(true)));
        if asks_for_folders {
            self.each_leaf(&mut |pred| {
                if let Pred::Size(span) = pred {
                    *pred = Pred::FolderSize(*span);
                }
            });
        }
    }

    fn bind(&mut self, index: &Index) -> Result<(), Error> {
        match self {
            Node::All(nodes) | Node::Any(nodes) => nodes.iter_mut().try_for_each(|node| node.bind(index)),
            Node::Not(node) => node.bind(index),
            Node::Leaf(Pred::Below { path, dir, column, .. }) => {
                let found = index.resolve(path).filter(|&id| index.is_dir(id));
                let fail = || Error { column: *column, message: format!("folder not found in the index: {path}") };
                *dir = index.dir_of(found.ok_or_else(fail)?);
                Ok(())
            }
            Node::Leaf(_) => Ok(()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Content {
    pub sought: Sought,
    pub negated: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Sought {
    Text(Words),
    Fact(Fact, Words),
    Number(Fact, Range),
    Measures(Range, Range),
    Shape(Ordering),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Words {
    pub text: String,
    pub sensitive: bool,
    pub regex: bool,
}

pub struct Query {
    pub node: Node,
    pub content: Vec<Content>,
    pub words: Vec<Vec<u8>>,
    pub limit: Option<usize>,
}

impl Query {
    pub fn parse(text: &str) -> Result<Query, Error> {
        let tokens = tokenize(text)?;
        let mut parser = Parser { tokens, at: 0, content: Vec::new(), words: Vec::new(), limit: None, now: win::now() };
        let mut node = parser.all(0, false)?;
        if let Some(token) = parser.peek() {
            return Err(Error { column: token.column, message: "unmatched '>'".into() });
        }
        node.weigh_folders_if_asked_for();
        Ok(Query { node, content: parser.content, words: parser.words, limit: parser.limit })
    }

    pub fn bind(mut self, index: &Index) -> Result<Query, Error> {
        self.node.bind(index)?;
        Ok(self)
    }
}

#[derive(PartialEq)]
enum Kind {
    Word,
    Or,
    Not,
    Open,
    Close,
}

struct Token {
    kind: Kind,
    text: String,
    literal: usize,
    column: usize,
    place: std::ops::Range<usize>,
}

pub struct Term {
    pub text: String,
    pub place: std::ops::Range<usize>,
}

pub fn terms(text: &str) -> Vec<Term> {
    let Ok(tokens) = tokenize(text) else { return Vec::new() };
    let mut found = Vec::new();
    let (mut depth, mut negated) = (0usize, None);
    for token in tokens {
        match token.kind {
            Kind::Not => {
                negated.get_or_insert(depth);
                continue;
            }
            Kind::Open => {
                depth += 1;
                continue;
            }
            Kind::Close => depth = depth.saturating_sub(1),
            Kind::Or => continue,
            Kind::Word => {
                let is_plain = !token.text.is_empty() && !token.text.contains([':', '*', '?', '\\', '/']);
                if negated.is_none() && is_plain {
                    found.push(Term { text: token.text, place: token.place });
                }
            }
        }
        negated = negated.filter(|&from| depth > from);
    }
    found
}

fn asks_for_regex(head: &str) -> bool {
    let is_last = head.rsplit(':').next().is_some_and(|name| name.eq_ignore_ascii_case("regex"));
    is_last && head.bytes().all(|b| b.is_ascii_alphanumeric() || b == b':')
}

fn tokenize(text: &str) -> Result<Vec<Token>, Error> {
    let mut chars = text.chars().enumerate().peekable();
    let mut tokens = Vec::new();
    let starts: Vec<usize> = text.char_indices().map(|(at, _)| at).chain([text.len()]).collect();
    while let Some(&(at, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let single = match c {
            '|' => Some(Kind::Or),
            '!' => Some(Kind::Not),
            '<' => Some(Kind::Open),
            '>' => Some(Kind::Close),
            _ => None,
        };
        if let Some(kind) = single {
            chars.next();
            tokens.push(Token { kind, text: String::new(), literal: 0, column: at + 1, place: starts[at]..starts[at + 1] });
            continue;
        }
        let mut word = String::new();
        let mut literal = usize::MAX;
        let (mut is_regex, mut brackets) = (false, 0usize);
        while let Some(&(position, c)) = chars.peek() {
            if c == '"' {
                chars.next();
                literal = literal.min(word.len());
                loop {
                    match chars.next() {
                        Some((_, '"')) => break,
                        Some((_, inner)) => word.push(inner),
                        None => return Err(Error { column: position + 1, message: "unterminated quote".into() }),
                    }
                }
                continue;
            }
            let goes_on = || {
                let next = chars.clone().nth(1).map(|(_, next)| next);
                next.is_some_and(|next| !next.is_whitespace() && !matches!(next, '|' | '<' | '>'))
            };
            let comparator = matches!(c, '<' | '>') && (word.ends_with(':') || word.ends_with(['<', '>'])) && goes_on();
            is_regex |= c == ':' && literal == usize::MAX && asks_for_regex(&word);
            if is_regex {
                match c {
                    '(' | '[' if !word.ends_with('\\') => brackets += 1,
                    ')' | ']' if !word.ends_with('\\') => brackets = brackets.saturating_sub(1),
                    _ => {}
                }
            }
            if brackets == 0 && (c.is_whitespace() || c == '|' || (matches!(c, '<' | '>') && !comparator)) {
                break;
            }
            word.push(c);
            chars.next();
        }
        let end = chars.peek().map_or(text.len(), |&(next, _)| starts[next]);
        tokens.push(Token { kind: Kind::Word, text: word, literal, column: at + 1, place: starts[at]..end });
    }
    Ok(tokens)
}

const FILM_OR_CODE: [&str; 2] = ["ts", "mts"];
const LEAST_FILM: u64 = 2 << 20;

const SEEN: &[&str] = &["image", "video"];
const HEARD: &[&str] = &["audio", "video"];
const TITLED: &[&str] = &["audio", "video", "image", "doc"];

#[derive(Clone, Copy)]
enum Told {
    Of(Fact),
    Dimensions,
    Orientation,
}

const FACTS: [(&str, Told, &[&str]); 14] = [
    ("width", Told::Of(Fact::Width), SEEN),
    ("height", Told::Of(Fact::Height), SEEN),
    ("dimensions", Told::Dimensions, SEEN),
    ("orientation", Told::Orientation, SEEN),
    ("bitdepth", Told::Of(Fact::Bits), SEEN),
    ("duration", Told::Of(Fact::Duration), HEARD),
    ("artist", Told::Of(Fact::Artist), HEARD),
    ("album", Told::Of(Fact::Album), HEARD),
    ("genre", Told::Of(Fact::Genre), HEARD),
    ("track", Told::Of(Fact::Track), HEARD),
    ("year", Told::Of(Fact::Year), HEARD),
    ("title", Told::Of(Fact::Title), TITLED),
    ("author", Told::Of(Fact::Author), TITLED),
    ("comment", Told::Of(Fact::Comment), TITLED),
];

fn sought(told: Told, how: &Modifiers, value: &str) -> Result<Sought, String> {
    let bad = |examples: &str| format!("bad value '{value}'; examples: {examples}");
    let number = |fact, examples| Range::parse(value, number_point).map(|span| Sought::Number(fact, span)).ok_or_else(|| bad(examples));
    match told {
        Told::Dimensions => {
            let both = value.split_once(['x', 'X', '*']).and_then(|(width, height)| {
                Some(Sought::Measures(Range::parse(width, number_point)?, Range::parse(height, number_point)?))
            });
            both.ok_or_else(|| bad("dimensions:1920x1080  dimensions:1920..x1080.."))
        }
        Told::Orientation => match value.to_ascii_lowercase().as_str() {
            "landscape" => Ok(Sought::Shape(Ordering::Greater)),
            "portrait" => Ok(Sought::Shape(Ordering::Less)),
            "square" => Ok(Sought::Shape(Ordering::Equal)),
            _ => Err("orientation: is landscape, portrait or square".into()),
        },
        Told::Of(fact @ (Fact::Width | Fact::Height)) => number(fact, "width:1920  height:>=1080  width:800..1200"),
        Told::Of(fact @ (Fact::Bits | Fact::Track | Fact::Year)) => number(fact, "year:1984  track:1..3  bitdepth:32"),
        Told::Of(Fact::Duration) => {
            let span = Range::parse(value, seconds_point).ok_or_else(|| bad("duration:>10min  duration:3:30  duration:1h..2h"))?;
            Ok(Sought::Number(Fact::Duration, span))
        }
        Told::Of(_) if value.is_empty() => Err("a word to look for is missing".into()),
        Told::Of(fact) => Ok(Sought::Fact(fact, how.words(value))),
    }
}

const NAMES: [(&str, &str); 97] = [
    ("case", "case"), ("nocase", ""), ("path", "path"), ("nopath", ""), ("file", "file"), ("files", "file"),
    ("folder", "folder"), ("folders", "folder"), ("regex", "regex"), ("noregex", ""), ("ext", "ext"),
    ("size", "size"), ("dm", "dm"), ("datemodified", "dm"), ("dc", "dc"), ("datecreated", "dc"),
    ("rc", "rc"), ("recentchange", "rc"), ("daterecentlychanged", "rc"), ("in", "in"), ("ancestor", "in"),
    ("under", "in"), ("parent", "parent"), ("infolder", "parent"), ("nosubfolders", "parent"), ("root", "root"),
    ("depth", "depth"), ("parents", "depth"), ("len", "len"), ("type", "type"), ("content", "content"),
    ("attrib", "attrib"), ("attributes", "attrib"), ("ww", "ww"), ("wholeword", "ww"), ("noww", ""),
    ("nowholeword", ""), ("wfn", "exact"), ("wholefilename", "exact"), ("exact", "exact"), ("nowfn", ""),
    ("nowholefilename", ""), ("startwith", "startwith"), ("startswith", "startwith"), ("endwith", "endwith"),
    ("endswith", "endwith"), ("diacritics", "accents"), ("accents", "accents"), ("nodiacritics", ""),
    ("wildcards", ""), ("nowildcards", "literal"), ("literal", "literal"), ("empty", "empty"),
    ("child", "child"), ("childcount", "childcount"), ("childfilecount", "childfilecount"),
    ("childfoldercount", "childfoldercount"), ("dupe", "dupe"), ("sizedupe", "sizedupe"), ("dmdupe", "dmdupe"),
    ("dcdupe", "dcdupe"), ("namepartdupe", "namepartdupe"), ("filelist", "filelist"), ("count", "count"),
    ("audio", "audio"), ("video", "video"), ("image", "image"), ("pic", "image"), ("doc", "doc"), ("code", "code"),
    ("archive", "archive"), ("zip", "archive"), ("exe", "exe"), ("similar", "similar"), ("name", ""), ("utf8content", "content"),
    ("ansicontent", "content"), ("utf16content", "content"), ("utf16becontent", "content"), ("width", "width"),
    ("height", "height"), ("dimensions", "dimensions"), ("orientation", "orientation"), ("bitdepth", "bitdepth"),
    ("duration", "duration"), ("length", "duration"), ("artist", "artist"), ("album", "album"), ("genre", "genre"),
    ("track", "track"), ("year", "year"), ("title", "title"), ("author", "author"), ("authors", "author"),
    ("comment", "comment"), ("tracknumber", "track"), ("shell", "shell"),
];

pub const TYPES: [(&str, &str); 7] = [
    ("audio", "aac;aif;aiff;ape;flac;m3u;m4a;mid;midi;mp3;oga;ogg;opus;wav;wma"),
    ("video", "3gp;avi;flv;m2ts;m4v;mkv;mov;mp4;mpeg;mpg;mts;ogv;ts;vob;webm;wmv"),
    ("image", "avif;bmp;cr2;dng;gif;heic;ico;jfif;jpeg;jpg;nef;png;psd;raw;svg;tga;tif;tiff;webp"),
    ("doc", "csv;doc;docm;docx;epub;md;odp;ods;odt;pdf;ppt;pptm;pptx;rtf;tex;txt;xls;xlsm;xlsx"),
    (
        "code",
        "asm;bat;c;cc;cpp;cs;css;cxx;dart;go;gradle;h;hpp;html;java;js;json;jsx;kt;lua;m;mjs;php;pl;proto;ps1;py;r;rb;rs;scala;sh;sql;svelte;swift;toml;ts;tsx;vue;xml;yaml;yml;zig",
    ),
    ("archive", "7z;ace;arj;bz2;cab;gz;iso;jar;lzma;rar;tar;tgz;xz;z;zip;zst"),
    ("exe", "appx;bat;cmd;com;exe;lnk;msi;msix;msu;ps1;scr"),
];

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, &y) in b.iter().enumerate() {
            let next = (diagonal + (x != y) as usize).min(row[j] + 1).min(row[j + 1] + 1);
            diagonal = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[b.len()]
}

fn unknown(name: &str) -> String {
    let close = NAMES.iter().map(|(known, _)| *known).min_by_key(|known| distance(name, known));
    match close.filter(|known| distance(name, known) <= 2) {
        Some(known) => format!("unknown function '{name}:'; did you mean '{known}:'?"),
        None => format!("unknown function '{name}:'; quote the word to search for it as text, or see: trawl spec"),
    }
}

struct Parser {
    tokens: Vec<Token>,
    at: usize,
    content: Vec<Content>,
    words: Vec<Vec<u8>>,
    limit: Option<usize>,
    now: u32,
}

#[derive(Default)]
struct Modifiers {
    sensitive: bool,
    accents: bool,
    path: bool,
    regex: bool,
    literal: bool,
    similar: bool,
    place: Place,
    kind: Option<bool>,
}

impl Modifiers {
    fn words(&self, text: &str) -> Words {
        Words { text: text.to_string(), sensitive: self.sensitive, regex: self.regex }
    }
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    fn is_next(&self, kind: Kind) -> bool {
        self.peek().is_some_and(|token| token.kind == kind)
    }

    fn end_column(&self) -> usize {
        self.tokens.last().map(|token| token.column + token.text.len().max(1)).unwrap_or(1)
    }

    fn all(&mut self, depth: usize, negated: bool) -> Result<Node, Error> {
        let mut nodes = Vec::new();
        while self.peek().is_some() && !self.is_next(Kind::Close) {
            nodes.push(self.any(depth, negated)?);
        }
        Ok(if nodes.len() == 1 { nodes.remove(0) } else { Node::All(nodes) })
    }

    fn any(&mut self, depth: usize, negated: bool) -> Result<Node, Error> {
        let before = self.content.len();
        let start = self.peek().map(|token| token.column).unwrap_or(1);
        let mut nodes = vec![self.unary(depth, negated)?];
        while self.is_next(Kind::Or) {
            self.at += 1;
            nodes.push(self.unary(depth, negated)?);
        }
        if nodes.len() > 1 && self.content.len() > before {
            return Err(Error { column: start, message: "conditions on what is in files cannot be combined with |".into() });
        }
        Ok(if nodes.len() == 1 { nodes.remove(0) } else { Node::Any(nodes) })
    }

    fn unary(&mut self, depth: usize, negated: bool) -> Result<Node, Error> {
        let Some(token) = self.peek() else {
            return Err(Error { column: self.end_column(), message: "expected a search term".into() });
        };
        let column = token.column;
        if depth > 64 {
            return Err(Error { column, message: "query nests too deeply".into() });
        }
        match token.kind {
            Kind::Not => {
                self.at += 1;
                let before = self.content.len();
                let grouped = self.is_next(Kind::Open);
                let node = self.unary(depth + 1, !negated)?;
                if self.content.len() > before {
                    if grouped {
                        return Err(Error { column, message: "negate conditions on what is in files directly, not in a group".into() });
                    }
                    return Ok(node);
                }
                Ok(Node::Not(Box::new(node)))
            }
            Kind::Open => {
                self.at += 1;
                let node = self.all(depth + 1, negated)?;
                if !self.is_next(Kind::Close) {
                    return Err(Error { column, message: "'<' is missing its '>'".into() });
                }
                self.at += 1;
                Ok(node)
            }
            Kind::Word => {
                self.at += 1;
                self.term(self.at - 1, negated)
            }
            Kind::Or => Err(Error { column, message: "'|' needs a term on both sides".into() }),
            Kind::Close => Err(Error { column, message: "unmatched '>'".into() }),
        }
    }

    fn term(&mut self, at: usize, negated: bool) -> Result<Node, Error> {
        let token = &self.tokens[at];
        let text = token.text.clone();
        let (start, mut literal) = (token.column, token.literal);
        let mut value = text.as_str();
        let mut how = Modifiers::default();
        while let Some(colon) = value.find(':') {
            if colon >= literal || colon < 2 || !value[..colon].bytes().all(|b| b.is_ascii_alphanumeric()) {
                break;
            }
            let given = value[..colon].to_ascii_lowercase();
            let column = start + text[..text.len() - value.len()].chars().count();
            literal = literal.saturating_sub(colon + 1);
            value = &value[colon + 1..];
            let Some((_, name)) = NAMES.iter().find(|(known, _)| *known == given) else {
                return Err(Error { column, message: unknown(&given) });
            };
            match *name {
                "" => {}
                "case" => how.sensitive = true,
                "accents" => how.accents = true,
                "path" => how.path = true,
                "regex" => how.regex = true,
                "literal" => how.literal = true,
                "similar" => how.similar = true,
                "ww" => how.place.word = true,
                "exact" => how.place = Place { start: true, end: true, word: false },
                "startwith" => how.place.start = true,
                "endwith" => how.place.end = true,
                "file" => how.kind = Some(false),
                "folder" => how.kind = Some(true),
                "content" => {
                    if value.is_empty() {
                        return Err(Error { column, message: "content: needs a value".into() });
                    }
                    self.content.push(Content { sought: Sought::Text(how.words(value)), negated });
                    return Ok(with_kind(how.kind, None));
                }
                name if let Some((_, fact, kinds)) = FACTS.iter().find(|(known, ..)| *known == name) => {
                    let sought = sought(*fact, &how, value).map_err(|message| Error { column, message })?;
                    self.content.push(Content { sought, negated });
                    return Ok(with_kind(how.kind, Some(of_types(kinds))));
                }
                "count" => {
                    let fail = || Error { column, message: format!("bad number '{value}'") };
                    self.limit = Some(value.parse().map_err(|_| fail())?);
                    return Ok(with_kind(how.kind, None));
                }
                name => {
                    let node = self.function(name, &given, value, &how, column)?;
                    return Ok(with_kind(how.kind, Some(node)));
                }
            }
        }
        if value.is_empty() {
            return Ok(with_kind(how.kind, None));
        }
        let (matcher, path) = self.matcher(value, &how, start)?;
        if !negated && matcher.plain.is_some() {
            let last = value.rsplit(['\\', '/']).next().unwrap_or(value);
            self.words.extend(Some(fold(last)).filter(|word| !word.is_empty()));
        }
        Ok(with_kind(how.kind, Some(Node::Leaf(Pred::Text { matcher, path }))))
    }

    fn matcher(&self, value: &str, how: &Modifiers, column: usize) -> Result<(Matcher, bool), Error> {
        if how.regex {
            let built = Matcher::regex(value, how.sensitive);
            let matcher = built.map_err(|error| Error { column, message: format!("bad regex: {error}") })?;
            return Ok((matcher, how.path));
        }
        let path = how.path || value.contains(['\\', '/']);
        let value = if path { value.replace('/', "\\") } else { value.to_string() };
        if how.similar {
            return Ok((Matcher::similar(&value), path));
        }
        let view = match (how.sensitive, how.accents) {
            (true, _) => View::Spelled,
            (false, true) => View::Lower,
            (false, false) => View::Folded,
        };
        if value.contains(['*', '?']) && !how.literal {
            let Place { start, end, .. } = how.place;
            let pattern = match (start, end) {
                (true, false) => format!("{value}*"),
                (false, true) => format!("*{value}"),
                _ => value,
            };
            return Ok((Matcher::wildcard(&pattern, view), path));
        }
        Ok((Matcher::text(&value, view, how.place), path))
    }

    fn function(&self, name: &str, given: &str, value: &str, how: &Modifiers, column: usize) -> Result<Node, Error> {
        let fail = |message: String| Error { column, message };
        if TYPES.iter().any(|(kind, _)| *kind == name) {
            let kind = of_types(&[name]);
            if value.is_empty() {
                return Ok(kind);
            }
            let (matcher, path) = self.matcher(value, how, column)?;
            return Ok(Node::All(vec![kind, Node::Leaf(Pred::Text { matcher, path })]));
        }
        let number = |value: &str| Range::parse(value, number_point).ok_or_else(|| fail(format!("bad number '{value}'")));
        let bare = match name {
            "empty" => Some(Pred::Empty),
            "dupe" => Some(Pred::SameName),
            "namepartdupe" => Some(Pred::SameStem),
            "sizedupe" => Some(Pred::Same(Key::Size)),
            "dmdupe" => Some(Pred::Same(Key::Modified)),
            "dcdupe" => Some(Pred::Same(Key::Created)),
            "root" => Some(Pred::Depth(Range { low: 0, high: 0 })),
            _ => None,
        };
        if let Some(pred) = bare {
            if value.is_empty() {
                return Ok(Node::Leaf(pred));
            }
            let (matcher, path) = self.matcher(value, how, column)?;
            return Ok(Node::All(vec![Node::Leaf(pred), Node::Leaf(Pred::Text { matcher, path })]));
        }
        if value.is_empty() {
            return Err(fail(format!("{given}: needs a value")));
        }
        let dates = || {
            Range::parse(value, |text| when::point(text, self.now)).ok_or_else(|| {
                fail(format!(
                    "bad date '{value}'; examples: {given}:today  {given}:last7d  {given}:>2026-01  {given}:2026-12-01..2026-12-23"
                ))
            })
        };
        Ok(Node::Leaf(match name {
            "filelist" => {
                let names = value.split([';', '|']).map(str::trim).filter(|name| !name.is_empty());
                let exactly = Modifiers { place: Place { start: true, end: true, word: false }, literal: true, ..*how };
                let one = |name| self.matcher(name, &exactly, column).map(|(matcher, path)| Node::Leaf(Pred::Text { matcher, path }));
                return names.map(one).collect::<Result<_, _>>().map(Node::Any);
            }
            "ext" => Pred::Ext(extensions(value)),
            "type" => {
                let wanted = value.to_ascii_lowercase();
                let wanted = NAMES.iter().find(|(known, _)| *known == wanted).map_or(wanted.as_str(), |(_, kind)| kind);
                match wanted {
                    "folder" => Pred::Dir(true),
                    "file" => Pred::Dir(false),
                    _ => {
                        let known: Vec<&str> = TYPES.iter().map(|(key, _)| *key).collect();
                        if !known.contains(&wanted) {
                            return Err(fail(format!("unknown type '{value}'; use {}, file, folder", known.join(", "))));
                        }
                        return Ok(of_types(&[wanted]));
                    }
                }
            }
            "size" => {
                let span = Range::parse(value, size_point).ok_or_else(|| {
                    fail(format!("bad size '{value}'; examples: size:>10mb  size:1kb..2mb  size:empty  size:huge"))
                })?;
                Pred::Size(span)
            }
            "dm" => Pred::Modified(dates()?),
            "dc" => Pred::Created(dates()?),
            "rc" => {
                let span = dates()?;
                return Ok(Node::Any(vec![Node::Leaf(Pred::Modified(span)), Node::Leaf(Pred::Created(span))]));
            }
            "depth" => Pred::Depth(number(value)?),
            "len" => Pred::Length(number(value)?),
            "childcount" => Pred::Children(Kids::Any, number(value)?),
            "childfilecount" => Pred::Children(Kids::Files, number(value)?),
            "childfoldercount" => Pred::Children(Kids::Folders, number(value)?),
            "child" => Pred::ChildNamed(self.matcher(value, &Modifiers { path: false, ..*how }, column)?.0),
            "attrib" => {
                let mut wanted = 0;
                for c in value.chars() {
                    let found = attr::LETTERS.iter().find(|(letter, _)| letter.eq_ignore_ascii_case(&c));
                    let list = || attr::LETTERS.iter().map(|(letter, _)| letter.to_string()).collect::<Vec<_>>().join(" ");
                    wanted |= found.ok_or_else(|| fail(format!("unknown attribute '{c}'; use {}", list())))?.1;
                }
                Pred::Attributes(wanted)
            }
            "shell" => {
                let folder = win::known_folder(value);
                let path = folder.ok_or_else(|| fail(format!("unknown folder '{value}'; try desktop, documents, downloads")))?;
                Pred::Below { path, direct: false, dir: NONE, column }
            }
            _ => Pred::Below { path: value.into(), direct: name == "parent", dir: NONE, column },
        }))
    }
}

fn with_kind(kind: Option<bool>, node: Option<Node>) -> Node {
    let filter = kind.map(|dir| Node::Leaf(Pred::Dir(dir)));
    match (filter, node) {
        (Some(filter), Some(node)) => Node::All(vec![filter, node]),
        (Some(only), None) | (None, Some(only)) => only,
        (None, None) => Node::All(Vec::new()),
    }
}

fn of_types(kinds: &[&str]) -> Node {
    let exts = TYPES.iter().filter(|(kind, _)| kinds.contains(kind)).flat_map(|(_, exts)| extensions(exts));
    let is_film_or_code = |ext: &Vec<u8>| kinds.contains(&"video") && FILM_OR_CODE.iter().any(|either| either.as_bytes() == ext);
    let (either, clear): (Vec<_>, Vec<_>) = exts.partition(is_film_or_code);
    let clear = Node::Leaf(Pred::Ext(clear));
    if either.is_empty() {
        return clear;
    }
    let large = Pred::Size(Range { low: LEAST_FILM, high: u64::MAX });
    Node::Any(vec![clear, Node::All(vec![Node::Leaf(Pred::Ext(either)), Node::Leaf(large)])])
}

fn extensions(text: &str) -> Vec<Vec<u8>> {
    let clean = |ext: &str| fold(ext.trim().trim_start_matches(['*', '.']));
    text.split([';', ',']).map(clean).filter(|ext| !ext.is_empty()).collect()
}

fn number_point(text: &str) -> Option<Point> {
    text.parse().ok().map(Point::exact)
}

fn seconds_point(text: &str) -> Option<Point> {
    if text.contains(':') {
        let seconds = text.split(':').try_fold(0u64, |sum, part| sum.checked_mul(60)?.checked_add(part.parse().ok()?))?;
        return Some(Point::exact(seconds));
    }
    let digits = text.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(text.len());
    let unit = match text[digits..].to_ascii_lowercase().as_str() {
        "" | "s" | "sec" => 1,
        "m" | "min" => 60,
        "h" => 3600,
        _ => return None,
    };
    let value = (text[..digits].parse::<f64>().ok()? * unit as f64) as u64;
    Some(Point::rounded(value, unit))
}

fn size_point(text: &str) -> Option<Point> {
    const KB: u64 = 1 << 10;
    const MB: u64 = 1 << 20;
    let lower = text.to_ascii_lowercase();
    let named = match lower.as_str() {
        "empty" => return Some(Point::exact(0)),
        "tiny" => Some((1, 10 * KB)),
        "small" => Some((10 * KB, 100 * KB)),
        "medium" => Some((100 * KB, MB)),
        "large" => Some((MB, 16 * MB)),
        "huge" => Some((16 * MB, 128 * MB)),
        "gigantic" => Some((128 * MB, u64::MAX)),
        _ => None,
    };
    if let Some((from, end)) = named {
        return Some(Point::stretch(from, end));
    }
    let digits = lower.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(lower.len());
    let unit: u64 = match &lower[digits..] {
        "" | "b" => 1,
        "k" | "kb" => KB,
        "m" | "mb" => MB,
        "g" | "gb" => 1 << 30,
        "t" | "tb" => 1 << 40,
        _ => return None,
    };
    let number: f64 = lower[..digits].parse().ok()?;
    let value = (number * unit as f64) as u64;
    let step = if lower[..digits].contains('.') { unit / 10 } else { unit };
    Some(Point::rounded(value, step))
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALUES: [&str; 26] = [
        "", "0", "1", "1.5", ".", "-1", "65535", "65536", "4294967295", "4294967296", "18446744073709551614",
        "18446744073709551615", "18446744073709551616", "99999999999999999999999999", "307445734561825860:59",
        "307445734561825860:99", "1:2:3:4", "1970-01-01", "2105-12-31", "2105-12-31t23:59:59", "2106", "last99999999999",
        "last4294967295", "tomorrow", "gigantic", "\u{130}\u{130}",
    ];
    const UNITS: [&str; 9] = ["", "s", "min", "h", "d", "y", "kb", "tb", "x9999999999"];

    #[test]
    fn no_value_is_too_much_for_any_function() {
        for (name, _) in NAMES {
            for (value, unit) in VALUES.iter().flat_map(|value| UNITS.map(|unit| (value, unit))) {
                for text in [
                    format!("{name}:{value}{unit}"), format!("{name}:>{value}{unit}"), format!("{name}:<{value}{unit}"),
                    format!("{name}:<={value}{unit}"), format!("{name}:{value}{unit}..{value}{unit}"),
                ] {
                    let _ = Query::parse(&text);
                }
            }
        }
    }

    #[test]
    fn nothing_small_is_above_a_huge_value() {
        let points: [(fn(&str) -> Option<Point>, &str); 3] =
            [(number_point, "18446744073709551615"), (seconds_point, "99999999999999999999h"), (size_point, "99999999999tb")];
        for (point, text) in points {
            let above = Range::parse(&format!(">{text}"), point).unwrap();
            assert!(!above.holds(60) && above.holds(u64::MAX), "{text}");
        }
    }
}
