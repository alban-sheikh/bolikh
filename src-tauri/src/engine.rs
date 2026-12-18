//! The speech models, downloaded once from Hugging Face and run locally through ONNX Runtime
//! on macOS, Windows and Linux: NVIDIA Parakeet TDT 0.6B v3 (int8, the default) and, if the
//! user picks it, Cohere Transcribe 2 Nano (int8, see cohere.rs).
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Mutex;
use transcribe_rs::onnx::parakeet::{Bias, Encoded, ParakeetModel};
use transcribe_rs::onnx::Quantization;

use crate::settings::ModelKind;

/// Where one model comes from. Revisions are pinned so every install gets byte-identical, verified files.
struct Spec {
    dir: &'static str,
    repo: &'static str,
    revision: &'static str,
    files: &'static [ModelFile],
}

struct ModelFile {
    name: &'static str,
    size: u64,
    sha256: &'static str,
}

const PARAKEET_FILES: &[ModelFile] = &[
    ModelFile { name: "nemo128.onnx", size: 139_764, sha256: "a9fde1486ebfcc08f328d75ad4610c67835fea58c73ba57e3209a6f6cf019e9f" },
    ModelFile { name: "vocab.txt", size: 93_939, sha256: "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d" },
    ModelFile { name: "decoder_joint-model.int8.onnx", size: 18_202_004, sha256: "eea7483ee3d1a30375daedc8ed83e3960c91b098812127a0d99d1c8977667a70" },
    ModelFile { name: "encoder-model.int8.onnx", size: 652_183_999, sha256: "6139d2fa7e1b086097b277c7149725edbab89cc7c7ae64b23c741be4055aff09" },
];

const COHERE_FILES: &[ModelFile] = &[
    ModelFile { name: "tokenizer.json", size: 1_816_684, sha256: "e1d0e811976d86979b8d4320d26b52c626b45588b1d9bb39846613bdb054fee5" },
    ModelFile { name: "decoder.int8.onnx", size: 416_093, sha256: "2ba4d9b743175d84fa19548a23033619c98b56ff3147c0640d545d26da031811" },
    ModelFile { name: "encoder.int8.onnx", size: 2_576_543, sha256: "561163230063736a96bce6e7827e13052ffaf69afc560ac72a5924dcf4710049" },
    ModelFile { name: "decoder.int8.onnx.data", size: 143_052_800, sha256: "edcf36a57a2e885e1c1b0af3748481a068bc768226ec23b06d9307e14482a866" },
    ModelFile { name: "encoder.int8.onnx.data", size: 371_791_872, sha256: "3598ea22525ec29c7a4f59b13833fd98c68efb9df9cb84702de1c848307ddece" },
];

fn spec(kind: ModelKind) -> &'static Spec {
    static PARAKEET: Spec = Spec {
        dir: "parakeet-tdt-0.6b-v3-int8",
        repo: "istupakov/parakeet-tdt-0.6b-v3-onnx",
        revision: "8f23f0c03c8761650bdb5b40aaf3e40d2c15f1ce",
        files: PARAKEET_FILES,
    };
    // Community INT8 export of CohereLabs/cohere-transcribe-2.0-nano (Apache 2.0).
    static COHERE: Spec = Spec {
        dir: "cohere-transcribe-2.0-nano-int8",
        repo: "investguy/cohere-transcribe-2.0-nano-int8-onnx",
        revision: "4f0c2cb4675c62e3d7b23bd0e306baef62fdff20",
        files: COHERE_FILES,
    };
    match kind {
        ModelKind::Parakeet => &PARAKEET,
        ModelKind::Cohere => &COHERE,
    }
}

pub fn total_download_bytes(kind: ModelKind) -> u64 {
    spec(kind).files.iter().map(|f| f.size).sum()
}

/// True when that model's files are on disk with the right sizes.
pub fn downloaded(root: &std::path::Path, kind: ModelKind) -> bool {
    let dir = root.join(spec(kind).dir);
    spec(kind).files.iter().all(|f| std::fs::metadata(dir.join(f.name)).map(|m| m.len() == f.size).unwrap_or(false))
}

