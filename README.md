# Rolling Sampler Clone

A VST3 plugin that's always recording. Put it on a track and play. When something good happens, select it in the waveform and drag it straight into your DAW. Inspired by Rolling Sampler by Bird's Things.

![Beats mode in the dark theme: a one-bar selection, ready to be dragged out](docs/images/dark.png)

![The light theme with the settings open](docs/images/light-settings.png)

## Features

- **Rolling buffer** of 1 second to 2 minutes, set in seconds or in bars synced to the host's tempo. Resizing it keeps what's already recorded, and *Clear on Play* clears it whenever the transport starts. *Pause when silent* stops recording when there's nothing to hear, so silence doesn't push out what you've played.
- **Drag clips into your DAW**, or copy them with ⌘+C and paste. Clips are saved as WAV files in a folder you choose, with silence trimmed from either end if you like.
- **Quick selections:** drag to select, or double-click a sound to select all of it. Selections snap to a beat grid that follows the song position, and the grid lines itself up with the audio when latency from other plugins makes it arrive late.
- **A view that stays put:** the waveform never scrolls while recording. Pan it with Option+drag or by dragging with the middle mouse button.
- **Readable waveform:** smoothed and centred, with adjustable gain, and smoothing that backs off for long buffers.
- **No title bar** on macOS: the plugin's own top bar moves and closes the window.
- Dark and light themes, a top bar that folds away, and hints for every gesture.
- Audio passes through untouched, and the audio thread never allocates.

| Shortcut | Action |
| --- | --- |
| ⌘+C | Copy the selection |
| ⌘+A | Select everything recorded |
| ⌘+Delete | Clear the buffer |
| Shift+drag | Select again, even from inside the selection |
| Option+scroll | Make the waveform larger or smaller |
| Esc | Deselect |

On Windows and Linux, use Ctrl instead of ⌘, Alt instead of Option, and Ctrl+Backspace to clear the buffer.

## Download and install (macOS)

1. Download [rolling-sampler-clone-macos.zip](https://github.com/danmarkowal/rolling-sampler-clone/releases/latest/download/rolling-sampler-clone-macos.zip), the latest build for Apple Silicon and Intel Macs. Earlier builds are on the [Releases page](https://github.com/danmarkowal/rolling-sampler-clone/releases).
2. Double-click the zip to unpack it, if your browser hasn't already. You get `rolling-sampler-clone.vst3`.
3. Quit your DAW. In Finder, choose *Go → Go to Folder…*, enter `/Library/Audio/Plug-Ins/VST3`, and move `rolling-sampler-clone.vst3` there, replacing any older copy.
4. The plugin isn't notarised by Apple, so macOS blocks a downloaded copy. Allow it by running this in Terminal:

   ```sh
   sudo xattr -dr com.apple.quarantine /Library/Audio/Plug-Ins/VST3/rolling-sampler-clone.vst3
   ```

5. Open your DAW and rescan plugins. In Ableton Live, open *Settings → Plug-Ins*, turn on *Use VST3 Plug-In System Folders*, and click *Rescan*.

## Building

You need [Rust](https://rustup.rs) 1.88 or newer.

```sh
git clone https://github.com/danmarkowal/rolling-sampler-clone.git
cd rolling-sampler-clone
cargo xtask bundle rolling-sampler-clone --release
```

The plugin ends up in `target/bundled/rolling-sampler-clone.vst3`. To try the interface without a DAW, `cargo run --release` starts a standalone version.

## Installing your own build

Copy the bundle into your VST3 folder:

| OS | Folder |
| --- | --- |
| macOS | `/Library/Audio/Plug-Ins/VST3` |
| Windows | `C:\Program Files\Common Files\VST3` |
| Linux | `~/.vst3` |

On macOS:

```sh
rm -rf /Library/Audio/Plug-Ins/VST3/rolling-sampler-clone.vst3
cp -R target/bundled/rolling-sampler-clone.vst3 /Library/Audio/Plug-Ins/VST3/
```

If macOS says "Permission denied", put `sudo` in front of both commands.

Then rescan plugins in your DAW. In Ableton Live, open *Settings → Plug-Ins*, turn on *Use VST3 Plug-In System Folders*, and click *Rescan*.

Every change to the plugin on `master` is built by GitHub Actions and published as a new release.

The plugin has been developed and tested on macOS with Ableton Live 12. It should build on Windows and Linux, but dragging and copying clips aren't implemented there yet.
