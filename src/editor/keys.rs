//! How keyboard shortcuts are written: the modifier, a plus, then the key (`⌘+C`, `Ctrl+C`).
//! The fonts have ⌘ but not ⌥, ⇧ or ⌫, so the other keys are spelled out.

pub(crate) struct KeyNames {
    pub alt: &'static str,
    pub command: &'static str,
    pub shift: &'static str,
    pub backspace: &'static str,
}

#[cfg(target_os = "macos")]
pub(crate) const KEYS: KeyNames = KeyNames {
    alt: "Option",
    command: "⌘",
    shift: "Shift",
    backspace: "Delete",
};

#[cfg(not(target_os = "macos"))]
pub(crate) const KEYS: KeyNames = KeyNames {
    alt: "Alt",
    command: "Ctrl",
    shift: "Shift",
    backspace: "Backspace",
};

/// A modifier held with a key or a mouse action, e.g. `⌘+C` or `Shift+drag`.
pub(crate) fn chord(modifier: &str, key: &str) -> String {
    format!("{modifier}+{key}")
}
