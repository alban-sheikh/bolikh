//! Training: compares what the user meant to say with what the model wrote, and suggests
//! Dictionary fixes for the words it gets wrong for this person.
use crate::settings::Replacement;
use serde::Serialize;

/// Everyday words. A fix that would rewrite one of these on its own, or that only "corrects"
/// ordinary words, would do more harm than good, so none is suggested.
const COMMON: &[&str] = &[
    "a", "about", "after", "again", "all", "also", "am", "an", "and", "any", "are", "as", "at", "back", "be",
    "because", "been", "before", "being", "but", "by", "call", "can", "come", "could", "day", "did", "do", "does",
    "done", "down", "each", "even", "for", "from", "get", "give", "go", "going", "good", "got", "had", "has",
    "have", "he", "her", "here", "him", "his", "how", "i", "i'm", "if", "in", "into", "is", "it", "it's", "its",
    "just", "know", "last", "let", "like", "look", "make", "me", "more", "most", "my", "new", "next", "no", "not",
    "now", "of", "off", "on", "one", "only", "or", "other", "our", "out", "over", "please", "said", "same", "say",
    "see", "send", "she", "should", "so", "some", "still", "such", "take", "than", "that", "the", "their", "them",
    "then", "there", "these", "they", "thing", "think", "this", "those", "time", "to", "today", "too", "two", "up",
    "us", "very", "want", "was", "way", "we", "week", "well", "were", "what", "when", "where", "which", "while",
    "who", "why", "will", "with", "work", "would", "yes", "yet", "you", "your", "a.m.", "p.m.", "ok", "okay",
    "oh", "but", "too", "four", "for", "to", "two", "there", "their", "they're", "were", "where", "we're", "here",
    "hear", "right", "write", "by", "buy", "bye", "no", "know", "new", "knew", "our", "hour", "are",
];

#[derive(Serialize, Debug, PartialEq)]
pub struct Mark {
    pub word: String,
    pub ok: bool,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct Check {
    /// What was heard, word by word, with the words that differ from what was meant marked.
    pub heard: Vec<Mark>,
    /// Safe Dictionary entries: heard words → meant words.
    pub fixes: Vec<Replacement>,
    pub perfect: bool,
}

fn bare(w: &str) -> String {
    w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'' && c != '’')
        .trim_matches(|c| c == '\'' || c == '’')
        .replace('’', "'")
}

fn norm(w: &str) -> String {
    bare(w).to_lowercase()
}

fn is_common(w: &str) -> bool {
    COMMON.contains(&w)
}

/// `meant` is the sentence as it should be written; `heard` is what the model wrote.
pub fn check(meant: &str, heard: &str) -> Check {
    let m: Vec<&str> = meant.split_whitespace().filter(|w| !norm(w).is_empty()).collect();
    let h: Vec<&str> = heard.split_whitespace().filter(|w| !norm(w).is_empty()).collect();
    let (mn, hn): (Vec<String>, Vec<String>) = (m.iter().map(|w| norm(w)).collect(), h.iter().map(|w| norm(w)).collect());

    // Longest common subsequence of the words.
    let mut lcs = vec![vec![0usize; hn.len() + 1]; mn.len() + 1];
    for i in (0..mn.len()).rev() {
        for j in (0..hn.len()).rev() {
            lcs[i][j] = if mn[i] == hn[j] { lcs[i + 1][j + 1] + 1 } else { lcs[i + 1][j].max(lcs[i][j + 1]) };
        }
    }

    let mut marks = Vec::new();
    let mut fixes: Vec<Replacement> = Vec::new();
    let (mut i, mut j) = (0, 0);
    let (mut run_m, mut run_h): (Vec<usize>, Vec<usize>) = (Vec::new(), Vec::new());
    let flush = |run_m: &mut Vec<usize>, run_h: &mut Vec<usize>, fixes: &mut Vec<Replacement>| {
        if let Some(f) = suggest(run_m.iter().map(|&k| m[k]).collect(), run_h.iter().map(|&k| h[k]).collect()) {
            if !fixes.contains(&f) {
                fixes.push(f);
            }
        }
        run_m.clear();
        run_h.clear();
    };
    while i < mn.len() || j < hn.len() {
        if i < mn.len() && j < hn.len() && mn[i] == hn[j] {
            flush(&mut run_m, &mut run_h, &mut fixes);
            marks.push(Mark { word: h[j].to_string(), ok: true });
            i += 1;
            j += 1;
        } else if j < hn.len() && (i == mn.len() || lcs[i][j + 1] >= lcs[i + 1][j]) {
            run_h.push(j);
            marks.push(Mark { word: h[j].to_string(), ok: false });
            j += 1;
        } else {
            run_m.push(i);
            i += 1;
        }
    }
    flush(&mut run_m, &mut run_h, &mut fixes);
    let perfect = marks.iter().all(|w| w.ok) && mn.len() == hn.len();
    Check { heard: marks, fixes, perfect }
}

