//! Prefix-constrained, local completion for prose in the chat composer.
//!
//! A frequency-ranked English vocabulary and authored phrases support fresh
//! sessions. A bounded vocabulary of manually typed words personalizes future
//! completions without retaining prompts.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ops::Bound;
use std::path::Path;
use std::sync::LazyLock;

use codex_config::types::HistoryPersistence;

#[path = "word_completion_store.rs"]
mod store;

const VOCABULARY: &str = include_str!("../../assets/word_completion/words.txt");
const COMMON_ENGLISH: &str = include_str!("../../assets/word_completion/moby-frequency.txt");
const ENGLISH_FREQUENCIES: &str =
    include_str!("../../assets/word_completion/english-frequency.txt");
const PHRASES: &str = include_str!("../../assets/word_completion/phrases.txt");
const MAX_DRAFT_BYTES: usize = 16 * 1024;
const MAX_WORD_BYTES: usize = 64;
const MIN_LEARNED_WORD_CHARS: usize = 4;
const MAX_LEARNED_WORD_BYTES: usize = 32;
const LOW_FREQUENCY_WEIGHT: u32 = 23;
const BIGRAM_WEIGHT: u32 = 3_600;
const TRIGRAM_WEIGHT: u32 = 5_500;
const DRAFT_WORD_WEIGHT: u32 = 2_500;

type Followers = HashMap<&'static str, u32>;

#[derive(Default)]
struct Prior {
    words: BTreeMap<&'static str, u32>,
    bigrams: HashMap<&'static str, Followers>,
    trigrams: HashMap<(&'static str, &'static str), Followers>,
}

static PRIOR: LazyLock<Prior> = LazyLock::new(|| {
    let mut prior = Prior::default();
    for line in ENGLISH_FREQUENCIES
        .lines()
        .filter(|line| !line.starts_with('#'))
    {
        let Some((word, weight)) = line.split_once(' ') else {
            panic!("embedded English frequency row must contain a word and weight: {line:?}");
        };
        let weight = weight.parse().unwrap_or_else(|error| {
            panic!("invalid embedded English frequency weight for {word:?}: {error}")
        });
        prior.words.insert(word, weight);
    }
    for (rank, word) in COMMON_ENGLISH
        .lines()
        .filter(|line| !line.starts_with('#'))
        .enumerate()
    {
        let weight = match rank {
            0..300 => 800,
            300..600 => 500,
            _ => 300,
        };
        prior
            .words
            .entry(word)
            .and_modify(|current| *current = (*current).max(weight))
            .or_insert(weight);
    }
    for line in VOCABULARY.lines().filter(|line| !line.starts_with('#')) {
        let Some((weight, words)) = line.split_once(' ') else {
            panic!("embedded seed vocabulary row must contain a weight and words: {line:?}");
        };
        let weight: u32 = weight.parse().unwrap_or_else(|error| {
            panic!("invalid embedded seed vocabulary weight in {line:?}: {error}")
        });
        let weight = if weight <= 2 {
            weight * 10
        } else {
            weight.min(8) * 100
        };
        for word in words.split_whitespace() {
            prior
                .words
                .entry(word)
                .and_modify(|current| *current = (*current).max(weight))
                .or_insert(weight);
        }
    }

    for line in PHRASES.lines().filter(|line| !line.starts_with('#')) {
        let mut earlier = None;
        let mut previous = None;
        for word in line.split_whitespace() {
            prior.words.entry(word).or_insert(LOW_FREQUENCY_WEIGHT);
            if let Some(previous) = previous {
                *prior
                    .bigrams
                    .entry(previous)
                    .or_default()
                    .entry(word)
                    .or_default() += 1;
                if let Some(earlier) = earlier {
                    *prior
                        .trigrams
                        .entry((earlier, previous))
                        .or_default()
                        .entry(word)
                        .or_default() += 1;
                }
            }
            earlier = previous;
            previous = Some(word);
        }
    }
    prior
});

