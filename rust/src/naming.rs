//! Automatic names and topics from transcript text.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Clone, PartialEq)]
pub struct Phrase {
    /// Natural phrase casing, with capitals retained for names and acronyms.
    pub text: String,
    pub weight: f32,
}

pub(crate) struct LocatedPhrase {
    pub(crate) phrase: Phrase,
    pub(crate) key: String,
    pub(crate) first_turn: usize,
    pub(crate) other_turns: Vec<usize>,
}

pub fn key_phrases<'a>(texts: impl IntoIterator<Item = &'a str>, limit: usize) -> Vec<Phrase> {
    let mut phrases: Vec<_> = extract::<false>(texts, limit)
        .into_iter()
        .map(|item| item.phrase)
        .collect();
    if let Some(first) = phrases.first_mut()
        && first.text.chars().next().is_some_and(char::is_lowercase)
    {
        first.text = sentence_case(&first.text);
    }
    phrases
}

fn excluded(word: &str) -> bool {
    matches!(
        word,
        "about"
            | "actually"
            | "again"
            | "all"
            | "also"
            | "am"
            | "an"
            | "and"
            | "any"
            | "are"
            | "as"
            | "at"
            | "be"
            | "because"
            | "been"
            | "being"
            | "but"
            | "by"
            | "can"
            | "could"
            | "did"
            | "do"
            | "does"
            | "doing"
            | "done"
            | "down"
            | "each"
            | "either"
            | "else"
            | "enough"
            | "even"
            | "ever"
            | "every"
            | "fine"
            | "for"
            | "from"
            | "get"
            | "gets"
            | "go"
            | "going"
            | "good"
            | "got"
            | "had"
            | "has"
            | "have"
            | "having"
            | "he"
            | "hello"
            | "her"
            | "here"
            | "hey"
            | "him"
            | "his"
            | "hmm"
            | "how"
            | "huh"
            | "if"
            | "in"
            | "into"
            | "is"
            | "it"
            | "its"
            | "just"
            | "kind"
            | "know"
            | "let"
            | "like"
            | "literally"
            | "lot"
            | "lots"
            | "many"
            | "may"
            | "maybe"
            | "me"
            | "mean"
            | "might"
            | "more"
            | "much"
            | "must"
            | "my"
            | "nah"
            | "need"
            | "neither"
            | "never"
            | "no"
            | "nor"
            | "not"
            | "now"
            | "of"
            | "off"
            | "oh"
            | "ok"
            | "okay"
            | "on"
            | "once"
            | "one"
            | "only"
            | "or"
            | "other"
            | "our"
            | "out"
            | "over"
            | "please"
            | "pretty"
            | "really"
            | "right"
            | "said"
            | "say"
            | "see"
            | "she"
            | "should"
            | "so"
            | "some"
            | "something"
            | "sort"
            | "stuff"
            | "such"
            | "sure"
            | "take"
            | "tell"
            | "than"
            | "that"
            | "the"
            | "their"
            | "them"
            | "then"
            | "there"
            | "these"
            | "they"
            | "thing"
            | "things"
            | "think"
            | "this"
            | "those"
            | "though"
            | "through"
            | "to"
            | "too"
            | "uh"
            | "uhh"
            | "um"
            | "umm"
            | "under"
            | "until"
            | "up"
            | "us"
            | "very"
            | "want"
            | "was"
            | "way"
            | "we"
            | "well"
            | "were"
            | "what"
            | "whatever"
            | "when"
            | "where"
            | "whether"
            | "which"
            | "who"
            | "whom"
            | "whose"
            | "why"
            | "will"
            | "with"
            | "without"
            | "would"
            | "yeah"
            | "yep"
            | "yes"
            | "you"
            | "your"
            | "yup"
            | "mm"
            | "mhm"
            | "make"
            | "makes"
            | "include"
            | "includes"
            | "included"
            | "including"
            | "zero"
            | "two"
            | "three"
            | "four"
            | "five"
            | "six"
            | "seven"
            | "eight"
            | "nine"
            | "ten"
            | "eleven"
            | "twelve"
            | "thirteen"
            | "fourteen"
            | "fifteen"
            | "sixteen"
            | "seventeen"
            | "eighteen"
            | "nineteen"
            | "twenty"
            | "thirty"
            | "forty"
            | "fifty"
            | "sixty"
            | "seventy"
            | "eighty"
            | "ninety"
            | "hundred"
            | "thousand"
            | "million"
            | "billion"
    )
}

