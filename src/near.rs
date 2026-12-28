use crate::index::Index;
use crate::matcher::{Matcher, Need};
use crate::query::{Node, Pred, Query, Term, terms};
use crate::search::{Search, Sort};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::Range;

const LEAST: usize = 4;
const LONG: usize = 9;
const MANY: usize = 20_000;
const SPELLINGS: usize = 3;
const RARE: usize = 20;
const OWN_WORD: usize = 10;

pub struct Similar {
    letters: Vec<char>,
    mistakes: usize,
}

fn slips(length: usize) -> usize {
    match length {
        0..LEAST => 0,
        LEAST..LONG => 1,
        _ => 2,
    }
}

impl Similar {
    pub fn new(folded: &str) -> Similar {
        let letters: Vec<char> = folded.chars().collect();
        Similar { mistakes: slips(letters.len()), letters }
    }

    pub fn need(&self) -> Need {
        let (length, parts) = (self.letters.len(), self.mistakes + 1);
        let cut = |part: usize| length * part / parts;
        let text = |letters: &[char]| Need::Text(letters.iter().collect::<String>().into_bytes());
        let whole = (0..parts).map(|part| text(&self.letters[cut(part)..cut(part + 1)]));
        let swapped = (1..parts).map(|part| {
            let mut letters = self.letters[cut(part - 1)..=cut(part)].to_vec();
            let last = letters.len() - 1;
            letters.swap(last - 1, last);
            text(&letters)
        });
        Need::one(whole.chain(swapped).collect())
    }

    pub fn closest(&self, text: &str) -> Option<(usize, Range<usize>)> {
        let word = &self.letters;
        let (&first, &last) = (word.first()?, word.last()?);
        let least = word.len() - self.mistakes;
        if text.len() < least {
            return None;
        }
        let letters: Vec<(usize, char)> = text.char_indices().collect();
        let end_of = |place: usize| letters.get(place).map_or(text.len(), |letter| letter.0);
        let mut best: Option<(usize, Range<usize>)> = None;
        for start in 0..(letters.len() + 1).saturating_sub(least) {
            let here = letters[start].1;
            let is_swapped = word.get(1) == Some(&here) && letters.get(start + 1).is_some_and(|next| next.1 == first);
            if here != first && !is_swapped {
                continue;
            }
            let reach = &letters[start..letters.len().min(start + word.len() + self.mistakes)];
            let mut before: Vec<usize> = Vec::new();
            let mut row: Vec<usize> = (0..=word.len()).collect();
            for (at, &(_, letter)) in reach.iter().enumerate() {
                let mut next = vec![at + 1; word.len() + 1];
                for (column, &wanted) in word.iter().enumerate() {
                    let change = row[column] + (letter != wanted) as usize;
                    next[column + 1] = change.min(row[column + 1] + 1).min(next[column] + 1);
                    if at > 0 && column > 0 && letter == word[column - 1] && reach[at - 1].1 == wanted {
                        next[column + 1] = next[column + 1].min(before[column - 1] + 1);
                    }
                }
                before = std::mem::replace(&mut row, next);
                let mistakes = row[word.len()];
                let ends_well = letter == last
                    || at > 0 && word.len() > 1 && letter == word[word.len() - 2] && reach[at - 1].1 == last;
                let from = letters[start].0;
                let is_better = |best: &(usize, Range<usize>)| {
                    mistakes < best.0 || mistakes == best.0 && best.1.start == from
                };
                if ends_well && mistakes <= self.mistakes && best.as_ref().is_none_or(is_better) {
                    best = Some((mistakes, from..end_of(start + at + 1)));
                }
            }
        }
        best
    }
}

fn hits(index: &Index, text: &str) -> usize {
    let query = Query::parse(text).and_then(|query| query.bind(index));
    query.map_or(0, |query| Search::new(index, &query).total())
}

fn digits(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().filter(char::is_ascii_digit)
}