#[derive(Default)]
pub(super) struct WordCompleter {
    learned: store::LearnedWords,
}

impl WordCompleter {
    pub(super) fn configure(&mut self, codex_home: &Path, persistence: HistoryPersistence) {
        self.learned.configure(codex_home, persistence);
    }

    pub(super) fn inherit(&mut self, previous: &mut Self) {
        self.learned.inherit(&mut previous.learned);
    }

    pub(super) async fn flush(&mut self) {
        self.learned.flush().await;
    }

    pub(super) fn observe_word(&mut self, word: &str) {
        if can_learn(word)
            && PRIOR
                .words
                .get(word.to_lowercase().as_str())
                .is_none_or(|&weight| weight <= LOW_FREQUENCY_WEIGHT)
        {
            self.learned.record(word);
        }
    }

    pub(super) fn predict(&self, draft_before_cursor: &str) -> Option<String> {
        let (line, token, prefix) = final_prose_token(draft_before_cursor)?;
        let prefix_chars = prefix.chars().count();
        // A lone capital begins a title-case word. Preserve explicit all-caps
        // typing once there is a second letter to distinguish it.
        let uppercase = prefix_chars > 1
            && prefix
                .chars()
                .all(|ch| !ch.is_alphabetic() || ch.is_uppercase());
        let initial = prefix.chars().next()?;
        if !uppercase && prefix[initial.len_utf8()..].chars().any(char::is_uppercase) {
            return None;
        }
        let key = prefix.to_lowercase();

        let context = line[..line.len() - token.len()]
            .rsplit(['.', '?', '!', ';', ':'])
            .next()?
            .trim_end();
        let mut previous_words = context.split_whitespace().rev().map(prose_word);
        let previous = previous_words.next().flatten().map(str::to_lowercase);
        let earlier = previous_words.next().flatten().map(str::to_lowercase);
        let bigrams = previous.as_deref().and_then(|word| PRIOR.bigrams.get(word));
        let trigrams = earlier
            .as_deref()
            .zip(previous.as_deref())
            .and_then(|pair| PRIOR.trigrams.get(&pair));

        let mut scores = HashMap::<Cow<'_, str>, u32>::new();
        for (&word, &weight) in PRIOR
            .words
            .range::<str, _>((Bound::Included(key.as_str()), Bound::Unbounded))
        {
            if !word.starts_with(&key) {
                break;
            }
            let bigram = bigrams
                .and_then(|followers| followers.get(word))
                .copied()
                .unwrap_or(0);
            let trigram = trigrams
                .and_then(|followers| followers.get(word))
                .copied()
                .unwrap_or(0);
            scores.insert(
                Cow::Borrowed(word),
                weight + BIGRAM_WEIGHT * bigram.min(4) + TRIGRAM_WEIGHT * trigram.min(4),
            );
        }

        let before = &draft_before_cursor[..draft_before_cursor.len() - prefix.len()];
        for word in prose_lines(before)
            .flatten()
            .flat_map(str::split_whitespace)
            .filter_map(prose_word)
        {
            if word.is_ascii()
                && !word
                    .get(..key.len())
                    .is_some_and(|start| start.eq_ignore_ascii_case(&key))
            {
                continue;
            }
            let word = word.to_lowercase();
            if word.starts_with(&key) {
                *scores.entry(Cow::Owned(word)).or_default() += DRAFT_WORD_WEIGHT;
            }
        }
        let mut learned_surfaces = HashMap::new();
        for (index, surface) in self.learned.recent().enumerate() {
            if surface.is_ascii()
                && !surface
                    .get(..key.len())
                    .is_some_and(|start| start.eq_ignore_ascii_case(&key))
            {
                continue;
            }
            let word = surface.to_lowercase();
            if !word.starts_with(&key) || learned_surfaces.contains_key(&word) {
                continue;
            }
            let weight = if index < 16 { 8_000 } else { 6_400 };
            let case_match = 1_200 * u32::from(surface.starts_with(prefix));
            *scores.entry(Cow::Owned(word.clone())).or_default() += weight + case_match;
            learned_surfaces.insert(word, surface);
        }

        let (word, &score) = scores
            .iter()
            .max_by(|(a, a_score), (b, b_score)| a_score.cmp(b_score).then_with(|| b.cmp(a)))?;
        let runner_up = scores
            .iter()
            .filter_map(|(other, &score)| (word != other).then_some(score))
            .max()
            .unwrap_or(0);
        let word: &str = word.as_ref();
        if word == key {
            return None;
        }
        let complete_word = scores.contains_key(key.as_str());
        // A complete word needs evidence beyond the built-in frequencies.
        // Short prefixes also require the best match to stand out against
        // both its nearest alternative and the full set of matches.
        let confident = if complete_word {
            let frequency = PRIOR.words.get(word).copied().unwrap_or(0);
            score - frequency >= 2 * DRAFT_WORD_WEIGHT && score >= 2 * runner_up
        } else if prefix_chars <= 3 {
            let share_denominator = if prefix_chars == 1 { 10 } else { 12 };
            10 * score >= 11 * runner_up
                && (learned_surfaces.contains_key(word)
                    || share_denominator * score >= scores.values().sum::<u32>())
        } else {
            4 * score >= 5 * runner_up
        };
        if !confident {
            return None;
        }
        if let Some(suffix) = learned_surfaces
            .get(word)
            .and_then(|surface| surface.strip_prefix(prefix))
        {
            return Some(suffix.to_owned());
        }
        let suffix = word.strip_prefix(&key)?;
        Some(if uppercase {
            suffix.to_uppercase()
        } else {
            suffix.to_owned()
        })
    }
}

