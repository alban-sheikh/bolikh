//! Bolikh: private, offline dictation for macOS, Windows and Linux.
//!
//! Flow: global hotkey → microphone capture → Parakeet v3 (local ONNX) →
//! clean-up (fillers, dictionary, voice commands) → paste into the focused app.

mod audio;
mod cohere;
mod engine;
mod history;
mod hotkey;
mod insert;
mod permissions;
mod settings;
mod text;
mod train;
#[cfg(test)]
mod words_tests;

use engine::{Engine, ModelState};
use serde::Serialize;
use settings::{Mode, Settings, Trigger};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_autostart::ManagerExt;

const HUD_W: f64 = 380.0;
const HUD_H: f64 = 84.0;
/// Loudest sample (0…1) below which a recording counts as silence: a muted or wrong microphone.
const SILENT_PEAK: f32 = 0.003;
/// Below this, an empty transcript is blamed on volume rather than on unclear speech.
const QUIET_PEAK: f32 = 0.03;
/// Meter level (0…1, see `audio`) from which a sound counts as speech: about -40 dB.
const VOICE_LEVEL: f32 = 0.33;
/// macOS keeps the transparent HUD permanently ordered-in (click-through) so it
/// never activates the app; elsewhere it is shown/hidden on demand.
const HUD_ALWAYS_VISIBLE: bool = cfg!(target_os = "macos");

#[derive(Default)]
struct Session {
    recording: bool,
    hands_free: bool,
    started: Option<Instant>,
    /// Counts recordings, so a watcher started for one never acts on a later one.
    id: u64,
}

/// What the microphone has heard during the current recording, fed by the level meter.
#[derive(Default)]
struct Voice {
    /// Milliseconds since app start when speech was last heard.
    last_ms: AtomicU64,
    heard: std::sync::atomic::AtomicBool,
}

struct Tray {
    status: MenuItem<tauri::Wry>,
    toggle: MenuItem<tauri::Wry>,
}

pub struct Core {
    app: AppHandle,
    models_root: PathBuf,
    settings_path: PathBuf,
    settings: RwLock<Settings>,
    model: Mutex<ModelState>,
    engine: Engine,
    recorder: audio::Recorder,
    session: Mutex<Session>,
    history: Mutex<history::History>,
    tray: Mutex<Option<Tray>>,
    hud_gen: AtomicU64,
    /// Length in characters of the last dictation typed, for "scratch that".
    last_inserted: Mutex<usize>,
    /// The last dictation typed, kept in memory so the tray menu can copy or paste it again.
    last_text: Mutex<String>,
    epoch: Instant,
    voice: Arc<Voice>,
    /// When the speech model was last needed, for freeing memory when idle.
    last_used: Mutex<Instant>,
    /// True while the model is out of memory because the app was idle (it is still on disk).
    asleep: std::sync::atomic::AtomicBool,
    /// True while the Train page is recording a sentence; the dictation key is ignored meanwhile.
    training: std::sync::atomic::AtomicBool,
    /// Sentences read in the current training session, encoded once. Memory only, never saved.
    train_clips: Mutex<Vec<(String, Vec<transcribe_rs::onnx::parakeet::Encoded>)>>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct HudMsg {
    phase: &'static str,
    text: Option<String>,
    sound: Option<&'static str>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct TriggerOption {
    id: Trigger,
    label: &'static str,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct AppStatus {
    settings: Settings,
    model: ModelState,
    recording: bool,
    permissions: permissions::Permissions,
    triggers: Vec<TriggerOption>,
    trigger_label: &'static str,
    autostart: bool,
    version: String,
    model_size_mb: u64,
    /// Whether the optional Cohere model is already on disk, and its download size.
    cohere_downloaded: bool,
    cohere_size_mb: u64,
}

impl Core {
    fn settings(&self) -> Settings {
        self.settings.read().unwrap().clone()
    }

    fn status(&self) -> AppStatus {
        let settings = self.settings();
        let mut triggers = vec![Trigger::OptRight, Trigger::CtrlRight, Trigger::CmdRight, Trigger::ShiftRight, Trigger::OptLeft];
        if cfg!(target_os = "macos") {
            triggers.push(Trigger::Fn);
        }
        AppStatus {
            trigger_label: settings.trigger.label(),
            settings,
            model: self.model.lock().unwrap().clone(),
            recording: self.session.lock().unwrap().recording,
            permissions: permissions::check(),
            triggers: triggers.into_iter().map(|t| TriggerOption { id: t, label: t.label() }).collect(),
            autostart: self.app.autolaunch().is_enabled().unwrap_or(false),
            version: self.app.package_info().version.to_string(),
            model_size_mb: engine::total_download_bytes(self.engine.kind()) / 1_000_000,
            cohere_downloaded: engine::downloaded(&self.models_root, settings::ModelKind::Cohere),
            cohere_size_mb: engine::total_download_bytes(settings::ModelKind::Cohere) / 1_000_000,
        }
    }

