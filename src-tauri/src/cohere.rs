//! Cohere Transcribe 2 Nano (450M, Apache 2.0), run through ONNX Runtime from the INT8 export
//! `investguy/cohere-transcribe-2.0-nano-int8-onnx`. An optional second speech model.
//!
//! Graph contract (from that export): the encoder takes normalised log-mel features
//! `[1, frames, 128]` and returns cross-attention keys/values per decoder layer; the decoder runs
//! once over the prompt with an empty cache, then one token at a time.
use ndarray::{Array2, Array3, Array4};
use ort::session::{Session, SessionInputValue};
use ort::value::{DynValue, Value};
use rustfft::{num_complex::Complex, FftPlanner};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;

const N_FFT: usize = 512;
const WIN: usize = 400;
const HOP: usize = 160;
const MELS: usize = 128;
const PREEMPH: f32 = 0.97;
const LAYERS: usize = 4;
const KV_HEADS: usize = 4;
const HEAD_DIM: usize = 128;
const EOS: i64 = 3;
/// Longest audio for one call; the model works on chunks of at most 35 s.
pub const MAX_SECS: usize = 30;

pub struct CohereModel {
    encoder: Session,
    decoder: Session,
    pieces: Vec<String>,
    prompt: Vec<i64>,
    mel: Vec<Vec<f32>>,
    window: Vec<f32>,
}

fn err(e: impl std::fmt::Display) -> String {
    format!("Transcription failed: {e}")
}