fn final_prose_token(draft_before_token_end: &str) -> Option<(&str, &str, &str)> {
    if draft_before_token_end.len() > MAX_DRAFT_BYTES {
        return None;
    }
    let line = prose_lines(draft_before_token_end).last()??;
    let token = line.rsplit(char::is_whitespace).next()?;
    let word = token.trim_start_matches(is_opening_punctuation);
    is_prose_word(word).then_some((line, token, word))
}

pub(super) fn finished_prose_word(draft_before_boundary: &str) -> Option<&str> {
    if draft_before_boundary.len() > MAX_DRAFT_BYTES {
        return None;
    }
    let line = prose_lines(draft_before_boundary).last()??;
    let word = prose_word(line.rsplit(char::is_whitespace).next()?)?;
    can_learn(word).then_some(word)
}

pub(super) fn is_word_character(ch: char) -> bool {
    ch.is_alphabetic() || matches!(ch, '\'' | '’')
}

pub(super) fn is_closing_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '.' | ',' | '!' | '?' | ';' | ':' | ')' | ']' | '"' | '”' | '’' | '\''
    )
}

fn is_opening_punctuation(ch: char) -> bool {
    matches!(ch, '(' | '[' | '"' | '“' | '‘' | '\'')
}

fn is_prose_word(word: &str) -> bool {
    word.len() <= MAX_WORD_BYTES
        && word.starts_with(char::is_alphabetic)
        && word.chars().all(is_word_character)
}

fn can_learn(word: &str) -> bool {
    if word.len() > MAX_LEARNED_WORD_BYTES
        || word.chars().count() < MIN_LEARNED_WORD_CHARS
        || !word.ends_with(char::is_alphabetic)
    {
        return false;
    }
    let mut chars = word.chars();
    chars.next().is_some_and(char::is_alphabetic)
        && chars.all(|ch| is_word_character(ch) && !ch.is_uppercase())
}

pub(super) fn prose_word(token: &str) -> Option<&str> {
    let word = token
        .trim_start_matches(is_opening_punctuation)
        .trim_end_matches(is_closing_punctuation);
    is_prose_word(word).then_some(word)
}

