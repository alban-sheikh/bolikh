//! Tests for the word biasing added to the vendored decoder (vendor/transcribe-rs).
use transcribe_rs::onnx::parakeet::bias::{Bias, MatchState};


fn run(b: &Bias, pieces: &[&str]) -> f32 {
    let mut st = MatchState::default();
    let mut total = 0.0;
    for p in pieces {
        let (starts, body) = match p.strip_prefix(' ') {
            Some(rest) => (true, rest.to_lowercase()),
            None => (false, p.to_lowercase()),
        };
        let (next, d) = b.step(&st, starts, &body);
        st = next;
        total += d;
    }
    total + b.finish(&st)
}

#[test]
fn finished_words_keep_the_bonus() {
    let b = Bias::new(["Sankalp", "Aazad Software"], 1.0);
    assert_eq!(run(&b, &[" S", "ank", "alp"]), 7.0);
    assert_eq!(run(&b, &[" Sank", "alp", ","]), 7.0);
    assert_eq!(run(&b, &[" hi", " San", "kalp", " today"]), 7.0);
    assert_eq!(run(&b, &[" Aa", "zad", " Soft", "ware"]), 13.0);
}

#[test]
fn unfinished_words_give_it_back() {
    let b = Bias::new(["Sankalp"], 1.0);
    assert_eq!(run(&b, &[" San", "d"]), 0.0);
    assert_eq!(run(&b, &[" San", " went"]), 0.0);
    assert_eq!(run(&b, &[" San"]), 0.0);
    assert_eq!(run(&b, &[" Sankalp", "s"]), 0.0);
    assert_eq!(run(&b, &[" uncle"]), 0.0);
}

#[test]
fn continues_matches_is_prefix() {
    let b = Bias::new(["Sankalp", "Aazad Software"], 1.0);
    assert!(b.continues("san", false, "ka"));
    assert!(!b.continues("san", true, "ka"));
    assert!(b.continues("aazad", true, "soft"));
    assert!(!b.continues("aazad", false, "soft"));
}

#[test]
fn empty_and_short() {
    assert!(Bias::new(Vec::<String>::new(), 1.0).is_empty());
    assert!(Bias::new(["a"], 1.0).is_empty());
    assert!(Bias::new(["Yoda"], 0.0).is_empty());
}