enum Backend {
    Parakeet(ParakeetModel),
    Cohere(crate::cohere::CohereModel),
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ModelState {
    NotLoaded,
    Downloading { progress: f32 },
    Loading,
    Ready,
    Failed { error: String },
}

/// Longest piece of audio handed to the model in one go, in seconds. The model itself fails
/// beyond about 6.5 minutes; one-minute pieces also keep memory use flat on long dictations.
const MAX_PIECE_SECS: usize = 60;

pub struct Engine {
    root: PathBuf,
    kind: Mutex<ModelKind>,
    model: Mutex<Option<Backend>>,
    /// Held while the model is being read from disk, so two callers never load it twice.
    loading: Mutex<()>,
    /// The user's words from Train, and how strongly to listen for them. None = plain decoding.
    words: Mutex<Option<Words>>,
}

/// Words the decoder leans towards, with the spelling to write them in.
#[derive(Clone)]
pub struct Words {
    bias: Bias,
    spellings: Vec<String>,
}

impl Words {
    pub fn new(words: &[String], strength: f32) -> Option<Self> {
        let spellings: Vec<String> = words.iter().map(|w| w.trim().to_string()).filter(|w| w.chars().count() >= 2).collect();
        let bias = Bias::new(&spellings, strength);
        (!bias.is_empty()).then_some(Self { bias, spellings })
    }

    /// Writes each word the way the user spelled it ("sankalp" → "Sankalp").
    fn respell(&self, text: &str) -> String {
        let mut out = text.to_string();
        for w in &self.spellings {
            if let Ok(re) = regex::Regex::new(&format!(r"(?i)\b{}\b", regex::escape(w).replace(r"\ ", r"\s+"))) {
                out = re.replace_all(&out, regex::NoExpand(w)).into_owned();
            }
        }
        out
    }
}

impl Engine {
    pub fn new(models_root: PathBuf, kind: ModelKind) -> Self {
        Self { root: models_root, kind: Mutex::new(kind), model: Mutex::new(None), loading: Mutex::new(()), words: Mutex::new(None) }
    }

    pub fn kind(&self) -> ModelKind {
        *self.kind.lock().unwrap()
    }

    /// Switches model. The old one is dropped from memory; `prepare` downloads and loads the new one.
    /// Returns whether anything changed.
    pub fn set_kind(&self, kind: ModelKind) -> bool {
        let _one_at_a_time = self.loading.lock().unwrap();
        let mut k = self.kind.lock().unwrap();
        if *k == kind {
            return false;
        }
        *k = kind;
        *self.model.lock().unwrap() = None;
        true
    }

    fn dir(&self) -> PathBuf {
        self.root.join(spec(self.kind()).dir)
    }

    pub fn is_ready(&self) -> bool {
        self.model.lock().unwrap().is_some()
    }

    /// Present on disk with the right sizes (full hashes are checked at download time).
    pub fn is_downloaded(&self) -> bool {
        downloaded(&self.root, self.kind())
    }

    /// Downloads (if needed) and loads the model. Blocking; call from a worker thread.
    pub fn prepare(&self, on_state: &dyn Fn(ModelState)) -> Result<(), String> {
        if self.is_ready() {
            on_state(ModelState::Ready);
            return Ok(());
        }
        if !self.is_downloaded() {
            on_state(ModelState::Downloading { progress: 0.0 });
            self.download(&|p| on_state(ModelState::Downloading { progress: p }))?;
        }
        on_state(ModelState::Loading);
        self.load()?;
        on_state(ModelState::Ready);
        Ok(())
    }

    /// Reads the downloaded model into memory if it isn't there. Blocking (a few seconds).
    pub fn load(&self) -> Result<(), String> {
        let _one_at_a_time = self.loading.lock().unwrap();
        if self.is_ready() {
            return Ok(());
        }
        let backend = match self.kind() {
            ModelKind::Parakeet => Backend::Parakeet(
                ParakeetModel::load(&self.dir(), &Quantization::Int8).map_err(|e| format!("Could not load speech model: {e}"))?,
            ),
            ModelKind::Cohere => Backend::Cohere(crate::cohere::CohereModel::load(&self.dir())?),
        };
        *self.model.lock().unwrap() = Some(backend);
        // Warm-up so the first real dictation is instant.
        let _ = self.transcribe_16k(&vec![0.0; 16_000]);
        Ok(())
    }

