//! User preferences, persisted as JSON in the app config directory.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The key that triggers dictation. Modifier-only, side-specific so it never
/// collides with normal shortcuts.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Trigger {
    OptRight,
    OptLeft,
    CtrlRight,
    CmdRight,
    ShiftRight,
    Fn,
}

impl Trigger {
    pub fn modifier(self) -> handy_keys::Modifiers {
        use handy_keys::Modifiers as M;
        match self {
            Trigger::OptRight => M::OPT_RIGHT,
            Trigger::OptLeft => M::OPT_LEFT,
            Trigger::CtrlRight => M::CTRL_RIGHT,
            Trigger::CmdRight => M::CMD_RIGHT,
            Trigger::ShiftRight => M::SHIFT_RIGHT,
            Trigger::Fn => M::FN,
        }
    }

    pub fn platform_default() -> Self {
        if cfg!(target_os = "macos") { Trigger::OptRight } else { Trigger::CtrlRight }
    }

    pub fn label(self) -> &'static str {
        let mac = cfg!(target_os = "macos");
        match self {
            Trigger::OptRight => if mac { "Right ⌥" } else { "Right Alt" },
            Trigger::OptLeft => if mac { "Left ⌥" } else { "Left Alt" },
            Trigger::CtrlRight => if mac { "Right ⌃" } else { "Right Ctrl" },
            Trigger::CmdRight => if mac { "Right ⌘" } else { "Right Win" },
            Trigger::ShiftRight => if mac { "Right ⇧" } else { "Right Shift" },
            Trigger::Fn => "Fn",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    /// Hold to talk; a quick tap switches to hands-free until the next tap.
    Smart,
    /// Records only while the key is held.
    Hold,
    /// Tap to start, tap again to stop.
    Toggle,
}

/// Which paste shortcut to press on Linux, where terminals use Ctrl+Shift+V.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum LinuxPaste {
    /// Ctrl+Shift+V when the focused window is a terminal, Ctrl+V otherwise.
    #[default]
    Auto,
    CtrlV,
    CtrlShiftV,
}

/// Which speech model turns voice into text.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum ModelKind {
    /// NVIDIA Parakeet TDT 0.6B v3: fast, 25 European languages. Needed for Train.
    Parakeet,
    /// Cohere Transcribe 2 Nano: 14 languages, better with accents and names. The default.
    #[default]
    Cohere,
}

impl ModelKind {
    fn earlier_installs() -> Self {
        ModelKind::Parakeet
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Replacement {
    pub from: String,
    pub to: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub trigger: Trigger,
    pub mode: Mode,
    /// New installs start on Cohere; settings saved before this field existed keep Parakeet, so
    /// an update never starts a surprise download.
    #[serde(default = "ModelKind::earlier_installs")]
    pub model: ModelKind,
    pub play_sounds: bool,
    pub add_trailing_space: bool,
    pub restore_clipboard: bool,
    pub voice_commands: bool,
    /// Voice commands only count when a lead word comes first ("Bolikh new line", "create a new line").
    pub command_lead_word: bool,
    pub remove_fillers: bool,
    pub numbers_as_digits: bool,
    pub remove_repeats: bool,
    pub spoken_symbols: bool,
    pub keep_history: bool,
    /// Dictations older than this many days are deleted from history. 0 = keep them.
    pub history_days: u32,
    /// Show the recording indicator at the top of the screen instead of the bottom.
    pub hud_at_top: bool,
    pub linux_paste: LinuxPaste,
    /// Name of the microphone to record from; empty follows the system default.
    pub microphone: String,
    /// Hands-free dictation ends by itself after this many seconds without speech. 0 = never.
    pub auto_stop_seconds: u32,
    /// The speech model is dropped from memory after this many idle minutes. 0 = never.
    pub idle_unload_minutes: u32,
    pub replacements: Vec<Replacement>,
    /// Words and phrases the user never wants typed (their own filler words).
    pub remove_words: Vec<String>,
    /// History shows a Fix button, and corrections there can become Dictionary entries.
    pub learn_from_corrections: bool,
    /// The one-time Home note about the Cohere model was dismissed (or the model was changed).
    pub model_note_seen: bool,
    /// Names and terms the decoder listens for (Train). Empty = plain decoding, as before.
    pub words: Vec<String>,
    /// How strongly to lean towards those words, tuned by Train to the user's voice.
    pub word_strength: f32,
    /// When training was last completed, Unix time in milliseconds. 0 = never.
    pub trained_at: i64,
    pub onboarded: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            trigger: Trigger::platform_default(),
            mode: Mode::Smart,
            model: ModelKind::Cohere,
            play_sounds: true,
            add_trailing_space: true,
            restore_clipboard: true,
            voice_commands: true,
            command_lead_word: false,
            remove_fillers: true,
            numbers_as_digits: true,
            remove_repeats: true,
            spoken_symbols: true,
            keep_history: true,
            history_days: 0,
            hud_at_top: false,
            linux_paste: LinuxPaste::Auto,
            microphone: String::new(),
            auto_stop_seconds: 0,
            idle_unload_minutes: 0,
            replacements: Vec::new(),
            remove_words: Vec::new(),
            learn_from_corrections: false,
            model_note_seen: false,
            words: Vec::new(),
            word_strength: 1.0,
            trained_at: 0,
            onboarded: false,
        }
    }
}

impl Settings {
    pub fn load(path: &PathBuf) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &PathBuf) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }
}

#[cfg(test)]
mod model_default_tests {
    use super::*;
    #[test]
    fn new_installs_get_cohere_and_updates_keep_parakeet() {
        assert_eq!(Settings::default().model, ModelKind::Cohere);
        let old: Settings = serde_json::from_str(r#"{"playSounds": true}"#).unwrap();
        assert_eq!(old.model, ModelKind::Parakeet);
        let chosen: Settings = serde_json::from_str(r#"{"model": "cohere"}"#).unwrap();
        assert_eq!(chosen.model, ModelKind::Cohere);
    }
}