    fn emit_status(&self) {
        let _ = self.app.emit("status", self.status());
        self.refresh_tray();
    }

    fn set_model_state(&self, s: ModelState) {
        let changed_kind = {
            let mut m = self.model.lock().unwrap();
            let changed = std::mem::discriminant(&*m) != std::mem::discriminant(&s);
            *m = s.clone();
            changed
        };
        let _ = self.app.emit("model", s);
        if changed_kind {
            self.emit_status();
        }
    }

    fn prepare_model(self: &Arc<Self>) {
        let core = self.clone();
        std::thread::spawn(move || {
            let c = core.clone();
            if let Err(e) = core.engine.prepare(&move |s| c.set_model_state(s)) {
                log::error!("model: {e}");
                core.set_model_state(ModelState::Failed { error: e });
            }
        });
    }

    fn model_message(&self) -> String {
        match &*self.model.lock().unwrap() {
            ModelState::NotLoaded => "Speech model not loaded".into(),
            ModelState::Downloading { progress } => format!("Downloading speech model… {}%", (progress * 100.0) as u32),
            ModelState::Loading => "Preparing speech model…".into(),
            ModelState::Ready => "Ready".into(),
            ModelState::Failed { .. } => "Speech model failed to load. Open Bolikh to retry.".into(),
        }
    }

    // ---------- HUD ----------