    /// Drops the model from memory. `load` brings it back from disk.
    pub fn unload(&self) {
        *self.model.lock().unwrap() = None;
    }

    fn download(&self, progress: &dyn Fn(f32)) -> Result<(), String> {
        let (dir, spec) = (self.dir(), spec(self.kind()));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let total = spec.files.iter().map(|f| f.size).sum::<u64>() as f64;
        let mut done_before = 0u64;
        let client = reqwest::blocking::Client::builder()
            .timeout(None)
            .user_agent("AazadVoice")
            .build()
            .map_err(|e| e.to_string())?;

        for f in spec.files {
            let dest = dir.join(f.name);
            if std::fs::metadata(&dest).map(|m| m.len() == f.size).unwrap_or(false) {
                done_before += f.size;
                continue;
            }
            let url = format!("https://huggingface.co/{}/resolve/{}/{}", spec.repo, spec.revision, f.name);
            let part = dir.join(format!("{}.part", f.name));
            let mut resp = client
                .get(&url)
                .send()
                .and_then(|r| r.error_for_status())
                .map_err(|e| format!("Download failed ({}): {e}", f.name))?;
            let mut out = std::fs::File::create(&part).map_err(|e| e.to_string())?;
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; 1 << 16];
            let mut got = 0u64;
            let mut last_emit = std::time::Instant::now();
            loop {
                let n = resp.read(&mut buf).map_err(|e| format!("Download interrupted: {e}"))?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                hasher.update(&buf[..n]);
                got += n as u64;
                if last_emit.elapsed().as_millis() > 150 {
                    progress(((done_before + got) as f64 / total) as f32);
                    last_emit = std::time::Instant::now();
                }
            }
            out.flush().map_err(|e| e.to_string())?;
            drop(out);
            let digest = hex::encode(hasher.finalize());
            if digest != f.sha256 {
                let _ = std::fs::remove_file(&part);
                return Err(format!("{} failed its integrity check. Please retry.", f.name));
            }
            std::fs::rename(&part, &dest).map_err(|e| e.to_string())?;
            done_before += f.size;
            progress((done_before as f64 / total) as f32);
        }
        Ok(())
    }

    /// Sets the words to listen for (from Settings). None decodes exactly as before.
    pub fn set_words(&self, words: Option<Words>) {
        *self.words.lock().unwrap() = words;
    }

    /// Transcribe 16 kHz mono audio of any length, listening for the user's words if there are any.
    pub fn transcribe_16k(&self, audio: &[f32]) -> Result<String, String> {
        if self.kind() == ModelKind::Cohere {
            return self.transcribe_cohere(audio);
        }
        let words = self.words.lock().unwrap().clone();
        let encoded = self.encode_16k(audio)?;
        self.decode(&encoded, words.as_ref())
    }