impl CohereModel {
    pub fn load(dir: &Path) -> Result<Self, String> {
        let load = |name: &str| {
            transcribe_rs::onnx::session::create_session(&dir.join(name)).map_err(|e| format!("Could not load speech model: {e}"))
        };
        let encoder = load("encoder.int8.onnx")?;
        let decoder = load("decoder.int8.onnx")?;
        let (pieces, ids) = load_tokenizer(&dir.join("tokenizer.json"))?;
        // ▁ <|startofcontext|> <|startoftranscript|> <|pnc|> <|verbatim|> <|unklang|> (language detected).
        let prompt = ["▁", "<|startofcontext|>", "<|startoftranscript|>", "<|pnc|>", "<|verbatim|>", "<|unklang|>"]
            .iter()
            .map(|t| ids.get(*t).copied().ok_or(format!("Speech model is missing the token {t}")))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { encoder, decoder, pieces, prompt, mel: mel_filters(), window: hann_window() })
    }

    /// Transcribes up to `MAX_SECS` of 16 kHz mono audio.
    pub fn transcribe(&mut self, audio: &[f32]) -> Result<String, String> {
        if audio.len() < HOP * 2 {
            return Ok(String::new());
        }
        let feats = self.features(audio);
        let frames = feats.len() / MELS;
        let input = Array3::from_shape_vec((1, frames, MELS), feats).map_err(err)?;

        let cross: Vec<(String, DynValue)> = {
            let out = self
                .encoder
                .run(vec![(Cow::Borrowed("input_features"), SessionInputValue::from(Value::from_array(input).map_err(err)?))])
                .map_err(err)?;
            let mut v = Vec::new();
            for (name, value) in out.into_iter() {
                v.push((name.to_string(), value));
            }
            v
        };

        let mut past: Vec<(String, DynValue)> = Vec::new();
        for i in 0..LAYERS {
            for kind in ["key", "value"] {
                let empty = Array4::<f32>::zeros((1, KV_HEADS, 0, HEAD_DIM));
                past.push((format!("past.{i}.{kind}"), Value::from_array(empty).map_err(err)?.into_dyn()));
            }
        }

        let max_new = 20 + audio.len() / 16_000 * 12;
        let mut feed: Vec<i64> = self.prompt.clone();
        let mut out_ids: Vec<i64> = Vec::new();
        for _ in 0..max_new {
            let ids = Array2::from_shape_vec((1, feed.len()), feed.clone()).map_err(err)?;
            let mut inputs: Vec<(Cow<str>, SessionInputValue)> =
                vec![(Cow::Borrowed("input_ids"), SessionInputValue::from(Value::from_array(ids).map_err(err)?))];
            for (name, value) in past.drain(..) {
                inputs.push((Cow::Owned(name), SessionInputValue::from(value)));
            }
            for (name, value) in &cross {
                inputs.push((Cow::Owned(name.clone()), SessionInputValue::from(value)));
            }
            let mut outputs = self.decoder.run(inputs).map_err(err)?;
            let next = {
                let logits = outputs.get("logits").ok_or("Speech model gave no logits")?.try_extract_array::<f32>().map_err(err)?;
                let flat: Vec<f32> = logits.iter().copied().collect();
                let row = &flat[flat.len().saturating_sub(self.pieces.len())..];
                row.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).map(|(i, _)| i as i64).unwrap_or(EOS)
            };
            for i in 0..LAYERS {
                for kind in ["key", "value"] {
                    let v = outputs.remove(format!("present.{i}.{kind}").as_str()).ok_or("Speech model gave no cache")?;
                    past.push((format!("past.{i}.{kind}"), v));
                }
            }
            if next == EOS {
                break;
            }
            out_ids.push(next);
            feed = vec![next];
        }
        Ok(self.detokenize(&out_ids))
    }

    fn detokenize(&self, ids: &[i64]) -> String {
        let mut bytes = Vec::new();
        for &id in ids {
            let Some(p) = self.pieces.get(id as usize) else { continue };
            if p.starts_with("<|") || p == "<unk>" || p == "<pad>" {
                continue;
            }
            if let Some(b) = p.strip_prefix("<0x").and_then(|h| h.strip_suffix('>')).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                bytes.push(b);
            } else {
                bytes.extend(p.replace('▁', " ").as_bytes());
            }
        }
        String::from_utf8_lossy(&bytes).trim().to_string()
    }

    /// Log-mel features as the model was trained on (CohereAsrFeatureExtractor): pre-emphasis,
    /// a centred 512-point STFT with a 400-sample Hann window, Slaney mel filters, log, then each
    /// mel bin normalised over the valid frames. Returns frames × 128, row-major.
    fn features(&self, audio: &[f32]) -> Vec<f32> {
        let n = audio.len();
        let mut x = Vec::with_capacity(n);
        x.push(audio[0]);
        for i in 1..n {
            x.push(audio[i] - PREEMPH * audio[i - 1]);
        }
        let pad = N_FFT / 2;
        let mut padded = vec![0.0f32; n + 2 * pad];
        padded[pad..pad + n].copy_from_slice(&x);
        let valid = n / HOP; // features_lengths in the reference
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(N_FFT);
        let off = (N_FFT - WIN) / 2;
        let mut out = vec![0.0f32; valid * MELS];
        let mut buf = vec![Complex::new(0.0, 0.0); N_FFT];
        let mut power = vec![0.0f32; N_FFT / 2 + 1];
        for f in 0..valid {
            let start = f * HOP;
            for (k, c) in buf.iter_mut().enumerate() {
                let w = if k >= off && k < off + WIN { self.window[k - off] } else { 0.0 };
                *c = Complex::new(padded[start + k] * w, 0.0);
            }
            fft.process(&mut buf);
            for (k, p) in power.iter_mut().enumerate() {
                *p = buf[k].norm_sqr();
            }
            for m in 0..MELS {
                let e: f32 = self.mel[m].iter().zip(&power).map(|(a, b)| a * b).sum();
                out[f * MELS + m] = (e + 2f32.powi(-24)).ln();
            }
        }
        for m in 0..MELS {
            let mean = (0..valid).map(|f| out[f * MELS + m]).sum::<f32>() / valid as f32;
            let var = (0..valid).map(|f| (out[f * MELS + m] - mean).powi(2)).sum::<f32>() / (valid.max(2) - 1) as f32;
            let std = var.sqrt();
            for f in 0..valid {
                out[f * MELS + m] = (out[f * MELS + m] - mean) / (std + 1e-5);
            }
        }
        out
    }
}

/// Symmetric Hann window (torch.hann_window(periodic=False)).
fn hann_window() -> Vec<f32> {
    (0..WIN).map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (WIN - 1) as f32).cos()).collect()
}

fn hz_to_mel(f: f64) -> f64 {
    // Slaney: linear below 1 kHz, logarithmic above.
    let (f_sp, min_log_hz) = (200.0 / 3.0, 1000.0);
    let min_log_mel = min_log_hz / f_sp;
    let logstep = (6.4f64).ln() / 27.0;
    if f >= min_log_hz { min_log_mel + (f / min_log_hz).ln() / logstep } else { f / f_sp }
}