    fn hud(&self, phase: &'static str, text: Option<String>, sound: Option<&'static str>) {
        let sound = if self.settings().play_sounds { sound } else { None };
        let generation = self.hud_gen.fetch_add(1, Ordering::SeqCst) + 1;
        if !HUD_ALWAYS_VISIBLE {
            if let Some(w) = self.app.get_webview_window("hud") {
                if phase != "hidden" {
                    position_hud(&self.app);
                    let _ = w.show();
                    // Re-applied after every show: hiding a GTK window can drop its input shape.
                    let _ = w.set_ignore_cursor_events(true);
                }
                // Hide after the fade-out (or after a message has been read), unless a
                // newer HUD state arrived in the meantime.
                let delay = match phase {
                    "hidden" => Some(260),
                    "message" => Some(2500),
                    _ => None,
                };
                if let Some(ms) = delay {
                    let app = self.app.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(ms));
                        let core = app.state::<Arc<Core>>();
                        if core.hud_gen.load(Ordering::SeqCst) == generation {
                            let _ = w.hide();
                        }
                    });
                }
            }
        } else if phase != "hidden" {
            position_hud(&self.app);
        }
        let _ = self.app.emit_to("hud", "hud", HudMsg { phase, text, sound });
    }

    fn hud_message(&self, text: impl Into<String>) {
        self.hud("message", Some(text.into()), None);
    }

    // ---------- Dictation ----------

    fn start_recording(&self, hands_free: bool) {
        if self.training.load(Ordering::SeqCst) {
            return;
        }
        {
            let s = self.session.lock().unwrap();
            if s.recording {
                return;
            }
        }
        let settings = self.settings();
        let core = self.app.state::<Arc<Core>>().inner().clone();
        if !self.engine.is_ready() {
            if !self.asleep.load(Ordering::SeqCst) {
                self.hud_message(self.model_message());
                return;
            }
            // The model was freed while idle: bring it back while the user is speaking.
            let waker = core.clone();
            std::thread::spawn(move || waker.wake_model());
        }
        *self.last_used.lock().unwrap() = Instant::now();
        if let Err(e) = self.recorder.start(&settings.microphone) {
            self.hud_message(e);
            return;
        }
        self.voice.heard.store(false, Ordering::SeqCst);
        let id = {
            let mut s = self.session.lock().unwrap();
            s.recording = true;
            s.hands_free = hands_free;
            s.started = Some(Instant::now());
            s.id += 1;
            s.id
        };
        if settings.auto_stop_seconds > 0 {
            core.watch_for_pause(id, settings.auto_stop_seconds);
        }
        self.hud(if hands_free { "handsFree" } else { "listening" }, None, Some("start"));
        self.emit_status();
    }

    fn stop_recording(self: &Arc<Self>) {
        let started = {
            let mut s = self.session.lock().unwrap();
            if !s.recording {
                return;
            }
            s.recording = false;
            s.started.take()
        };
        let (samples, rate) = self.recorder.stop();
        let duration = started.map(|t| t.elapsed().as_secs_f32()).unwrap_or(0.0);
        self.emit_status();

        if duration < 0.25 || samples.len() < (rate as usize / 4) {
            self.hud("hidden", None, None);
            return;
        }
        // A muted, unplugged or wrong microphone gives near-silence: say so instead of transcribing it.
        let peak = audio::peak(&samples);
        if peak < SILENT_PEAK {
            self.hud_message("No sound from the microphone");
            return;
        }
        self.hud("transcribing", None, Some("stop"));

        let core = self.clone();
        std::thread::spawn(move || {
            let audio16k = audio::resample_to_16k(&samples, rate);
            let speech = audio::trim_silence(&audio16k);
            // No-op unless the model was freed while idle and is still loading.
            core.wake_model();
            *core.last_used.lock().unwrap() = Instant::now();
            let raw = match core.engine.transcribe_16k(speech) {
                Ok(t) => t,
                Err(e) => {
                    core.hud_message(e);
                    return;
                }
            };
            let settings = core.settings();
            // Local test builds only (cargo feature "keep-audio", never in releases): keep the
            // dictation's sound so the speech models can be compared on the user's real voice.
            #[cfg(feature = "keep-audio")]
            keep_test_audio(&core.models_root, speech, &raw, settings.model);
            if settings.voice_commands && text::is_scratch_only(&raw, settings.command_lead_word) {
                core.scratch_last();
                return;
            }
            let text = text::process(&raw, &settings);
            if text.trim().is_empty() {
                core.hud_message(if peak < QUIET_PEAK { "Too quiet, speak closer to the microphone" } else { "Didn't catch that" });
                return;
            }
            core.hud("hidden", None, None);
            core.insert(text.clone(), settings.restore_clipboard, settings.linux_paste);
            *core.last_text.lock().unwrap() = text.trim().to_string();
            {
                let ts = now_ms();
                let mut history = core.history.lock().unwrap();
                history.add(history::Item { text: text.trim().to_string(), ts, duration }, settings.keep_history);
                history.prune(settings.history_days, ts);
            }
            let _ = core.app.emit("history", ());
        });
    }

    /// The last dictation: from this session, or else the newest one in history.
    fn last_dictation(&self) -> String {
        let last = self.last_text.lock().unwrap().clone();
        if !last.is_empty() {
            return last;
        }
        self.history.lock().unwrap().items.first().map(|i| i.text.clone()).unwrap_or_default()
    }

    /// Ends a hands-free recording once speech has been heard and then `secs` of quiet follow.
    /// Recordings made by holding the key are left alone: the key decides those.
    fn watch_for_pause(self: Arc<Self>, id: u64, secs: u32) {
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(150));
            {
                let s = self.session.lock().unwrap();
                if !s.recording || s.id != id {
                    return;
                }
                if !s.hands_free {
                    continue;
                }
            }
            let quiet_ms = (self.epoch.elapsed().as_millis() as u64).saturating_sub(self.voice.last_ms.load(Ordering::Relaxed));
            if self.voice.heard.load(Ordering::SeqCst) && quiet_ms >= secs as u64 * 1000 {
                self.stop_recording();
                return;
            }
        });
    }

    /// Loads the model again after it was freed while idle. Blocking; safe to call from several
    /// threads, and does nothing when the model is already in memory.
    fn wake_model(&self) {
        if !self.asleep.load(Ordering::SeqCst) {
            return;
        }
        match self.engine.load() {
            Ok(()) => self.asleep.store(false, Ordering::SeqCst),
            Err(e) => log::error!("model: {e}"),
        }
    }

    /// Frees the speech model's memory after the idle time chosen in Settings. Runs for the
    /// life of the app; the model comes back from disk on the next dictation.
    fn watch_for_idle(self: Arc<Self>) {
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(30));
            let minutes = self.settings().idle_unload_minutes as u64;
            if minutes == 0 || !self.engine.is_ready() || self.session.lock().unwrap().recording {
                continue;
            }
            if self.last_used.lock().unwrap().elapsed() >= Duration::from_secs(minutes * 60) {
                self.asleep.store(true, Ordering::SeqCst);
                self.engine.unload();
                log::info!("speech model freed after {minutes} idle minutes");
            }
        });
    }

    fn cancel_recording(&self) {
        {
            let mut s = self.session.lock().unwrap();
            if !s.recording {
                return;
            }
            s.recording = false;
        }
        let _ = self.recorder.stop();
        self.hud_message("Cancelled");
        self.emit_status();
    }

    fn insert(self: &Arc<Self>, text: String, restore: bool, linux_paste: settings::LinuxPaste) {
        let core = self.clone();
        // Keyboard simulation must run on the main thread on macOS.
        let _ = self.app.run_on_main_thread(move || {
            let saved = if restore { Some(insert::snapshot()) } else { None };
            match insert::paste(&text, linux_paste) {
                insert::Outcome::Pasted => {
                    *core.last_inserted.lock().unwrap() = text.chars().count();
                    if let Some(saved) = saved {
                        let app = core.app.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(700));
                            let _ = app.run_on_main_thread(move || insert::restore(saved, &text));
                        });
                    }
                }
                insert::Outcome::CopiedOnly(reason) => {
                    log::warn!("auto-paste unavailable: {reason}");
                    core.hud_message("Copied: press paste to insert");
                }
            }
        });
    }

    /// "Scratch that" said on its own: backspace over the previous dictation.
    fn scratch_last(self: &Arc<Self>) {
        let count = std::mem::take(&mut *self.last_inserted.lock().unwrap());
        if count == 0 {
            self.hud_message("Nothing to scratch");
            return;
        }
        self.hud("hidden", None, None);
        let core = self.clone();
        let _ = self.app.run_on_main_thread(move || {
            if let Err(reason) = insert::backspace(count) {
                log::warn!("scratch that failed: {reason}");
                core.hud_message("Couldn't delete the last dictation");
            }
        });
    }

    // ---------- Tray ----------

    fn refresh_tray(&self) {
        let recording = self.session.lock().unwrap().recording;
        let status = if recording {
            "Listening…".to_string()
        } else if self.engine.is_ready() {
            format!("Ready: hold {} to dictate", self.settings().trigger.label())
        } else {
            self.model_message()
        };
        // Copy the menu items out before changing them: from a background thread, set_text waits
        // for the main thread, which may itself be waiting for this lock (a freeze when switching models).
        let items = self.tray.lock().unwrap().as_ref().map(|t| (t.status.clone(), t.toggle.clone()));
        if let Some((status_item, toggle)) = items {
            let _ = status_item.set_text(status);
            let _ = toggle.set_text(if recording { "Stop dictation" } else { "Start dictation (hands-free)" });
        }
    }
}