fn lexical_word(token: &str) -> Option<&str> {
    if let Some((root, ending)) = token.rsplit_once(['\'', '’']) {
        if ending.eq_ignore_ascii_case("s") {
            return Some(root);
        }
        if ["t", "d", "ll", "m", "re", "ve"]
            .iter()
            .any(|s| ending.eq_ignore_ascii_case(s))
        {
            return None;
        }
    }
    Some(token)
}

fn lower(word: &str) -> Cow<'_, str> {
    if word.chars().any(char::is_uppercase) {
        Cow::Owned(word.to_lowercase())
    } else {
        Cow::Borrowed(word)
    }
}

// A small English stemmer for grouping frequent speech variants, not for display.
fn stem(word: &str) -> Cow<'_, str> {
    if !word.bytes().all(|b| b.is_ascii_lowercase()) {
        return Cow::Borrowed(word);
    }
    let mut base = word;
    if word.len() >= 5
        && let Some(root) = word.strip_suffix("ies")
    {
        return Cow::Owned(format!("{root}y"));
    }
    if word.len() >= 5
        && let Some(root) = word.strip_suffix("es")
        && ["ch", "sh", "ss", "x", "z"]
            .iter()
            .any(|suffix| root.ends_with(suffix))
    {
        base = root;
    } else if word.len() >= 4
        && let Some(root) = word.strip_suffix('s')
        && !["ss", "us", "is", "ics", "news"]
            .iter()
            .any(|suffix| word.ends_with(suffix))
    {
        base = root;
    }
    if let Some(root) = base.strip_suffix("ing").or_else(|| base.strip_suffix("ed"))
        && root.len() >= 3
        && root.bytes().any(vowel)
    {
        base = root;
        let bytes = root.as_bytes();
        let last = bytes[bytes.len() - 1];
        if last == bytes[bytes.len() - 2]
            && matches!(last, b'b' | b'd' | b'g' | b'm' | b'n' | b'p' | b'r' | b't')
        {
            base = &root[..root.len() - 1];
        }
    }
    if let Some(root) = base.strip_suffix('e')
        && root.len() >= 3
        && root.len() - root.trim_end_matches(|c: char| !vowel(c as u8)).len() == 1
    {
        base = root;
    }
    Cow::Borrowed(base)
}

fn vowel(b: u8) -> bool {
    matches!(b, b'a' | b'e' | b'i' | b'o' | b'u' | b'y')
}

#[derive(Default)]
struct WordCase<'a> {
    brand: Option<&'a str>,
    acronym: Option<&'a str>,
    proper: Option<&'a str>,
    lowercase_count: usize,
    proper_count: usize,
    acronym_count: usize,
}

impl<'a> WordCase<'a> {
    fn observe(&mut self, word: &'a str, sentence_start: bool) {
        let mut chars = word.chars();
        let initial = chars.next().is_some_and(char::is_uppercase);
        let internal = chars.any(char::is_uppercase);
        if internal && word.chars().any(char::is_lowercase) {
            self.brand = Some(word);
        } else if internal {
            self.acronym = Some(word);
            self.acronym_count += 1;
        } else if initial && !sentence_start {
            self.proper = Some(word);
            self.proper_count += 1;
        } else if !initial {
            self.lowercase_count += 1;
        }
    }

    fn render(&self, out: &mut String, word: &str) {
        let folded = lower(word);
        let exact = self
            .brand
            .or(self
                .acronym
                .filter(|_| self.acronym_count > self.lowercase_count + self.proper_count))
            .or(self
                .proper
                .filter(|_| self.proper_count > self.lowercase_count));
        if let Some(exact) = exact {
            if lower(exact) == folded {
                out.push_str(exact);
                return;
            }
            push_sentence_case(out, &folded);
        } else {
            out.push_str(&folded);
        }
    }
}