    /// Long audio is cut at pauses into pieces the model can take; each piece is encoded once.
    fn transcribe_cohere(&self, audio: &[f32]) -> Result<String, String> {
        let mut guard = self.model.lock().unwrap();
        let Some(Backend::Cohere(model)) = guard.as_mut() else { return Err("Speech model is not loaded yet.".into()) };
        let mut text = String::new();
        for piece in crate::audio::split_long(audio, crate::cohere::MAX_SECS) {
            let mut samples = piece.to_vec();
            if samples.len() < 16_000 {
                samples.resize(16_000, 0.0);
            }
            let part = model.transcribe(&samples)?;
            if !part.is_empty() && crate::cohere::in_known_script(&part, crate::cohere::system_languages()) {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&part);
            }
        }
        Ok(text)
    }

    /// Parakeet only (training and word listening): encodes long audio piece by piece.
    pub fn encode_16k(&self, audio: &[f32]) -> Result<Vec<Encoded>, String> {
        let mut guard = self.model.lock().unwrap();
        let model = match guard.as_mut() {
            Some(Backend::Parakeet(m)) => m,
            Some(Backend::Cohere(_)) => return Err("Training works with the Parakeet speech model. Switch to it in Settings.".into()),
            None => return Err("Speech model is not loaded yet.".into()),
        };
        let mut out = Vec::new();
        for piece in crate::audio::split_long(audio, MAX_PIECE_SECS) {
            let mut samples = piece.to_vec();
            // Very short clips decode more reliably with a little trailing silence.
            if samples.len() < 16_000 {
                samples.resize(16_000, 0.0);
            }
            out.push(model.encode_audio(&samples).map_err(|e| format!("Transcription failed: {e}"))?);
        }
        Ok(out)
    }

    /// Turns encoded audio into text, with or without the user's words, and joins the pieces.
    pub fn decode(&self, encoded: &[Encoded], words: Option<&Words>) -> Result<String, String> {
        let mut guard = self.model.lock().unwrap();
        let Some(Backend::Parakeet(model)) = guard.as_mut() else {
            return Err("Training works with the Parakeet speech model. Switch to it in Settings.".into());
        };
        let mut text = String::new();
        for e in encoded {
            let part = model.decode_encoded(e, words.map(|w| &w.bias)).map_err(|e| format!("Transcription failed: {e}"))?;
            let part = part.trim();
            if !part.is_empty() {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(part);
            }
        }
        Ok(match words {
            Some(w) => w.respell(&text),
            None => text,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Developer check against the real model: shows what it writes for spoken phrases and
    /// what the clean-up turns that into. Needs the model already downloaded by the app.
    ///   BOLIKH_MODELS=<app data>/models BOLIKH_WAVS=<folder of 16 kHz mono 16-bit .wav> \
    ///   cargo test --lib real_model -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_model() {
        let engine = Engine::new(PathBuf::from(std::env::var("BOLIKH_MODELS").unwrap()), crate::settings::ModelKind::Parakeet);
        engine.prepare(&|_| {}).unwrap();
        let settings = crate::settings::Settings { add_trailing_space: false, ..Default::default() };
        let mut files: Vec<_> = std::fs::read_dir(std::env::var("BOLIKH_WAVS").unwrap())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "wav"))
            .collect();
        files.sort();
        for path in files {
            let bytes = std::fs::read(&path).unwrap();
            let data = bytes.windows(4).position(|w| w == b"data").unwrap() + 8;
            let samples: Vec<f32> =
                bytes[data..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect();
            // Same path as the app: silence trimmed first.
            let speech = crate::audio::trim_silence(&samples);
            println!("  {:.1} s, {:.1} s after trimming", samples.len() as f32 / 16_000.0, speech.len() as f32 / 16_000.0);
            let raw = engine.transcribe_16k(speech).unwrap();
            // BOLIKH_WORDS="Sankalp,Bolikh": also decode while listening for those words.
            if let Ok(list) = std::env::var("BOLIKH_WORDS") {
                let words: Vec<String> = list.split(',').map(|w| w.to_string()).collect();
                let enc = engine.encode_16k(speech).unwrap();
                for strength in [0.5_f32, 1.0, 1.5, 2.0] {
                    let w = Words::new(&words, strength);
                    println!("  words@{strength}: {}", engine.decode(&enc, w.as_ref()).unwrap());
                }
            }
            println!("{}\n  model: {raw}\n  typed: {}", path.display(), crate::text::process(&raw, &settings));
            // A .txt beside the .wav holds the sentence as meant: show what training would suggest.
            if let Ok(meant) = std::fs::read_to_string(path.with_extension("txt")) {
                let c = crate::train::check(meant.trim(), crate::text::remove_fillers(&raw).trim());
                println!("  train: perfect={} fixes={:?}", c.perfect, c.fixes);
            }
        }
    }

    /// Developer check of "free memory when idle": the model can be dropped and brought back.
    ///   BOLIKH_MODELS=<app data>/models cargo test --lib reloads_after_unload -- --ignored --nocapture
    #[test]
    #[ignore]
    fn reloads_after_unload() {
        let engine = Engine::new(std::env::var("BOLIKH_MODELS").expect("set BOLIKH_MODELS").into(), crate::settings::ModelKind::Parakeet);
        engine.load().unwrap();
        assert!(engine.is_ready());
        engine.unload();
        assert!(!engine.is_ready());
        assert!(engine.transcribe_16k(&vec![0.0; 16_000]).is_err());
        let t = std::time::Instant::now();
        engine.load().unwrap();
        println!("reloaded in {:?}", t.elapsed());
        assert!(engine.transcribe_16k(&vec![0.0; 16_000]).is_ok());
    }
}

