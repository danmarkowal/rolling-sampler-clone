//! The plugin's own folder for files that outlive a project: saved clips and the user's
//! preferences.
//!
//! DAWs usually reference a dropped file in place rather than copying it, so clips go into a
//! persistent folder instead of a temp directory.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The file the user's preferences are kept in (see [`crate::preferences`]).
const PREFERENCES_FILE: &str = "preferences.json";
/// Where earlier versions remembered the last clips folder the user picked.
const LEGACY_FOLDER_FILE: &str = "clips-folder.txt";

fn app_dir() -> PathBuf {
    dirs_next::config_dir()
        .or_else(dirs_next::home_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("danmarkowal")
        .join("rolling-sampler-clone")
}

/// The clips folder until the user picks one.
pub(crate) fn default_clip_dir() -> PathBuf {
    app_dir().join("clips")
}

pub(crate) fn preferences_file() -> PathBuf {
    app_dir().join(PREFERENCES_FILE)
}

/// The clips folder an earlier version remembered, if any.
pub(crate) fn legacy_clip_dir() -> Option<PathBuf> {
    legacy_clip_dir_in(&app_dir())
}

fn legacy_clip_dir_in(dir: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(dir.join(LEGACY_FOLDER_FILE)).ok()?;
    let folder = PathBuf::from(text.trim_end_matches(['\r', '\n']));
    folder.is_absolute().then_some(folder)
}

/// Replaces `path` with `contents`, creating its folder if needed. The contents go to a temporary
/// file first, so a crash can't leave half a file behind.
pub(crate) fn write_atomically(path: &Path, contents: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.tmp", std::process::id()));
    fs::write(&temporary, contents)?;
    fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_replaced_whole_and_the_old_folder_is_found() {
        let dir = std::env::temp_dir().join(format!("rsc-files-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join("nested").join("file.txt");
        write_atomically(&file, b"first").unwrap();
        write_atomically(&file, b"second").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "second");
        assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1, "no temporary file left");

        assert_eq!(legacy_clip_dir_in(&dir), None);
        let folder = std::env::temp_dir().join("My Samples");
        fs::write(dir.join(LEGACY_FOLDER_FILE), format!("{}\n", folder.display())).unwrap();
        assert_eq!(legacy_clip_dir_in(&dir), Some(folder));
        // Relative paths (e.g. a hand-edited file) are ignored.
        fs::write(dir.join(LEGACY_FOLDER_FILE), "clips\n").unwrap();
        assert_eq!(legacy_clip_dir_in(&dir), None);
        fs::remove_dir_all(&dir).unwrap();
    }
}