type Key = [usize; 3]; // Word IDs start at one; zero pads short phrases.

struct Candidate<'a> {
    first: usize,
    last: usize,
    other_turns: Vec<usize>,
    turns: usize,
    count: usize,
    span: &'a str,
}

impl Candidate<'_> {
    fn score(&self, len: usize) -> f32 {
        let length = match len {
            1 => 1.0,
            2 => 2.1,
            _ if self.turns > 1 => 2.4,
            _ => 1.8,
        };
        7.0 * (self.turns - 1) as f32 + length + 0.12 * (self.count - self.turns).min(6) as f32
    }
}

pub(crate) fn located_phrases<'a>(
    texts: impl IntoIterator<Item = &'a str>,
    limit: usize,
) -> Vec<LocatedPhrase> {
    extract::<true>(texts, limit)
}

fn extract<'a, const LOCATIONS: bool>(
    texts: impl IntoIterator<Item = &'a str>,
    limit: usize,
) -> Vec<LocatedPhrase> {
    if limit == 0 {
        return Vec::new();
    }
    let mut ids = HashMap::<Cow<'a, str>, usize>::new();
    let mut cases = vec![WordCase::default()];
    let mut candidates = HashMap::<Key, Candidate<'a>>::new();
    for (turn, text) in texts.into_iter().enumerate() {
        let mut recent = [(0, 0); 3];
        let mut n = 0;
        let mut last_end = 0;
        for (start, token) in text.unicode_word_indices() {
            let gap = &text[last_end..start];
            let sentence_start = last_end == 0 || gap.contains(['.', '!', '?']);
            last_end = start + token.len();
            if !gap.chars().all(char::is_whitespace) {
                n = 0;
            }
            let Some(word) = lexical_word(token) else {
                n = 0;
                continue;
            };
            let folded = lower(word);
            if excluded(&folded)
                || (if word.is_ascii() {
                    word.len() < 2
                } else {
                    word.graphemes(true).nth(1).is_none()
                })
                || !word.chars().any(char::is_alphabetic)
            {
                n = 0;
                continue;
            }
            let stemmed = stem(&folded);
            let id = match ids.get(stemmed.as_ref()) {
                Some(&id) => id,
                None => {
                    let id = cases.len();
                    let key = match (&folded, stemmed) {
                        (_, Cow::Owned(key)) => Cow::Owned(key),
                        (Cow::Borrowed(raw), Cow::Borrowed(key)) => {
                            Cow::Borrowed(&raw[..key.len()])
                        }
                        (Cow::Owned(_), Cow::Borrowed(key)) => Cow::Owned(key.into()),
                    };
                    ids.insert(key, id);
                    cases.push(WordCase::default());
                    id
                }
            };
            cases[id].observe(word, sentence_start);
            if n > 0 && recent[0].0 == id {
                n = 1;
                recent[0].1 = start;
                continue;
            }
            recent.rotate_right(1);
            recent[0] = (id, start);
            n = (n + 1).min(recent.len());
            let end = start + word.len();
            let mut key = [0; 3];
            for i in 0..n {
                let (part, first) = recent[i];
                if key[..i].contains(&part) {
                    break;
                }
                key[..=i].rotate_right(1);
                key[0] = part;
                let span = &text[first..end];
                let count = candidates.entry(key).or_insert(Candidate {
                    first: turn,
                    last: turn,
                    turns: 1,
                    other_turns: Vec::new(),
                    count: 0,
                    span,
                });
                count.count += 1;
                if count.last != turn {
                    count.last = turn;
                    count.turns += 1;
                    if LOCATIONS {
                        count.other_turns.push(turn);
                    }
                }
            }
            if end != last_end {
                n = 0; // A contraction or possessive ends the phrase.
            }
        }
    }
    let words = if LOCATIONS {
        let mut words = vec![""; cases.len()];
        for (word, &id) in &ids {
            words[id] = word;
        }
        words
    } else {
        Vec::new()
    };
    let mut ranked: Vec<_> = candidates
        .into_iter()
        .map(|(key, item)| {
            let len = key.iter().take_while(|&&id| id != 0).count();
            (item.score(len), key, len, item)
        })
        .collect();
    // Word IDs are assigned in speech order, so ties do not depend on the hash table's seed.
    ranked.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut covered = HashSet::new();
    let mut chosen_words = HashMap::<usize, usize>::new();
    let mut phrases = Vec::with_capacity(limit.min(ranked.len()));
    for (weight, key, len, item) in ranked {
        if covered.contains(&key)
            || key[..len].iter().any(|id| {
                chosen_words
                    .get(id)
                    .is_some_and(|&turns| turns > item.turns)
            })
        {
            continue;
        }
        let mut text = String::new();
        let mut identity = String::new();
        for (word, id) in item.span.unicode_words().zip(key[..len].iter().copied()) {
            if !text.is_empty() {
                text.push(' ');
                if LOCATIONS {
                    identity.push(' ');
                }
            }
            cases[id].render(&mut text, word);
            if LOCATIONS {
                identity.push_str(words[id]);
            }
            // A recurring word such as "review" still belongs to distinct topics
            // ("budget review", "design review"). Only a stronger phrase excludes weaker runs.
            if len > 1 {
                chosen_words.insert(id, item.turns);
            }
        }
        phrases.push(LocatedPhrase {
            phrase: Phrase { text, weight },
            key: identity,
            first_turn: item.first,
            other_turns: item.other_turns,
        });
        if phrases.len() == limit {
            break;
        }
        for start in 0..len {
            for end in start + 1..=len {
                let mut sub = [0; 3];
                sub[..end - start].copy_from_slice(&key[start..end]);
                covered.insert(sub);
            }
        }
    }
    phrases
}