impl hotkey::Handler for Arc<Core> {
    fn trigger(&self) -> (Trigger, Mode) {
        let s = self.settings.read().unwrap();
        (s.trigger, s.mode)
    }
    fn is_recording(&self) -> bool {
        self.session.lock().unwrap().recording
    }
    fn start(&self, hands_free: bool) {
        self.start_recording(hands_free)
    }
    fn stop(&self) {
        self.stop_recording()
    }
    fn cancel(&self) {
        self.cancel_recording()
    }
    fn set_hands_free(&self) {
        let mut s = self.session.lock().unwrap();
        if s.recording && !s.hands_free {
            s.hands_free = true;
            drop(s);
            self.hud("handsFree", None, None);
        }
    }
}

fn position_hud(app: &AppHandle) {
    let Some(w) = app.get_webview_window("hud") else { return };
    // Prefer the monitor under the cursor, fall back to the primary one.
    let monitor = app
        .cursor_position()
        .ok()
        .and_then(|p| app.monitor_from_point(p.x, p.y).ok().flatten())
        .or_else(|| w.primary_monitor().ok().flatten());
    if let Some(m) = monitor {
        let scale = m.scale_factor();
        let area = m.work_area();
        let x = area.position.x as f64 + (area.size.width as f64 - HUD_W * scale) / 2.0;
        let at_top = app.state::<Arc<Core>>().settings().hud_at_top;
        let y = if at_top {
            area.position.y as f64 + 24.0 * scale
        } else {
            area.position.y as f64 + area.size.height as f64 - (HUD_H + 24.0) * scale
        };
        let _ = w.set_position(tauri::PhysicalPosition::new(x as i32, y as i32));
    }
}

fn create_hud(app: &tauri::App) -> tauri::Result<()> {
    // Transparent, click-through, never focusable.
    let hud = WebviewWindowBuilder::new(app, "hud", WebviewUrl::App("hud.html".into()))
        .title("Bolikh HUD")
        .inner_size(HUD_W, HUD_H)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible_on_all_workspaces(true)
        .focused(false)
        .focusable(false)
        .visible(HUD_ALWAYS_VISIBLE)
        .build()?;
    // Only on a visible window: on Linux, GTK has no native window until the window is
    // shown, and tao panics (aborting the app) if click-through is set before that.
    if HUD_ALWAYS_VISIBLE {
        let _ = hud.set_ignore_cursor_events(true);
    }
    position_hud(app.handle());
    Ok(())
}