#[derive(Clone, Copy)]
struct CodeFence {
    marker: u8,
    width: usize,
    quote_depth: usize,
    list_indent: usize,
}

/// Return the usable prose at the end of each line, tracking Markdown code spans.
fn prose_lines(text: &str) -> impl Iterator<Item = Option<&str>> {
    let mut fence: Option<CodeFence> = None;
    let mut inline_width = None;
    text.split('\n').map(move |mut line| {
        let mut quote_depth = 0;
        while fence.is_none_or(|open| quote_depth < open.quote_depth) {
            if line.starts_with('\t') || line.starts_with("    ") {
                break;
            }
            let Some(quoted) = line.trim_start_matches(' ').strip_prefix('>') else {
                break;
            };
            line = quoted.strip_prefix(' ').unwrap_or(quoted);
            quote_depth += 1;
        }
        if fence.is_some_and(|open| quote_depth < open.quote_depth) {
            fence = None;
        }
        let blank = line.trim().is_empty();
        if blank {
            inline_width = None;
        }
        if let Some(open) = fence.filter(|open| open.list_indent > 0) {
            let indent = line.bytes().take_while(|&byte| byte == b' ').count();
            if indent >= open.list_indent {
                line = &line[open.list_indent..];
            } else if !blank && !line.starts_with('\t') {
                fence = None;
            }
        }
        if line.starts_with('\t') || line.starts_with("    ") {
            return None;
        }
        let prose = line.trim_start();
        let mut fence_line = prose;
        if fence.is_none() {
            while let Some(body) = markdown_list_item_body(fence_line) {
                fence_line = body;
            }
        }
        if let Some(marker @ (b'`' | b'~')) = fence_line.as_bytes().first().copied() {
            let length = fence_line
                .bytes()
                .take_while(|&byte| byte == marker)
                .count();
            if length >= 3 {
                match fence {
                    None => {
                        let list_indent = if fence_line.len() < prose.len() {
                            line.len() - fence_line.len()
                        } else {
                            0
                        };
                        fence = Some(CodeFence {
                            marker,
                            width: length,
                            quote_depth,
                            list_indent,
                        });
                        inline_width = None;
                    }
                    Some(open)
                        if open.marker == marker
                            && length >= open.width
                            && fence_line[length..].trim().is_empty() =>
                    {
                        fence = None;
                    }
                    _ => {}
                }
                return None;
            }
        }
        if fence.is_some() || prose.starts_with(['/', '!', '$']) {
            return None;
        }
        prose_after_inline_code(prose, &mut inline_width)
    })
}

fn markdown_list_item_body(line: &str) -> Option<&str> {
    let after_marker = if let Some(rest) = line.strip_prefix(['-', '+', '*']) {
        rest
    } else {
        let digits = line.bytes().take_while(u8::is_ascii_digit).count();
        if !(1..=9).contains(&digits) {
            return None;
        }
        line[digits..].strip_prefix(['.', ')'])?
    };
    let body = after_marker.trim_start_matches([' ', '\t']);
    (body.len() < after_marker.len()).then_some(body)
}

fn prose_after_inline_code<'a>(line: &'a str, open_width: &mut Option<usize>) -> Option<&'a str> {
    let mut runs = line.match_indices('`').peekable();
    let mut prose_start = 0;
    while let Some((start, _)) = runs.next() {
        let mut end = start + 1;
        while runs.next_if(|(index, _)| *index == end).is_some() {
            end += 1;
        }
        let width = end - start;
        match *open_width {
            None => *open_width = Some(width),
            Some(open) if open == width => {
                *open_width = None;
                prose_start = end;
            }
            _ => {}
        }
    }
    open_width.is_none().then_some(&line[prose_start..])
}

#[cfg(test)]
#[path = "word_completion_tests.rs"]
mod tests;
