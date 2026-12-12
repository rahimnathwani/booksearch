//! Query matching: case- and diacritic-insensitive substring search, ranked so that
//! matches in the title beat matches elsewhere.

use std::ops::Range;
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

/// Append the search form of `c` to `out`: lowercase, diacritics removed, whitespace and
/// `_` as a plain space, apostrophes dropped ("O’Brien" matches "obrien").
///
/// Folding is per char, so the folded form of a prefix is a prefix of the folded whole.
/// The incremental filter in `App` depends on that.
fn fold_char(c: char, out: &mut String) {
    match c {
        '_' => out.push(' '),
        '\'' | '’' => {}
        c if c.is_whitespace() => out.push(' '),
        c if c.is_ascii() => out.push(c.to_ascii_lowercase()),
        c => {
            for d in c.to_lowercase().flat_map(|l| l.nfd()) {
                match d {
                    // Letters that NFD leaves whole but people type without the stroke.
                    'ø' => out.push('o'),
                    'ł' => out.push('l'),
                    'đ' => out.push('d'),
                    'ı' => out.push('i'),
                    'æ' => out.push_str("ae"),
                    'œ' => out.push_str("oe"),
                    'ß' => out.push_str("ss"),
                    d if is_combining_mark(d) => {}
                    d => out.push(d),
                }
            }
        }
    }
}

pub fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    s.chars().for_each(|c| fold_char(c, &mut out));
    out
}

/// What a query is matched against: a book's folded title, author and file name.
#[derive(Debug, Clone, Default)]
pub struct Haystack {
    /// `title \n author \n file name`, folded. Folding leaves no `\n` inside a field, and
    /// `\n` sorts before any printable char, so comparing this orders by title, then author.
    text: String,
    title_len: usize,
}

impl Haystack {
    pub fn new(title: &str, author: &str, file_name: &str) -> Self {
        let mut text = fold(title);
        let title_len = text.len();
        for field in [author, file_name] {
            text.push('\n');
            text.push_str(&fold(field));
        }
        Self { text, title_len }
    }

    pub fn sort_key(&self) -> &str {
        &self.text
    }
}

/// A filter string split into whitespace-separated terms; a book matches when it contains
/// every term.
#[derive(Debug, Clone, Default)]
pub struct Query {
    terms: Vec<String>,
}

impl Query {
    pub fn parse(filter: &str) -> Self {
        Self {
            terms: fold(filter)
                .split(' ')
                .filter(|t| !t.is_empty())
                .map(String::from)
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    /// `None` if some term is missing from `hay`; otherwise a rank where lower is better.
    pub fn rank(&self, hay: &Haystack) -> Option<u32> {
        self.terms.iter().map(|t| term_rank(hay, t)).sum()
    }

    /// Byte ranges of `text` that match a term, merged and in order, for highlighting.
    pub fn highlights(&self, text: &str) -> Vec<Range<usize>> {
        if self.terms.is_empty() {
            return Vec::new();
        }
        // Fold `text`, remembering which original char each folded byte came from.
        let mut folded = String::with_capacity(text.len());
        let mut origin: Vec<Range<usize>> = Vec::with_capacity(text.len());
        for (i, c) in text.char_indices() {
            fold_char(c, &mut folded);
            origin.resize(folded.len(), i..i + c.len_utf8());
        }
        let mut ranges: Vec<Range<usize>> = self
            .terms
            .iter()
            .flat_map(|t| folded.match_indices(t.as_str()))
            .map(|(pos, m)| origin[pos].start..origin[pos + m.len() - 1].end)
            .collect();
        ranges.sort_by_key(|r| r.start);
        let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
        for r in ranges {
            match merged.last_mut() {
                Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
                _ => merged.push(r),
            }
        }
        merged
    }
}

/// 0: the title starts with the term. 1: a word in the title starts with it.
/// 2: it is inside a word of the title. 3: only the author or file name has it.
fn term_rank(hay: &Haystack, term: &str) -> Option<u32> {
    let mut best = None;
    for (pos, _) in hay.text.match_indices(term) {
        let rank = if pos >= hay.title_len {
            3
        } else if pos == 0 {
            0
        } else if hay.text[..pos]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
        {
            2
        } else {
            1
        };
        best = Some(best.map_or(rank, |b: u32| b.min(rank)));
        if rank <= 1 || pos >= hay.title_len {
            break; // Later occurrences can't do better.
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rank(title: &str, author: &str, filter: &str) -> Option<u32> {
        Query::parse(filter).rank(&Haystack::new(title, author, "file.epub"))
    }

    #[test]
    fn folds_case_diacritics_and_punctuation() {
        assert_eq!(fold("Brontë"), "bronte");
        assert_eq!(fold("García MÁRQUEZ"), "garcia marquez");
        assert_eq!(fold("Søren Kierkegaard"), "soren kierkegaard");
        assert_eq!(fold("Straße"), "strasse");
        assert_eq!(fold("O’Brien's_notes"), "obriens notes");
        assert_eq!(fold("a\tb\nc"), "a b c");
    }

    #[test]
    fn every_term_must_match_somewhere() {
        assert!(rank("Dune", "Frank Herbert", "dune herb").is_some());
        assert!(rank("Dune", "Frank Herbert", "dune asimov").is_none());
        assert!(rank("Dune", "Frank Herbert", "file").is_some());
        assert_eq!(rank("Dune", "Frank Herbert", "  "), Some(0));
    }

    #[test]
    fn title_matches_rank_above_other_matches() {
        let start = rank("King Lear", "William Shakespeare", "king").unwrap();
        let word = rank("The Once and Future King", "T. H. White", "king").unwrap();
        let inside = rank("Viking Age", "Someone", "king").unwrap();
        let author = rank("It", "Stephen King", "king").unwrap();
        assert!(start < word && word < inside && inside < author);
    }

    #[test]
    fn best_occurrence_in_title_counts() {
        // "art" is inside "Smart" first, but also starts the word "Art".
        assert_eq!(rank("Smart Art", "", "art"), Some(1));
    }

    #[test]
    fn highlights_map_back_to_original_text() {
        let q = Query::parse("bronte wuth");
        let text = "Wuthering Heights — Emily Brontë";
        let got: Vec<&str> = q.highlights(text).into_iter().map(|r| &text[r]).collect();
        assert_eq!(got, ["Wuth", "Brontë"]);
        // A folded char that expands ("ß" to "ss") or vanishes ("’") still maps cleanly.
        let text = "Die Straße, O’Brien";
        let q = Query::parse("strasse obrien");
        let got: Vec<&str> = q.highlights(text).into_iter().map(|r| &text[r]).collect();
        assert_eq!(got, ["Straße", "O’Brien"]);
    }

    #[test]
    fn overlapping_highlights_merge() {
        let q = Query::parse("dun une");
        assert_eq!(q.highlights("Dune"), vec![0..4]);
        assert!(Query::parse("").highlights("Dune").is_empty());
    }
}