fn create_tray(app: &tauri::App, core: Arc<Core>) -> tauri::Result<Tray> {
    let status = MenuItem::with_id(app, "status", "Starting…", false, None::<&str>)?;
    let toggle = MenuItem::with_id(app, "toggle", "Start dictation (hands-free)", true, None::<&str>)?;
    let paste_last = MenuItem::with_id(app, "paste-last", "Paste last dictation", true, None::<&str>)?;
    let copy_last = MenuItem::with_id(app, "copy-last", "Copy last dictation", true, None::<&str>)?;
    let open = MenuItem::with_id(app, "settings", "Settings…", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Bolikh", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &status,
            &PredefinedMenuItem::separator(app)?,
            &toggle,
            &paste_last,
            &copy_last,
            &PredefinedMenuItem::separator(app)?,
            &open,
            &PredefinedMenuItem::separator(app)?,
            &quit,
        ],
    )?;
    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray.png"))?;
    TrayIconBuilder::with_id("main")
        .icon(icon)
        .icon_as_template(true)
        .tooltip("Bolikh")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(move |app, e| match e.id().as_ref() {
            "toggle" => {
                let recording = core.session.lock().unwrap().recording;
                if recording { core.stop_recording() } else { core.start_recording(true) }
            }
            "paste-last" | "copy-last" => {
                let text = core.last_dictation();
                if text.is_empty() {
                    core.hud_message("Nothing dictated yet");
                } else if e.id().as_ref() == "copy-last" {
                    insert::copy(&text);
                    core.hud_message("Copied");
                } else {
                    let s = core.settings();
                    core.insert(text, s.restore_clipboard, s.linux_paste);
                }
            }
            "settings" => show_main(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .build(app)?;
    Ok(Tray { status, toggle })
}

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

// ---------- Commands (called from the UI) ----------

type CoreState<'a> = tauri::State<'a, Arc<Core>>;

#[tauri::command]
fn get_status(core: CoreState) -> AppStatus {
    core.status()
}

#[tauri::command]
fn save_settings(core: CoreState, settings: Settings) {
    core.engine.set_words(listen_words(&settings));
    // A different speech model was picked: drop the old one, then download (first time) and load
    // the new one, off the main thread so the window never waits for a model that is still loading.
    if core.engine.kind() != settings.model {
        let (c, kind) = (core.inner().clone(), settings.model);
        std::thread::spawn(move || {
            if c.engine.set_kind(kind) {
                c.set_model_state(ModelState::NotLoaded);
                c.prepare_model();
            }
        });
    }
    *core.settings.write().unwrap() = settings.clone();
    settings.save(&core.settings_path);
    if core.history.lock().unwrap().prune(settings.history_days, now_ms()) {
        let _ = core.app.emit("history", ());
    }
    core.emit_status();
}

#[tauri::command]
fn get_history(core: CoreState) -> Vec<history::Item> {
    core.history.lock().unwrap().items.clone()
}

#[tauri::command]
fn clear_history(core: CoreState) {
    core.history.lock().unwrap().clear();
}

#[tauri::command]
fn get_totals(core: CoreState) -> history::Totals {
    core.history.lock().unwrap().totals
}

/// Writes exported history to the Downloads folder and returns the file's path.
#[tauri::command]
fn export_history(app: AppHandle, name: String, text: String) -> Result<String, String> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')) || name.starts_with('.') {
        return Err("Invalid file name".into());
    }
    let dir = app.path().download_dir().map_err(|e| e.to_string())?;
    let path = dir.join(name);
    std::fs::write(&path, text).map_err(|e| format!("Could not save the file: {e}"))?;
    Ok(path.display().to_string())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateInfo {
    current: String,
    latest: String,
    newer: bool,
}

/// Whether `latest` is a higher version number than `current` ("0.2.10" > "0.2.9").
fn is_newer(latest: &str, current: &str) -> bool {
    let parts = |v: &str| v.trim_start_matches('v').split('.').map(|p| p.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    parts(latest) > parts(current)
}

/// Asks GitHub for the newest published release. Runs only when the user clicks the button;
/// nothing about the user or their dictations is sent.
#[tauri::command]
async fn check_update(app: AppHandle) -> Result<UpdateInfo, String> {
    let current = app.package_info().version.to_string();
    let latest = tauri::async_runtime::spawn_blocking(|| -> Result<String, String> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent("Bolikh")
            .build()
            .map_err(|e| e.to_string())?;
        let body = client
            .get("https://api.github.com/repos/alban-sheikh/bolikh/releases/latest")
            .send()
            .and_then(|r| r.error_for_status())
            .and_then(|r| r.text())
            .map_err(|_| "Could not reach the update server. Check your internet connection.".to_string())?;
        let json: serde_json::Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
        json["tag_name"].as_str().map(|t| t.trim_start_matches('v').to_string()).ok_or_else(|| "Unexpected answer from the update server.".to_string())
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(UpdateInfo { newer: is_newer(&latest, &current), current, latest })
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[tauri::command]
fn copy_text(text: String) -> bool {
    insert::copy(&text)
}

#[tauri::command]
fn retry_model(core: CoreState) {
    core.prepare_model();
}

#[tauri::command]
fn open_permission_settings() {
    permissions::open_settings();
}

#[tauri::command]
fn toggle_dictation(core: CoreState) {
    let recording = core.session.lock().unwrap().recording;
    if recording {
        core.stop_recording();
    } else {
        core.start_recording(true);
    }
}

#[tauri::command]
fn set_autostart(app: AppHandle, enabled: bool) -> bool {
    let al = app.autolaunch();
    let _ = if enabled { al.enable() } else { al.disable() };
    al.is_enabled().unwrap_or(false)
}

/// The program inside the app was renamed (aazad-voice → Bolikh). An "Open at login" entry made
/// by an older version still points at the old file, so rewrite it when the path no longer matches.
#[cfg(target_os = "macos")]
fn refresh_login_item(app: &AppHandle) {
    let al = app.autolaunch();
    if !al.is_enabled().unwrap_or(false) {
        return;
    }
    let (Ok(exe), Some(home)) = (std::env::current_exe(), std::env::var_os("HOME")) else { return };
    let plist = std::path::Path::new(&home).join("Library/LaunchAgents/Bolikh.plist");
    let current = std::fs::read_to_string(&plist).unwrap_or_default();
    if !current.contains(&*exe.to_string_lossy()) {
        let _ = al.disable();
        if let Err(e) = al.enable() {
            log::warn!("could not refresh the login item: {e}");
        }
    }
}

/// Microphones to offer in Settings. Empty on Linux, where the sound server's own device choice
/// is followed (raw ALSA device names are not something to pick from).
#[tauri::command]
async fn list_microphones() -> Vec<String> {
    if cfg!(target_os = "linux") {
        return Vec::new();
    }
    // Asking the system for its devices can take a moment; keep it off the main thread.
    tauri::async_runtime::spawn_blocking(audio::input_devices).await.unwrap_or_default()
}

/// Records ~1.5 s and reports the peak level, so onboarding can confirm the mic works
/// (and triggers the OS microphone permission prompt).
#[tauri::command]
async fn test_microphone(core: tauri::State<'_, Arc<Core>>) -> Result<f32, String> {
    let core = core.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        if core.session.lock().unwrap().recording {
            return Err("Dictation in progress".to_string());
        }
        core.recorder.start(&core.settings().microphone)?;
        std::thread::sleep(Duration::from_millis(1500));
        let (samples, _) = core.recorder.stop();
        if samples.is_empty() {
            return Err("No audio received. Check microphone permission.".into());
        }
        Ok(audio::peak(&samples))
    })
    .await
    .map_err(|e| e.to_string())?
}

// ---------- Training ----------

/// Starts recording one training sentence. Nothing is typed; `train_stop` returns the text.
#[tauri::command]
async fn train_start(core: tauri::State<'_, Arc<Core>>) -> Result<(), String> {
    let core = core.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        if core.session.lock().unwrap().recording {
            return Err("Dictation in progress".to_string());
        }
        if !core.engine.is_ready() && !core.asleep.load(Ordering::SeqCst) {
            return Err(core.model_message());
        }
        if core.training.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let waker = core.clone();
        std::thread::spawn(move || waker.wake_model());
        core.recorder.start(&core.settings().microphone).inspect_err(|_| core.training.store(false, Ordering::SeqCst))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Stops the training recording and returns what the model heard with plain decoding, so the
/// user sees how Bolikh hears them before training. The sentence is kept in memory for tuning.
#[tauri::command]
async fn train_stop(core: tauri::State<'_, Arc<Core>>, meant: String) -> Result<String, String> {
    let core = core.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        if !core.training.swap(false, Ordering::SeqCst) {
            return Err("Not recording".to_string());
        }
        let (samples, rate) = core.recorder.stop();
        if samples.len() < rate as usize / 2 {
            return Err("That was too short. Click the microphone, read the whole sentence, then click again.".into());
        }
        if audio::peak(&samples) < SILENT_PEAK {
            return Err("No sound from the microphone".into());
        }
        let audio16k = audio::resample_to_16k(&samples, rate);
        core.wake_model();
        *core.last_used.lock().unwrap() = Instant::now();
        let encoded = core.engine.encode_16k(audio::trim_silence(&audio16k))?;
        let heard = core.engine.decode(&encoded, None)?;
        let mut clips = core.train_clips.lock().unwrap();
        clips.retain(|(m, _)| m != &meant);
        clips.push((meant, encoded));
        Ok(text::remove_fillers(&heard).trim().to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Forgets the sentences of an earlier training session.
#[tauri::command]
fn train_reset(core: CoreState) {
    core.train_clips.lock().unwrap().clear();
}

/// Tries several strengths on the sentences just read and picks the one that gets the user's
/// words right most often without changing the sentences that don't contain them.
#[tauri::command]
async fn train_tune(core: tauri::State<'_, Arc<Core>>, words: Vec<String>) -> Result<train::Tuning, String> {
    let core = core.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let clips = core.train_clips.lock().unwrap();
        let mut runs = Vec::new();
        for (meant, encoded) in clips.iter() {
            let before = core.engine.decode(encoded, None)?;
            let mut after = Vec::new();
            for &s in train::STRENGTHS {
                after.push(core.engine.decode(encoded, engine::Words::new(&words, s).as_ref())?);
            }
            runs.push(train::Run { meant: meant.clone(), before, after });
        }
        Ok(train::tune(&runs, &words))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn train_cancel(core: CoreState) {
    if core.training.swap(false, Ordering::SeqCst) {
        let _ = core.recorder.stop();
    }
}

/// Compares the sentence as meant with what was heard, and suggests safe Dictionary fixes.
#[tauri::command]
fn train_check(meant: String, heard: String) -> train::Check {
    train::check(&meant, &heard)
}

/// What the decoder listens for: the user's words and, once there are some, the spoken
/// commands that start with the app's name. Fast speech often loses a word of those
/// ("Bolikh scratch that" heard as "boli that"); plain "scratch that" is left out so an
/// ordinary sentence can never be pushed into deleting text.
fn listen_words(s: &Settings) -> Option<engine::Words> {
    if s.words.is_empty() {
        return None;
    }
    let mut words = s.words.clone();
    if s.voice_commands {
        words.extend(["Bolikh scratch that", "Bolikh delete that", "Bolikh new line", "Bolikh new paragraph"].map(String::from));
    }
    engine::Words::new(&words, s.word_strength)
}

/// Everyday words make poor words to listen for.
#[tauri::command]
fn train_is_everyday(word: String) -> bool {
    train::is_everyday(&word)
}

/// A dictation corrected in History.
#[tauri::command]
fn update_history(core: CoreState, ts: i64, text: String) {
    // No "history" event: the page already shows the new text, and a reload would drop
    // the "Always write…?" questions it is about to show.
    core.history.lock().unwrap().update(ts, text);
}

/// Writes `<app data>/test-audio/<time>.wav` (16 kHz mono) and a .txt with the model and its text.
#[cfg(feature = "keep-audio")]
fn keep_test_audio(models_root: &std::path::Path, speech: &[f32], raw: &str, model: settings::ModelKind) {
    let Some(dir) = models_root.parent().map(|d| d.join("test-audio")) else { return };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let name = now_ms().to_string();
    let data: Vec<u8> = speech.iter().flat_map(|s| ((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes()).collect();
    let mut wav = Vec::with_capacity(44 + data.len());
    wav.extend(b"RIFF");
    wav.extend((36 + data.len() as u32).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(16_000u32.to_le_bytes());
    wav.extend(32_000u32.to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend((data.len() as u32).to_le_bytes());
    wav.extend(data);
    let _ = std::fs::write(dir.join(format!("{name}.wav")), wav);
    let _ = std::fs::write(dir.join(format!("{name}.txt")), format!("{model:?}\n{raw}\n"));
}

/// Linux display-stack workarounds; must run before GTK/WebKit initialise.
#[cfg(target_os = "linux")]
fn linux_env_fixes() {
    let unset = |k: &str| std::env::var_os(k).is_none();
    // WebKitGTK's DMA-BUF renderer crashes ("Error 71 (Protocol error)") or renders a
    // blank window on many Wayland / NVIDIA setups.
    if unset("WEBKIT_DISABLE_DMABUF_RENDERER") {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }
    // Wayland forbids apps from positioning windows or keeping them on top, which the
    // floating HUD needs; XWayland keeps it bottom-centre, click-through and unfocused.
    if std::env::var_os("WAYLAND_DISPLAY").is_some() && std::env::var_os("DISPLAY").is_some() && unset("GDK_BACKEND") {
        std::env::set_var("GDK_BACKEND", "x11");
    }
}

pub fn run() {
    #[cfg(target_os = "linux")]
    linux_env_fixes();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,ort=warn")).init();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_main(app)))
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, None))
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            get_status,
            save_settings,
            get_history,
            clear_history,
            copy_text,
            retry_model,
            open_permission_settings,
            toggle_dictation,
            set_autostart,
            test_microphone,
            list_microphones,
            get_totals,
            export_history,
            check_update,
            train_start,
            train_stop,
            train_cancel,
            train_check,
            train_reset,
            train_is_everyday,
            train_tune,
            update_history
        ])
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            #[cfg(target_os = "macos")]
            refresh_login_item(app.handle());

            let handle = app.handle().clone();
            let config_dir = app.path().app_config_dir()?;
            let data_dir = app.path().app_data_dir()?;
            let settings_path = config_dir.join("settings.json");
            let settings = Settings::load(&settings_path);

            // Throttled mic level → HUD meter (~30 fps).
            let last_level = Arc::new(AtomicU64::new(0));
            let level_app = handle.clone();
            let epoch = Instant::now();
            let voice = Arc::new(Voice::default());
            let heard = voice.clone();
            let recorder = audio::Recorder::new(Arc::new(move |level: f32| {
                if level >= VOICE_LEVEL {
                    heard.last_ms.store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
                    heard.heard.store(true, Ordering::SeqCst);
                }
                let now = epoch.elapsed().as_millis() as u64;
                if now.saturating_sub(last_level.load(Ordering::Relaxed)) >= 33 {
                    last_level.store(now, Ordering::Relaxed);
                    let _ = level_app.emit_to("hud", "level", level);
                }
            }));

            let core = Arc::new(Core {
                app: handle.clone(),
                settings_path,
                settings: RwLock::new(settings.clone()),
                model: Mutex::new(ModelState::NotLoaded),
                models_root: data_dir.join("models"),
                engine: {
                    let e = Engine::new(data_dir.join("models"), settings.model);
                    e.set_words(listen_words(&settings));
                    e
                },
                recorder,
                session: Mutex::new(Session::default()),
                history: Mutex::new(history::History::load(data_dir.join("history.json"))),
                tray: Mutex::new(None),
                hud_gen: AtomicU64::new(0),
                last_inserted: Mutex::new(0),
                last_text: Mutex::new(String::new()),
                epoch,
                voice,
                last_used: Mutex::new(Instant::now()),
                asleep: std::sync::atomic::AtomicBool::new(false),
                training: std::sync::atomic::AtomicBool::new(false),
                train_clips: Mutex::new(Vec::new()),
            });
            app.manage(core.clone());
            core.clone().watch_for_idle();
            core.history.lock().unwrap().prune(settings.history_days, now_ms());

            // The HUD and tray are conveniences: if the desktop can't provide them
            // (e.g. no system-tray support on Linux), log it and keep the app running.
            if let Err(e) = create_hud(app) {
                log::error!("could not create HUD window: {e}");
            }
            // libappindicator panics (rather than erroring) when the tray library is
            // missing on Linux, so guard it.
            let tray = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| create_tray(app, core.clone())));
            match tray {
                Ok(Ok(t)) => *core.tray.lock().unwrap() = Some(t),
                Ok(Err(e)) => log::error!("could not create tray icon: {e}"),
                Err(_) => log::error!("system tray unavailable (install libayatana-appindicator3-1)"),
            }
            let has_tray = core.tray.lock().unwrap().is_some();

            // Closing the settings window just hides it; the app lives in the tray.
            if let Some(main) = app.get_webview_window("main") {
                let w = main.clone();
                main.on_window_event(move |e| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = e {
                        api.prevent_close();
                        let _ = w.hide();
                    }
                });
            }

            hotkey::spawn(Arc::new(core.clone()));
            core.prepare_model();
            core.refresh_tray();

            // Without a tray icon the window is the only way in, so always show it.
            if !has_tray || !settings.onboarded || !permissions::check().all_ok() {
                show_main(&handle);
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Bolikh")
        .run(|_app, event| {
            // Keep running in the tray when all windows are closed.
            if let tauri::RunEvent::ExitRequested { api, code, .. } = event {
                if code.is_none() {
                    api.prevent_exit();
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::is_newer;

    #[test]
    fn compares_versions_by_number() {
        assert!(is_newer("0.2.10", "0.2.9"));
        assert!(is_newer("v0.3.0", "0.2.9"));
        assert!(!is_newer("0.2.9", "0.2.9"));
        assert!(!is_newer("0.2.8", "0.2.9"));
    }
}