#[cfg(test)]
mod switch_tests {
    use super::*;

    /// BOLIKH_MODELS=<app data>/models cargo test --release --lib switch_models -- --ignored --nocapture
    #[test]
    #[ignore]
    fn switch_models() {
        let root: PathBuf = std::env::var("BOLIKH_MODELS").unwrap().into();
        let e = Engine::new(root, ModelKind::Parakeet);
        e.prepare(&|s| println!("parakeet: {s:?}")).unwrap();
        println!("switch -> {}", e.set_kind(ModelKind::Cohere));
        e.prepare(&|s| println!("cohere: {s:?}")).unwrap();
        println!("text: {:?}", e.transcribe_16k(&vec![0.0; 32_000]));
        println!("switch back -> {}", e.set_kind(ModelKind::Parakeet));
        e.prepare(&|s| println!("parakeet: {s:?}")).unwrap();
    }
}

#[cfg(test)]
mod compare_tests {
    use super::*;

    fn read_wav(path: &std::path::Path) -> Vec<f32> {
        let bytes = std::fs::read(path).unwrap();
        let data = bytes.windows(4).position(|w| w == b"data").unwrap() + 8;
        bytes[data..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect()
    }

    /// Runs every kept dictation (see "keep-audio") through Parakeet, Parakeet with the user's
    /// words, and Cohere, and writes a TSV table.
    ///   BOLIKH_DATA=<app data dir> BOLIKH_OUT=<file.tsv> cargo test --release --lib compare_models -- --ignored --nocapture
    #[test]
    #[ignore]
    fn compare_models() {
        let data: PathBuf = std::env::var("BOLIKH_DATA").unwrap().into();
        let settings: crate::settings::Settings =
            serde_json::from_str(&std::fs::read_to_string(data.join("settings.json")).unwrap()).unwrap();
        let mut files: Vec<_> = std::fs::read_dir(data.join("test-audio"))
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "wav"))
            .collect();
        files.sort();
        let audio: Vec<Vec<f32>> = files.iter().map(|f| read_wav(f)).collect();
        let mut rows: Vec<Vec<String>> = files.iter().map(|f| vec![f.file_stem().unwrap().to_string_lossy().to_string()]).collect();

        let e = Engine::new(data.join("models"), ModelKind::Parakeet);
        e.prepare(&|_| {}).unwrap();
        let words = Words::new(&settings.words, settings.word_strength);
        for (i, a) in audio.iter().enumerate() {
            let enc = e.encode_16k(a).unwrap();
            rows[i].push(format!("{:.1}", a.len() as f32 / 16_000.0));
            rows[i].push(e.decode(&enc, None).unwrap());
            rows[i].push(e.decode(&enc, words.as_ref()).unwrap());
        }
        e.set_kind(ModelKind::Cohere);
        e.prepare(&|_| {}).unwrap();
        for (i, a) in audio.iter().enumerate() {
            rows[i].push(e.transcribe_16k(a).unwrap());
        }
        let mut out = String::from("id\tsecs\tparakeet\tparakeet+words\tcohere\n");
        for r in &rows {
            out.push_str(&r.iter().map(|c| c.replace(['\t', '\n'], " ")).collect::<Vec<_>>().join("\t"));
            out.push('\n');
        }
        std::fs::write(std::env::var("BOLIKH_OUT").unwrap(), &out).unwrap();
        println!("{out}");
    }
}