fn mel_to_hz(m: f64) -> f64 {
    let (f_sp, min_log_hz) = (200.0 / 3.0, 1000.0);
    let min_log_mel = min_log_hz / f_sp;
    let logstep = (6.4f64).ln() / 27.0;
    if m >= min_log_mel { min_log_hz * (logstep * (m - min_log_mel)).exp() } else { f_sp * m }
}

/// 128 triangular filters over 0–8 kHz with Slaney area normalisation (as transformers' mel_filter_bank).
fn mel_filters() -> Vec<Vec<f32>> {
    let bins = N_FFT / 2 + 1;
    let fft_freqs: Vec<f64> = (0..bins).map(|k| k as f64 * 8000.0 / (bins - 1) as f64).collect();
    let (lo, hi) = (hz_to_mel(0.0), hz_to_mel(8000.0));
    let pts: Vec<f64> = (0..MELS + 2).map(|i| mel_to_hz(lo + (hi - lo) * i as f64 / (MELS + 1) as f64)).collect();
    (0..MELS)
        .map(|m| {
            let (l, c, r) = (pts[m], pts[m + 1], pts[m + 2]);
            let norm = 2.0 / (r - l);
            fft_freqs
                .iter()
                .map(|&f| {
                    let up = (f - l) / (c - l);
                    let down = (r - f) / (r - c);
                    (up.min(down).max(0.0) * norm) as f32
                })
                .collect()
        })
        .collect()
}

/// id → piece, and piece → id, from a Hugging Face tokenizer.json (BPE with byte fallback).
fn load_tokenizer(path: &Path) -> Result<(Vec<String>, HashMap<String, i64>), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("Could not read tokenizer: {e}"))?;
    let json: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("Bad tokenizer: {e}"))?;
    let mut ids: HashMap<String, i64> = HashMap::new();
    if let Some(vocab) = json["model"]["vocab"].as_object() {
        for (piece, id) in vocab {
            if let Some(id) = id.as_i64() {
                ids.insert(piece.clone(), id);
            }
        }
    }
    if let Some(added) = json["added_tokens"].as_array() {
        for t in added {
            if let (Some(c), Some(id)) = (t["content"].as_str(), t["id"].as_i64()) {
                ids.insert(c.to_string(), id);
            }
        }
    }
    let size = ids.values().copied().max().unwrap_or(0) as usize + 1;
    let mut pieces = vec![String::new(); size];
    for (p, &id) in &ids {
        pieces[id as usize] = p.clone();
    }
    Ok((pieces, ids))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mel_filters_look_right() {
        let f = mel_filters();
        assert_eq!(f.len(), 128);
        assert_eq!(f[0].len(), 257);
        // Every filter has some weight and all weights are non-negative.
        assert!(f.iter().all(|r| r.iter().all(|&w| w >= 0.0) && r.iter().any(|&w| w > 0.0)));
        assert!((hz_to_mel(mel_to_hz(30.0)) - 30.0).abs() < 1e-9);
    }

    /// Developer check against the real model:
    ///   BOLIKH_COHERE=<dir> BOLIKH_WAVS=<dir of 16 kHz wavs> cargo test --release --lib cohere_real -- --ignored --nocapture
    #[test]
    #[ignore]
    fn cohere_real() {
        let mut m = CohereModel::load(Path::new(&std::env::var("BOLIKH_COHERE").unwrap())).unwrap();
        let mut files: Vec<_> = std::fs::read_dir(std::env::var("BOLIKH_WAVS").unwrap())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "wav"))
            .collect();
        files.sort();
        for path in files {
            let bytes = std::fs::read(&path).unwrap();
            let data = bytes.windows(4).position(|w| w == b"data").unwrap() + 8;
            let samples: Vec<f32> = bytes[data..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect();
            let t = std::time::Instant::now();
            let text = m.transcribe(&samples).unwrap();
            println!("{} ({:.1}s audio, {:?})\n  cohere: {text}", path.display(), samples.len() as f32 / 16000.0, t.elapsed());
        }
    }
}