/// A Dictionary entry for one stretch that came out wrong, when it is safe to add.
fn suggest(meant: Vec<&str>, heard: Vec<&str>) -> Option<Replacement> {
    if meant.is_empty() || heard.is_empty() || meant.len() > 3 || heard.len() > 3 {
        return None;
    }
    let to: Vec<String> = meant.iter().map(|w| bare(w)).collect();
    let from: Vec<String> = heard.iter().map(|w| bare(w)).collect();
    let (to_n, from_n) = (to.join(" ").to_lowercase(), from.join(" ").to_lowercase());
    if to_n == from_n {
        return None;
    }
    // Ordinary words misheard (an accent, a slip) can't be fixed by a rule without breaking other sentences.
    if to.iter().all(|w| is_common(&w.to_lowercase())) {
        return None;
    }
    // Never rewrite an everyday word wherever it appears.
    if from.len() == 1 && is_common(&from_n) {
        return None;
    }
    // Numbers are formatted later anyway.
    if from_n.chars().any(|c| c.is_ascii_digit()) || to_n.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(Replacement { from: from.join(" "), to: to.join(" ") })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixes(meant: &str, heard: &str) -> Vec<(String, String)> {
        check(meant, heard).fixes.into_iter().map(|r| (r.from, r.to)).collect()
    }

    #[test]
    fn finds_misheard_names() {
        assert_eq!(fixes("Please send the report to Yoda before Thursday.", "Please send the report to Yoder before Thursday."), [("Yoder".into(), "Yoda".into())]);
        assert_eq!(fixes("Our office in Khargone opens at ten.", "Our office in car gone opens at ten."), [("car gone".into(), "Khargone".into())]);
        assert_eq!(fixes("Aazad builds apps.", "Azad builds apps."), [("Azad".into(), "Aazad".into())]);
    }

    #[test]
    fn perfect_and_punctuation() {
        let c = check("Can we move the meeting to next week?", "Can we move the meeting to next week.");
        assert!(c.perfect);
        assert!(c.fixes.is_empty());
        assert!(check("It's done.", "it’s done").perfect);
    }

    #[test]
    fn no_fix_for_everyday_words() {
        // Ordinary words misheard: marked, but no rule.
        let c = check("I will send it to you.", "I will send it for you.");
        assert!(!c.perfect);
        assert!(c.fixes.is_empty());
        assert_eq!(c.heard.iter().filter(|w| !w.ok).count(), 1);
        // A name heard as an everyday word: "the" must never become a rule.
        assert!(fixes("Tell Priya now.", "Tell the now.").is_empty());
        // A missing or extra word is not a fix.
        assert!(fixes("Send the file to Yoda today.", "Send the file to today.").is_empty());
        assert!(fixes("We met in March.", "We met in 3.").is_empty());
    }
}