fn push_sentence_case(out: &mut String, text: &str) {
    let mut chars = text.chars();
    if let Some(first) = chars.next() {
        if first.is_lowercase()
            && chars
                .clone()
                .take_while(|c| !c.is_whitespace())
                .any(char::is_uppercase)
        {
            out.push_str(text);
            return;
        }
        out.extend(first.to_uppercase());
        out.push_str(chars.as_str());
    }
}

pub(crate) fn sentence_case(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    push_sentence_case(&mut result, text);
    result
}

pub fn title(phrases: &[Phrase]) -> Option<String> {
    title_from(phrases)
}

pub(crate) fn title_from<'a>(phrases: impl IntoIterator<Item = &'a Phrase>) -> Option<String> {
    const MAX: usize = 60;
    let mut result = String::new();
    let mut count = 0;
    let mut minimum = f32::NEG_INFINITY;
    for phrase in phrases {
        // Do not pad a strong recurring theme with incidental words from a single passage.
        if !result.is_empty() && phrase.weight < minimum {
            break;
        }
        let text = phrase.text.trim_matches(|c: char| {
            c.is_whitespace()
                || c.is_ascii_punctuation()
                || matches!(c, '“' | '”' | '’' | '…' | '。' | '！' | '？' | '–' | '—')
        });
        if !text.chars().any(char::is_alphanumeric) {
            continue;
        }
        if result.is_empty() {
            let prefix = text
                .grapheme_indices(true)
                .nth(MAX)
                .map_or(text, |(at, _)| {
                    let head = &text[..at];
                    head.rsplit_once(' ').map_or(head, |(words, _)| words)
                });
            push_sentence_case(&mut result, prefix);
            minimum = phrase.weight * 0.5;
        } else if result.graphemes(true).count() + 2 + text.graphemes(true).count() <= MAX {
            result.push_str(", ");
            result.push_str(text);
        } else {
            continue;
        }
        count += 1;
        if count == 3 {
            break;
        }
    }
    (!result.is_empty()).then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_groups_use_the_first_real_passage_and_are_deterministic() {
        let turns = [
            "um BUDGET review, the teams hired",
            "Yeah, Budget reviews and teams hiring.",
            "the budgets reviewed, and team hire",
        ];
        let rows = located_phrases(turns, 8);
        assert_eq!(rows[0].key, "budget review");
        assert_eq!(rows[0].first_turn, 0);
        assert_eq!(rows[0].other_turns, [1, 2]);
        assert_eq!(
            title(&key_phrases(turns, 1)).as_deref(),
            Some("Budget review")
        );
        assert_eq!(rows.iter().filter(|p| p.key.contains("budget")).count(), 1);
        assert!(
            rows.iter()
                .any(|p| p.key == "team hir" && p.phrase.weight > 15.0)
        );
        let phrases = key_phrases(turns, 8);
        assert_eq!(key_phrases(turns, 8), phrases);
        assert!(
            phrases
                .windows(2)
                .all(|pair| pair[0].weight >= pair[1].weight)
        );
    }

    #[test]
    fn recurring_phrases_outrank_fluent_one_off_runs_and_fillers() {
        let phrases = key_phrases(
            [
                "okay um you know 2026 12.5 a I yeah, glorious copper rooftops",
                "budget review. budget review.",
                "We need a budget review.",
                "The budget review is today.",
            ],
            6,
        );
        assert_eq!(title(&phrases[..1]).as_deref(), Some("Budget review"));
        assert!(phrases.iter().all(|p| !p.text.contains(char::is_numeric)));
        assert!(
            key_phrases(
                ["e e\u{301} 123 um okay yeah, I mean, you know, don't, we've"],
                6
            )
            .is_empty()
        );
        assert_eq!(key_phrases(["rock’n’roll"], 1)[0].text, "Rock’n’roll");
    }

    #[test]
    fn unicode_with_proper_names_keeps_capitals_and_title_is_short() {
        let phrases = key_phrases(
            [
                "We need a budget review and hiring plan for Northwind. NASA will join.",
                "The budget review and hiring plan are for Northwind. NASA will join.",
                "Budget review before the hiring plan.",
                "The budget review includes a café and cafe\u{301}.",
            ],
            12,
        );
        assert_eq!(
            title(&phrases).as_deref(),
            Some("Budget review, hiring plan")
        );
        assert!(phrases.iter().any(|p| p.text == "Northwind"));
        assert!(phrases.iter().any(|p| p.text.contains("NASA")));
        assert!(phrases.iter().any(|p| p.text.contains("cafe\u{301}")));
        let long = [Phrase {
            text: format!("É{}.", "t".repeat(90)),
            weight: 1.0,
        }];
        assert_eq!(title(&long).unwrap().chars().count(), 60);
        assert_eq!(
            title(&key_phrases(["cafe\u{301}"], 1)).as_deref(),
            Some("Cafe\u{301}")
        );
        assert_eq!(title(&key_phrases(["iOS"], 1)).as_deref(), Some("iOS"));
        assert_eq!(title(&key_phrases(["", "uh okay"], 3)), None);
    }

    #[test]
    fn thirty_thousand_word_transcript() {
        let turns: Vec<_> = (0..1000)
            .map(|i| format!(
                "Budget review and hiring plans are being discussed. q{i} estimate r{i} timeline z{i}. \
                 Then the transport network and the calendar conflict and the venue booking need \
                 approval. Yeah okay, budget review."
            ))
            .collect();
        let start = std::time::Instant::now();
        let phrases = key_phrases(turns.iter().map(String::as_str), 8);
        let elapsed = start.elapsed();
        eprintln!(
            "{} words ranked in {elapsed:?}",
            turns
                .iter()
                .map(|t| t.split_whitespace().count())
                .sum::<usize>()
        );
        assert_eq!(title(&phrases[..1]).as_deref(), Some("Budget review"));
        if !cfg!(debug_assertions) {
            assert!(
                elapsed < std::time::Duration::from_millis(100),
                "{elapsed:?}"
            );
        }
    }
}
