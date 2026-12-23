//! Preferences that belong to the user rather than to a project: the theme, whether hints show,
//! whether the top bar is folded, and where clips are saved.
//!
//! They're kept in a file in the plugin's folder and shared by every instance in the process, so
//! changing one anywhere changes it everywhere, and new instances start with them. Settings that
//! change what the plugin does with audio (snapping, trimming, clearing on play, pausing in
//! silence) or that depend on it (the waveform's smoothing and gain, the grid offset) are
//! saved with each instance in the project instead.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use crossbeam::atomic::AtomicCell;
use nih_plug::nih_log;
use serde::{Deserialize, Serialize};

use crate::editor::ThemeType;
use crate::files;

/// What's in the file. Missing entries take their defaults, so older and newer files both load.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
struct Stored {
    theme: ThemeType,
    show_hints: bool,
    bar_folded: bool,
    clips_folder: Option<PathBuf>,
    /// Whether the top bar replaces the window's title bar where that's possible. There's no
    /// control for it; it's a way out for hosts that don't cope.
    inline_title_bar: bool,
}

impl Default for Stored {
    fn default() -> Self {
        Self {
            theme: ThemeType::Dark,
            show_hints: true,
            bar_folded: false,
            clips_folder: None,
            inline_title_bar: true,
        }
    }
}

pub(crate) struct Preferences {
    /// Where they're saved. `None` keeps them in memory only (tests).
    file: Option<PathBuf>,
    theme: AtomicCell<ThemeType>,
    show_hints: AtomicBool,
    bar_folded: AtomicBool,
    clips_folder: RwLock<Option<PathBuf>>,
    inline_title_bar: bool,
    /// Instances on different threads could save at the same time.
    saving: Mutex<()>,
}

impl Preferences {
    /// The preferences every instance shares, loaded from disk the first time they're needed.
    pub fn shared() -> Arc<Self> {
        static SHARED: OnceLock<Arc<Preferences>> = OnceLock::new();
        SHARED
            .get_or_init(|| Arc::new(Self::load(files::preferences_file())))
            .clone()
    }

    #[cfg(test)]
    pub fn in_memory() -> Arc<Self> {
        Arc::new(Self::new(Stored::default(), None))
    }

    fn load(file: PathBuf) -> Self {
        let stored = match std::fs::read_to_string(&file) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|error| {
                nih_log!("Ignoring unreadable preferences in {}: {error}", file.display());
                Stored::default()
            }),
            // First run of this version: keep the clips folder an earlier one remembered.
            Err(_) => Stored {
                clips_folder: files::legacy_clip_dir(),
                ..Stored::default()
            },
        };
        Self::new(stored, Some(file))
    }

    fn new(stored: Stored, file: Option<PathBuf>) -> Self {
        Self {
            file,
            theme: AtomicCell::new(stored.theme),
            show_hints: AtomicBool::new(stored.show_hints),
            bar_folded: AtomicBool::new(stored.bar_folded),
            clips_folder: RwLock::new(stored.clips_folder.filter(|folder| folder.is_absolute())),
            inline_title_bar: stored.inline_title_bar,
            saving: Mutex::new(()),
        }
    }

    pub fn theme(&self) -> ThemeType {
        self.theme.load()
    }

    pub fn set_theme(&self, theme: ThemeType) {
        if self.theme.swap(theme) != theme {
            self.save_or_log();
        }
    }

    pub fn show_hints(&self) -> bool {
        self.show_hints.load(Ordering::Relaxed)
    }

    pub fn set_show_hints(&self, show: bool) {
        if self.show_hints.swap(show, Ordering::Relaxed) != show {
            self.save_or_log();
        }
    }

    pub fn bar_folded(&self) -> bool {
        self.bar_folded.load(Ordering::Relaxed)
    }

    pub fn set_bar_folded(&self, folded: bool) {
        if self.bar_folded.swap(folded, Ordering::Relaxed) != folded {
            self.save_or_log();
        }
    }

    pub fn inline_title_bar(&self) -> bool {
        self.inline_title_bar
    }

    /// The folder the user picked for clips, if they did.
    pub fn clips_folder(&self) -> Option<PathBuf> {
        self.clips_folder.read().ok().and_then(|folder| folder.clone())
    }

    /// Uses `folder` for clips from now on. It's used even if it can't be saved for next time.
    pub fn set_clips_folder(&self, folder: PathBuf) -> io::Result<()> {
        if let Ok(mut current) = self.clips_folder.write() {
            *current = Some(folder);
        }
        self.save()
    }

    fn stored(&self) -> Stored {
        Stored {
            theme: self.theme(),
            show_hints: self.show_hints(),
            bar_folded: self.bar_folded(),
            clips_folder: self.clips_folder(),
            inline_title_bar: self.inline_title_bar,
        }
    }

    fn save(&self) -> io::Result<()> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        let _saving = self.saving.lock();
        let text = serde_json::to_string_pretty(&self.stored()).map_err(io::Error::other)?;
        files::write_atomically(file, text.as_bytes())
    }

    fn save_or_log(&self) {
        if let Err(error) = self.save() {
            nih_log!("Couldn't save preferences: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_survive_a_reload() {
        let dir = std::env::temp_dir().join(format!("rsc-preferences-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("preferences.json");

        let preferences = Preferences::load(file.clone());
        assert_eq!(preferences.stored().theme, ThemeType::Dark);
        let folder = std::env::temp_dir().join("Samples");
        preferences.set_theme(ThemeType::Light);
        preferences.set_show_hints(false);
        preferences.set_bar_folded(true);
        preferences.set_clips_folder(folder.clone()).unwrap();

        let reloaded = Preferences::load(file.clone());
        assert_eq!(
            reloaded.stored(),
            Stored {
                theme: ThemeType::Light,
                show_hints: false,
                bar_folded: true,
                clips_folder: Some(folder),
                inline_title_bar: true,
            }
        );

        // Entries that are missing take their defaults; unknown ones are ignored.
        std::fs::write(&file, r#"{ "theme": "light", "something-new": 3 }"#).unwrap();
        let partial = Preferences::load(file.clone()).stored();
        assert_eq!(partial, Stored { theme: ThemeType::Light, ..Stored::default() });

        // A broken file falls back to the defaults.
        std::fs::write(&file, "not json").unwrap();
        assert_eq!(Preferences::load(file).stored(), Stored::default());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
