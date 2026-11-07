use std::{
    ops::Range,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use eframe::egui;

static DICTIONARY: OnceLock<Result<spellbook::Dictionary, String>> = OnceLock::new();
static STARTED: AtomicBool = AtomicBool::new(false);

fn dictionary() -> &'static Result<spellbook::Dictionary, String> {
    DICTIONARY.get_or_init(|| {
        spellbook::Dictionary::new(
            include_str!("../../../assets/spelling/pt-BR/index.aff"),
            include_str!("../../../assets/spelling/pt-BR/index.dic"),
        )
        .map_err(|error| error.to_string())
    })
}

pub fn initialize(ctx: &egui::Context) {
    if !STARTED.swap(true, Ordering::Relaxed) {
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = dictionary();
            ctx.request_repaint();
        });
    }
}

pub fn ready() -> bool {
    DICTIONARY.get().is_some_and(Result::is_ok)
}
pub fn failed() -> bool {
    DICTIONARY.get().is_some_and(Result::is_err)
}

pub fn correct(word: &str) -> bool {
    DICTIONARY
        .get()
        .and_then(|dict| dict.as_ref().ok())
        .is_none_or(|dict| dict.check(word))
}

pub fn suggestions(word: &str) -> Vec<String> {
    let mut suggestions = Vec::new();
    if word.chars().count() <= 48
        && let Some(Ok(dict)) = DICTIONARY.get()
    {
        dict.suggester()
            .with_ngram_suggestions(false)
            .suggest(word, &mut suggestions);
    }
    suggestions.truncate(5);
    suggestions
}

pub fn words(text: &str) -> Vec<Range<usize>> {
    let mut words = Vec::new();
    let mut offset = 0;
    for token in text.split_inclusive(char::is_whitespace) {
        let count = token.chars().count();
        if !token.contains("://") && !token.contains('@') && !token.starts_with("www.") {
            let mut start = None;
            for (index, character) in token.chars().chain(std::iter::once(' ')).enumerate() {
                if character.is_alphabetic() {
                    start.get_or_insert(index);
                } else if let Some(start) = start.take()
                    && index - start > 1
                    && index - start <= 48
                {
                    words.push(offset + start..offset + index);
                }
            }
        }
        offset += count;
    }
    words
}

pub fn word_at(text: &str, cursor: usize) -> Option<Range<usize>> {
    let words = words(text);
    words
        .iter()
        .find(|word| word.contains(&cursor))
        .or_else(|| words.iter().find(|word| word.end == cursor))
        .cloned()
}

pub fn slice(text: &str, range: Range<usize>) -> &str {
    let start = text
        .char_indices()
        .nth(range.start)
        .map_or(text.len(), |(index, _)| index);
    let end = text
        .char_indices()
        .nth(range.end)
        .map_or(text.len(), |(index, _)| index);
    &text[start..end.max(start)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portuguese_dictionary_checks_accents_and_suggests_corrections() {
        assert!(dictionary().is_ok());
        assert!(correct("mensagem"));
        assert!(correct("você"));
        assert!(!correct("menssagem"));
        assert!(
            suggestions("menssagem")
                .iter()
                .any(|word| word == "mensagem")
        );
    }

    #[test]
    fn unicode_ranges_skip_links_and_email_addresses() {
        let text = "Olá, você https://exemplo.com/erro contato@exemplo.com menssagem";
        let words: Vec<_> = words(text)
            .into_iter()
            .map(|word| slice(text, word))
            .collect();
        assert_eq!(words, ["Olá", "você", "menssagem"]);
        assert_eq!(slice(text, word_at(text, 8).unwrap()), "você");
    }
}
