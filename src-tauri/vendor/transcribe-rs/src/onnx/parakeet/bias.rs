//! Word biasing for the Parakeet decoder (added for Bolikh).
//!
//! While decoding, a hypothesis that is spelling one of the user's words gets a bonus for each
//! character it adds. If the word is not finished, the bonus is taken back, so a name that only
//! starts the same way as an ordinary word ("Sankalp" / "sand") costs nothing. Matching is on
//! characters, not tokens, so it works however the model splits the word into pieces.

/// The user's words and how strongly to lean towards them.
#[derive(Debug, Clone, PartialEq)]
pub struct Bias {
    /// Lower-case phrases, single spaces.
    phrases: Vec<String>,
    /// Bonus per character, in log-probability units.
    pub strength: f32,
}

/// Where a hypothesis is inside a possible match.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MatchState {
    /// Lower-case text matched so far, when it is the start of a phrase.
    pub partial: Option<String>,
    /// Bonus given for `partial`, taken back if it isn't finished.
    pub pending: f32,
}

pub fn normalise(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

impl Bias {
    pub fn new<I: IntoIterator<Item = S>, S: AsRef<str>>(words: I, strength: f32) -> Self {
        let mut phrases: Vec<String> =
            words.into_iter().map(|w| normalise(w.as_ref())).filter(|w| w.chars().count() >= 2).collect();
        phrases.sort();
        phrases.dedup();
        Self { phrases, strength }
    }

    pub fn is_empty(&self) -> bool {
        self.phrases.is_empty() || self.strength <= 0.0
    }

    pub fn is_prefix(&self, text: &str) -> bool {
        self.phrases.iter().any(|p| p.starts_with(text))
    }

    /// True when `partial` followed by a token (with a space first if `starts_word`) is still
    /// the start of a phrase. No allocation: called for every token in the vocabulary.
    pub fn continues(&self, partial: &str, starts_word: bool, body: &str) -> bool {
        self.phrases.iter().any(|p| {
            let Some(rest) = p.strip_prefix(partial) else { return false };
            let rest = if starts_word { match rest.strip_prefix(' ') { Some(r) => r, None => return false } } else { rest };
            rest.starts_with(body)
        })
    }

    pub fn is_complete(&self, text: &str) -> bool {
        self.phrases.iter().any(|p| p == text)
    }

    fn gain(&self, text: &str) -> f32 {
        self.strength * text.chars().filter(|c| c.is_alphanumeric()).count() as f32
    }

    /// The state after adding one token, and the change in score it brings.
    /// `starts_word` is true for tokens that begin with a word boundary; `body` is the token's
    /// lower-case text without that boundary.
    pub fn step(&self, state: &MatchState, starts_word: bool, body: &str) -> (MatchState, f32) {
        let mut delta = 0.0;
        if let Some(p) = &state.partial {
            let cont = if starts_word { format!("{p} {body}") } else { format!("{p}{body}") };
            if !body.is_empty() && self.is_prefix(&cont) {
                let g = self.gain(body);
                return (MatchState { partial: Some(cont), pending: state.pending + g }, g);
            }
            // The match ends here. A finished phrase keeps its bonus when what follows is a new
            // word or punctuation ("Sankalp," / "Sankalp's"); otherwise the bonus is taken back.
            let clean_end = starts_word || !body.starts_with(|c: char| c.is_alphanumeric());
            if !(self.is_complete(p) && clean_end) {
                delta -= state.pending;
            }
            if !starts_word {
                return (MatchState::default(), delta);
            }
        } else if !starts_word {
            return (MatchState::default(), 0.0);
        }
        if !body.is_empty() && self.is_prefix(body) {
            let g = self.gain(body);
            (MatchState { partial: Some(body.to_string()), pending: g }, delta + g)
        } else {
            (MatchState::default(), delta)
        }
    }

    /// Score change at the end of the audio: an unfinished match gives its bonus back.
    pub fn finish(&self, state: &MatchState) -> f32 {
        match &state.partial {
            Some(p) if !self.is_complete(p) => -state.pending,
            _ => 0.0,
        }
    }
}

// Tests live in Bolikh's src/words_tests.rs (this copy is built only as a dependency).