fn corrected(index: &Index, word: &str) -> Vec<String> {
    let is_word = word.chars().all(char::is_alphanumeric) && word.chars().filter(|c| c.is_alphabetic()).count() >= LEAST;
    if !is_word || hits(index, word) > 0 {
        return Vec::new();
    }
    let folded = String::from_utf8_lossy(&crate::fold::fold(word)).into_owned();
    let similar = Similar::new(&folded);
    let matcher = Matcher::similar(&folded);
    let node = Node::Leaf(Pred::Text { matcher, path: false });
    let query = Query { node, content: Vec::new(), words: Vec::new(), limit: None };
    let mut spellings: HashMap<String, (usize, usize)> = HashMap::new();
    let mut buffer = Vec::new();
    for id in Search::new(index, &query).page(Sort::Relevance, false, 0, MANY) {
        let Ok(name) = std::str::from_utf8(index.folded(id, &mut buffer)) else { continue };
        let Some((mistakes, place)) = similar.closest(name) else { continue };
        if !digits(&name[place.clone()]).eq(digits(&folded)) {
            continue;
        }
        let is_letter = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
        let is_own = !is_letter(name[..place.start].chars().next_back()) && !is_letter(name[place.end..].chars().next());
        let (_, weight) = spellings.entry(name[place].to_string()).or_insert((mistakes, 0));
        *weight += if is_own { OWN_WORD } else { 1 };
    }
    let mut spellings: Vec<_> = spellings.into_iter().map(|(text, (mistakes, weight))| (mistakes, Reverse(weight), text)).collect();
    spellings.sort();
    let Some((least, Reverse(most), _)) = spellings.first().cloned() else { return Vec::new() };
    let is_common = |item: &(usize, Reverse<usize>, String)| item.0 == least && item.1.0 * RARE >= most;
    spellings.into_iter().filter(is_common).take(SPELLINGS).map(|item| item.2).collect()
}

fn rebuilt(text: &str, terms: &[Term], change: impl Fn(usize, &Term) -> String) -> String {
    let (mut out, mut at) = (String::new(), 0);
    for (number, term) in terms.iter().enumerate() {
        out.push_str(&text[at..term.place.start]);
        out.push_str(&change(number, term));
        at = term.place.end;
    }
    out + &text[at..]
}

pub fn instead(index: &Index, text: &str) -> Option<(String, String)> {
    let found = terms(text);
    let spelled: Vec<Vec<String>> = found.iter().map(|term| corrected(index, &term.text)).collect();
    let respelled = |prefix: &str| {
        rebuilt(text, &found, |at, term| match spelled[at].as_slice() {
            [] => format!("{prefix}{}", &text[term.place.clone()]),
            words => {
                let quoted: Vec<String> = words.iter().map(|word| format!("{prefix}\"{word}\"")).collect();
                format!("<{}>", quoted.join("|"))
            }
        })
    };
    let shown: Vec<String> = spelled.iter().filter(|words| !words.is_empty()).map(|words| words.join(" or ")).collect();
    let (shown, closer) = (shown.join(", "), respelled(""));
    if !shown.is_empty() && hits(index, &closer) > 0 {
        return Some((closer, format!("nothing matches exactly; showing {shown}")));
    }
    let above = respelled("path:");
    let is_found = !found.is_empty() && hits(index, &above) > 0;
    let spelling = if shown.is_empty() { shown } else { format!(" for {shown}") };
    is_found.then(|| (above, format!("no name matches; showing matches in the path{spelling}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_similar_word_starts_and_ends_alike() {
        let close = |word: &str, text: &str| Similar::new(word).closest(text).map(|(slips, place)| (slips, text[place].to_string()));
        assert_eq!(close("invoce", "my invoice.pdf"), Some((1, "invoice".into())));
        assert_eq!(close("reciept", "receipt"), Some((1, "receipt".into())));
        assert_eq!(close("tset", "a test"), Some((1, "test".into())));
        assert_eq!(close("tset", "a set"), None);
        assert_eq!(close("screnshto", "screenshot 1.png"), Some((2, "screenshot".into())));
        assert_eq!(close("uber", "über"), None);
        assert_eq!(close("cat", "cut"), None);
    }

    #[test]
    fn what_is_similar_contains_what_is_needed() {
        fn has(need: &Need, text: &str) -> bool {
            match need {
                Need::Text(part) => text.contains(std::str::from_utf8(part).unwrap()),
                Need::One(needs) => needs.iter().any(|need| has(need, text)),
                _ => true,
            }
        }
        for word in ["abcd", "abcde", "abcdefgh", "abcdefghi", "abcdefghijkl"] {
            let similar = Similar::new(word);
            let need = similar.need();
            let mut texts = vec![word.to_string()];
            for _ in 0..slips(word.len()) {
                texts = texts.iter().flat_map(|text| damaged(text)).collect();
                texts.sort();
                texts.dedup();
            }
            for text in texts.iter().filter(|text| similar.closest(text).is_some()) {
                assert!(has(&need, text), "{word} is similar to {text}");
            }
        }
    }

    fn damaged(text: &str) -> Vec<String> {
        let letters: Vec<char> = text.chars().collect();
        let mut out = vec![text.to_string()];
        for at in 0..letters.len() {
            let mut without = letters.clone();
            without.remove(at);
            let mut other = letters.clone();
            other[at] = 'z';
            let mut more = letters.clone();
            more.insert(at, 'z');
            let mut swapped = letters.clone();
            if at > 0 {
                swapped.swap(at - 1, at);
            }
            out.extend([without, other, more, swapped].map(|letters| letters.into_iter().collect::<String>()));
        }
        out
    }
}
