//! Renders the editor offscreen to BMP files, to check layout, themes and animation states
//! without a plugin host:
//!
//! ```sh
//! PREVIEW_DIR=/some/dir cargo test --release render_previews -- --ignored
//! ```
//!
//! egui's triangles are rasterized in software, blending in gamma space like the plugin's
//! OpenGL painter does.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use nih_plug_egui::egui::{
    ClippedPrimitive, Color32, Context, Event, Id, ImageData, Key, Modifiers, MouseWheelUnit, PointerButton, Pos2,
    RawInput, Rect, TextureId, ViewportId, epaint::Primitive, pos2, vec2,
};

use super::{EditorState, ThemeType, build_fonts};
use crate::RollingSamplerCloneParams;
use crate::buffer_size::BufferSizeUnit;
use crate::preferences::Preferences;
use crate::recorder::{Recorder, RecorderWriter};
use crate::shared::SharedState;

const PPP: f32 = 2.0;
const SAMPLE_RATE: f32 = 48_000.0;
const FRAME: f64 = 1.0 / 60.0;

struct Image {
    width: usize,
    height: usize,
    pixels: Vec<Color32>,
}

struct Harness {
    ctx: Context,
    state: EditorState,
    params: Arc<RollingSamplerCloneParams>,
    /// Stands in for the audio thread, to keep recording while the editor is open.
    writer: RecorderWriter,
    size: (f32, f32),
    time: f64,
    pointer: Pos2,
    modifiers: Modifiers,
    textures: HashMap<TextureId, Image>,
    primitives: Vec<ClippedPrimitive>,
}

impl Harness {
    fn new(size: (f32, f32), theme: ThemeType, unit: BufferSizeUnit, recorded_seconds: f32) -> Self {
        Self::with_audio(size, theme, unit, synthetic_audio(recorded_seconds))
    }

    fn with_audio(size: (f32, f32), theme: ThemeType, unit: BufferSizeUnit, audio: [Vec<f32>; 2]) -> Self {
        let params = Arc::new(RollingSamplerCloneParams::default());
        let prefs = Preferences::in_memory();
        prefs.set_theme(theme);
        params.buffer_size.unit.store(unit);

        let shared = Arc::new(SharedState::default());
        let recorder = Arc::new(Recorder::for_sample_rate(SAMPLE_RATE, 2));
        let mut writer = RecorderWriter::new(recorder.clone());
        let [left, right] = audio;
        for start in (0..left.len()).step_by(512) {
            let end = (start + 512).min(left.len());
            writer.write(&[&left[start..end], &right[start..end]]);
        }
        shared.publish_recorder(recorder);

        let ctx = Context::default();
        build_fonts(&ctx);
        let mut harness = Self {
            ctx,
            state: EditorState::new(shared, prefs),
            params,
            writer,
            size,
            time: 10.0,
            pointer: Pos2::ZERO,
            modifiers: Modifiers::NONE,
            textures: HashMap::new(),
            primitives: Vec::new(),
        };
        // egui doesn't count the very first pointer event as movement, so a pointer that
        // teleports onto a widget looks like it has rested there forever and gets a tooltip at
        // once. Real pointers arrive from somewhere; start this one inside the window.
        harness.move_to(pos2(size.0 - 3.0, size.1 / 2.0));
        harness
    }

    fn frame(&mut self, events: Vec<Event>) {
        self.time += FRAME;
        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(self.size.0, self.size.1))),
            time: Some(self.time),
            predicted_dt: FRAME as f32,
            events,
            modifiers: self.modifiers,
            focused: true,
            ..Default::default()
        };
        raw.viewports.entry(ViewportId::ROOT).or_default().native_pixels_per_point = Some(PPP);

        let params = self.params.clone();
        let egui_state = params.egui_state.clone();
        let state = &mut self.state;
        let output = self.ctx.run(raw, |ctx| state.update(ctx, &params, &egui_state));

        for (id, delta) in output.textures_delta.set {
            let [width, height] = delta.image.size();
            let pixels: Vec<Color32> = match &delta.image {
                ImageData::Color(image) => image.pixels.clone(),
                ImageData::Font(image) => image.srgba_pixels(None).collect(),
            };
            match delta.pos {
                None => {
                    self.textures.insert(id, Image { width, height, pixels });
                }
                Some([x0, y0]) => {
                    let texture = self.textures.get_mut(&id).expect("patch for unknown texture");
                    for y in 0..height {
                        for x in 0..width {
                            texture.pixels[(y0 + y) * texture.width + x0 + x] = pixels[y * width + x];
                        }
                    }
                }
            }
        }
        self.primitives = self.ctx.tessellate(output.shapes, output.pixels_per_point);
    }

    fn wait(&mut self, seconds: f64) {
        for _ in 0..(seconds / FRAME).ceil() as usize {
            self.frame(Vec::new());
        }
    }

    /// Shows frames while a steady tone is being recorded, like when the transport is playing.
    fn record(&mut self, seconds: f64) {
        let block = [0.5f32; (SAMPLE_RATE as f64 * FRAME) as usize];
        for _ in 0..(seconds / FRAME).ceil() as usize {
            self.writer.write(&[&block, &block]);
            self.frame(Vec::new());
        }
    }

    fn move_to(&mut self, pos: Pos2) {
        self.pointer = pos;
        self.frame(vec![Event::PointerMoved(pos)]);
    }

    fn button(&mut self, pressed: bool) {
        self.frame(vec![Event::PointerButton {
            pos: self.pointer,
            button: PointerButton::Primary,
            pressed,
            modifiers: self.modifiers,
        }]);
    }

    fn click(&mut self, pos: Pos2) {
        self.move_to(pos);
        self.button(true);
        self.button(false);
    }

    fn drag(&mut self, from: Pos2, to: Pos2, steps: usize) {
        self.move_to(from);
        self.button(true);
        for step in 1..=steps {
            self.move_to(from + (to - from) * (step as f32 / steps as f32));
        }
        self.button(false);
    }

    fn key(&mut self, key: Key) {
        for pressed in [true, false] {
            self.frame(vec![Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: Modifiers::NONE,
            }]);
        }
    }

    fn key_with(&mut self, key: Key, modifiers: Modifiers) {
        for pressed in [true, false] {
            self.frame(vec![Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers,
            }]);
        }
    }

    fn selection(&self) -> Option<crate::timeline::Selection> {
        self.state.view.selection_for_tests()
    }

    fn rect_of(&self, id: Id) -> Rect {
        self.ctx.read_response(id).expect("widget wasn't shown last frame").rect
    }

    fn save(&self, path: &Path) {
        let width = (self.size.0 * PPP) as usize;
        let height = (self.size.1 * PPP) as usize;
        let pixels = rasterize(&self.primitives, &self.textures, width, height);
        write_bmp(path, width, height, &pixels).expect("couldn't write preview");
    }
}

/// A few decaying tones with a little noise, like a sound design session.
fn synthetic_audio(seconds: f32) -> [Vec<f32>; 2] {
    let frames = (seconds * SAMPLE_RATE) as usize;
    let mut channels = [vec![0.0f32; frames], vec![0.0f32; frames]];
    let mut seed = 0x2545_f491_u32;
    let mut noise = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as f32 / u32::MAX as f32 * 2.0 - 1.0
    };
    // (start, amplitude, frequency, decay)
    let hits = [
        (0.35, 0.85, 110.0, 0.9),
        (1.8, 0.45, 220.0, 0.35),
        (2.5, 0.95, 55.0, 1.4),
        (4.3, 0.55, 330.0, 0.18),
        (4.75, 0.55, 330.0, 0.18),
        (5.2, 0.6, 247.0, 0.25),
        (5.9, 0.75, 82.0, 0.7),
    ];
    for (start, amplitude, frequency, decay) in hits {
        let first = (start * SAMPLE_RATE) as usize;
        for i in 0..(decay * 5.0 * SAMPLE_RATE) as usize {
            let Some(frame) = first.checked_add(i).filter(|&f| f < frames) else {
                break;
            };
            let t = i as f32 / SAMPLE_RATE;
            let envelope = (t / 0.004).min(1.0) * (-t / decay).exp();
            let tone = (std::f32::consts::TAU * frequency * t).sin();
            for (index, channel) in channels.iter_mut().enumerate() {
                let detune = 1.0 + index as f32 * 0.003;
                let wobble = (std::f32::consts::TAU * frequency * detune * t).sin();
                channel[frame] += amplitude * envelope * (0.6 * tone + 0.3 * wobble + 0.1 * noise());
            }
        }
    }
    channels
}

/// A loud, dense mix without a limiter: kicks that overshoot full scale with lopsided attacks, a
/// bass line, hi-hats, and a DC offset.
fn hot_mix(seconds: f32, gain: f32) -> [Vec<f32>; 2] {
    let frames = (seconds * SAMPLE_RATE) as usize;
    let mut seed = 0x9e37_79b9_u32;
    let mut noise = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as f32 / u32::MAX as f32 * 2.0 - 1.0
    };
    let [mut left, mut right] = [vec![0.0f32; frames], vec![0.0f32; frames]];
    for (frame, (left, right)) in left.iter_mut().zip(right.iter_mut()).enumerate() {
        let t = frame as f32 / SAMPLE_RATE;
        let beat = t % 0.5;
        let kick_phase = std::f32::consts::TAU * (50.0 * beat + 40.0 * (1.0 - (-beat / 0.03).exp()));
        let kick = 1.5 * (-beat / 0.18).exp() * (kick_phase.sin() + 0.6 * (-beat / 0.01).exp());
        let bass = 0.45 * (((t * 55.0) % 1.0) * 2.0 - 1.0) * (0.5 + 0.5 * (t * 0.5).sin().abs());
        let hat = 0.35 * (-(t % 0.25) / 0.03).exp() * noise();
        let sample = gain * (kick + bass + hat + 0.12);
        *left = sample;
        *right = sample * 0.95 + 0.05 * noise();
    }
    [left, right]
}

fn rasterize(
    primitives: &[ClippedPrimitive],
    textures: &HashMap<TextureId, Image>,
    width: usize,
    height: usize,
) -> Vec<[f32; 4]> {
    let mut target = vec![[0.0f32, 0.0, 0.0, 1.0]; width * height];
    let edge = |a: (f32, f32), b: (f32, f32), c: (f32, f32)| (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0);
    let unit = |c: Color32| [c.r() as f32 / 255.0, c.g() as f32 / 255.0, c.b() as f32 / 255.0, c.a() as f32 / 255.0];

    for ClippedPrimitive { clip_rect, primitive } in primitives {
        let Primitive::Mesh(mesh) = primitive else {
            continue;
        };
        let Some(texture) = textures.get(&mesh.texture_id) else {
            continue;
        };
        let clip_x = ((clip_rect.min.x * PPP).max(0.0) as usize, ((clip_rect.max.x * PPP).ceil() as usize).min(width));
        let clip_y = ((clip_rect.min.y * PPP).max(0.0) as usize, ((clip_rect.max.y * PPP).ceil() as usize).min(height));

        for triangle in mesh.indices.as_chunks::<3>().0 {
            let v = [0, 1, 2].map(|k| &mesh.vertices[triangle[k] as usize]);
            let p = v.map(|v| (v.pos.x * PPP, v.pos.y * PPP));
            let area = edge(p[0], p[1], p[2]);
            if area.abs() < 1e-9 {
                continue;
            }
            let min_x = p.iter().map(|q| q.0).fold(f32::INFINITY, f32::min).floor().max(clip_x.0 as f32) as usize;
            let max_x = (p.iter().map(|q| q.0).fold(f32::NEG_INFINITY, f32::max).ceil() as usize).min(clip_x.1);
            let min_y = p.iter().map(|q| q.1).fold(f32::INFINITY, f32::min).floor().max(clip_y.0 as f32) as usize;
            let max_y = (p.iter().map(|q| q.1).fold(f32::NEG_INFINITY, f32::max).ceil() as usize).min(clip_y.1);
            let colors = v.map(|v| unit(v.color));

            for y in min_y..max_y {
                for x in min_x..max_x {
                    let c = (x as f32 + 0.5, y as f32 + 0.5);
                    let w0 = edge(p[1], p[2], c) / area;
                    let w1 = edge(p[2], p[0], c) / area;
                    let w2 = 1.0 - w0 - w1;
                    if w0 < -1e-5 || w1 < -1e-5 || w2 < -1e-5 {
                        continue;
                    }
                    let u = w0 * v[0].uv.x + w1 * v[1].uv.x + w2 * v[2].uv.x;
                    let t = w0 * v[0].uv.y + w1 * v[1].uv.y + w2 * v[2].uv.y;
                    let tx = ((u * texture.width as f32) as usize).min(texture.width - 1);
                    let ty = ((t * texture.height as f32) as usize).min(texture.height - 1);
                    let texel = unit(texture.pixels[ty * texture.width + tx]);
                    let dst = &mut target[y * width + x];
                    let mut src = [0.0f32; 4];
                    for k in 0..4 {
                        src[k] = (w0 * colors[0][k] + w1 * colors[1][k] + w2 * colors[2][k]) * texel[k];
                    }
                    for k in 0..4 {
                        dst[k] = src[k] + dst[k] * (1.0 - src[3]);
                    }
                }
            }
        }
    }
    target
}

fn write_bmp(path: &Path, width: usize, height: usize, pixels: &[[f32; 4]]) -> std::io::Result<()> {
    let row = (width * 3 + 3) & !3;
    let image_size = row * height;
    let mut out = Vec::with_capacity(54 + image_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + image_size) as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(image_size as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..height).rev() {
        for x in 0..width {
            let [r, g, b, _] = pixels[y * width + x];
            let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
            out.extend_from_slice(&[byte(b), byte(g), byte(r)]);
        }
        out.resize(out.len() + row - width * 3, 0);
    }
    std::fs::write(path, out)
}

/// Clearing the buffer while audio is being recorded (the Clear button, or Clear on Play when the
/// transport starts) leaves the audio from before it in the previous pass. Copying a selection
/// that reaches past the write cursor into that audio used to panic, taking the host down.
#[test]
fn copying_across_the_write_cursor_after_a_clear() {
    let dir = std::env::temp_dir().join(format!("rsc-copy-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let size = (super::DEFAULT_SIZE.0 as f32, super::DEFAULT_SIZE.1 as f32);
    let mut h = Harness::new(size, ThemeType::Dark, BufferSizeUnit::Seconds, 7.0);
    h.state.prefs.set_clips_folder(dir.clone()).unwrap();
    h.params.trim_silence.store(false, Ordering::Relaxed);
    h.wait(0.1);
    h.writer.clear();
    h.record(1.0);
    h.drag(pos2(30.0, 90.0), pos2(300.0, 90.0), 6);
    h.record(0.1);

    // What was recorded since the clear, then silence where the cleared audio was.
    let selection = h.selection().expect("dragging selects");
    let clip = h.state.prepare_clip(&h.params).expect("part of the selection is audible");
    assert_eq!(clip.frames() as i64, selection.len);
    for channel in &clip.channels {
        let audible = channel.iter().take_while(|&&sample| sample == 0.5).count();
        assert!(audible > 0 && audible < channel.len(), "{audible} of {}", channel.len());
        assert!(channel[audible..].iter().all(|&sample| sample == 0.0));
    }

    // The same through the shortcut, up to the pasteboard (which needs the main thread).
    h.key_with(Key::C, Modifiers::COMMAND);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "the clip was saved");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[ignore = "writes preview images; run with --ignored"]
fn render_previews() {
    let dir = std::env::var_os("PREVIEW_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/preview"));
    std::fs::create_dir_all(&dir).unwrap();
    let default_size = (super::DEFAULT_SIZE.0 as f32, super::DEFAULT_SIZE.1 as f32);

    // Dark theme: select a sound, then hover the selection.
    let mut h = Harness::new(default_size, ThemeType::Dark, BufferSizeUnit::Seconds, 7.0);
    h.wait(0.1);
    h.move_to(pos2(360.0, 120.0));
    h.wait(0.4);
    h.save(&dir.join("1-dark-hover-hint.bmp"));
    h.drag(pos2(170.0, 120.0), pos2(320.0, 120.0), 8);
    h.move_to(pos2(250.0, 110.0));
    h.wait(0.3);
    h.save(&dir.join("2-dark-selection.bmp"));

    // Settings menu, then switch to the light theme through it.
    let gear = h.rect_of(Id::new("settings"));
    h.click(gear.center());
    h.wait(0.4);
    h.save(&dir.join("3-dark-settings.bmp"));
    let light = h.rect_of(Id::new("theme-toggle").with(1usize));
    h.click(light.center());
    h.wait(0.12);
    h.save(&dir.join("4-theme-transition.bmp"));
    h.wait(0.5);
    h.save(&dir.join("5-light-settings.bmp"));
    h.key(Key::Escape);
    h.wait(0.3);
    h.save(&dir.join("6-light-closed.bmp"));

    // Beats mode with its menu open.
    let mut h = Harness::new(default_size, ThemeType::Light, BufferSizeUnit::Beats, 7.0);
    h.wait(0.1);
    let value = h.rect_of(Id::new("buffer-value"));
    h.move_to(value.center());
    h.wait(1.0);
    h.save(&dir.join("7a-light-beats-tooltip.bmp"));
    h.button(true);
    h.button(false);
    assert!(h.state.beats_menu_open, "clicking the value field opens the beats menu");
    h.move_to(value.center() + vec2(181.0, 70.0));
    h.wait(0.35);
    h.save(&dir.join("7-light-beats-menu.bmp"));

    // The beats menu fits at the smallest window size too.
    let mut h = Harness::new((600.0, 150.0), ThemeType::Dark, BufferSizeUnit::Beats, 7.0);
    h.wait(0.1);
    let value = h.rect_of(Id::new("buffer-value"));
    h.click(value.center());
    assert!(h.state.beats_menu_open, "menu opens at the minimum size");
    h.move_to(pos2(560.0, 130.0));
    h.wait(0.35);
    h.save(&dir.join("9-dark-min-size-beats-menu.bmp"));

    // Beats mode: the grid, and a selection that snaps to it. 4 bars at 120 BPM is 8 s, so the
    // grid's eighth notes (12000 frames) are the finest lines selections snap to.
    let mut h = Harness::new(default_size, ThemeType::Dark, BufferSizeUnit::Beats, 7.0);
    h.state.prefs.set_clips_folder(dir.join("clips")).unwrap();
    h.wait(0.1);
    h.move_to(pos2(500.0, 60.0));
    h.wait(0.4);
    h.save(&dir.join("10-dark-beats-grid.bmp"));
    h.drag(pos2(203.0, 150.0), pos2(331.0, 150.0), 8);
    let snapped = h.selection().expect("dragging selects");
    assert_eq!((snapped.start % 12_000, snapped.len % 12_000), (0, 0), "{snapped:?}");

    // The selection's halves: the top one selects again, the bottom one drags out.
    let (left, right) = (7.0 + (706.0 * snapped.start as f32 / 384_000.0), 7.0 + (706.0 * (snapped.start + snapped.len) as f32 / 384_000.0));
    let middle_x = (left + right) / 2.0;
    h.move_to(pos2(middle_x, 75.0));
    h.wait(0.3);
    h.save(&dir.join("11-dark-selection-top-hover.bmp"));
    h.move_to(pos2(middle_x, 160.0));
    h.wait(0.3);
    h.save(&dir.join("12-dark-selection-bottom-hover.bmp"));

    // Dragging the bottom half starts a drag out (which can't happen off the main thread, so it's
    // cancelled) and leaves the selection alone.
    h.drag(pos2(middle_x, 160.0), pos2(middle_x + 80.0, 175.0), 4);
    assert_eq!(h.selection(), Some(snapped), "dragging the bottom half keeps the selection");
    h.wait(3.5);

    // Dragging inside the top half makes a new, shorter selection.
    h.drag(pos2(left + 8.0, 75.0), pos2(middle_x, 75.0), 6);
    let shorter = h.selection().expect("reselected");
    assert!(shorter.len < snapped.len && shorter.start >= snapped.start, "{shorter:?} inside {snapped:?}");

    // With Shift, dragging the half that would drag out selects again instead.
    h.modifiers = Modifiers::SHIFT;
    h.drag(pos2(left + 8.0, 160.0), pos2(right + 60.0, 160.0), 6);
    h.modifiers = Modifiers::NONE;
    let replaced = h.selection().expect("still selected");
    assert!(replaced.start >= shorter.start && replaced.len > shorter.len, "{replaced:?}");

    // Cmd+A selects everything recorded; Cmd+Backspace clears the buffer.
    h.key_with(Key::A, Modifiers::COMMAND);
    assert_eq!(h.selection().map(|s| s.len), Some(7 * 48_000));
    h.move_to(pos2(600.0, 150.0));
    h.wait(0.3);
    h.save(&dir.join("13-dark-select-all-hint.bmp"));
    h.key_with(Key::Backspace, Modifiers::COMMAND);
    h.wait(0.3);
    assert_eq!(h.selection(), None);
    h.save(&dir.join("14-dark-cleared.bmp"));

    // Light theme grid with a snapped selection, and the settings with the new options.
    let mut h = Harness::new(default_size, ThemeType::Light, BufferSizeUnit::Beats, 7.0);
    h.wait(0.1);
    h.drag(pos2(100.0, 150.0), pos2(280.0, 150.0), 6);
    h.click(h.rect_of(Id::new("settings")).center());
    h.wait(0.4);
    h.save(&dir.join("15-light-beats-settings.bmp"));

    // The cursor just past the left edge: its glow wraps to the right edge and stays inside the
    // rounded corners on both sides.
    let mut h = Harness::new(default_size, ThemeType::Dark, BufferSizeUnit::Seconds, 10.15);
    h.wait(0.1);
    h.save(&dir.join("16-dark-cursor-at-edge.bmp"));

    // A loud mix with a DC offset still sits in the middle, without frame-to-frame noise.
    let mut h = Harness::with_audio(default_size, ThemeType::Dark, BufferSizeUnit::Seconds, hot_mix(20.0, 1.0));
    h.params.buffer_size.seconds.store(16.0, Ordering::Relaxed);
    h.wait(0.6);
    h.save(&dir.join("17-dark-hot-mix.bmp"));

    // Folding the top bar away, and back.
    let fold = h.rect_of(Id::new("fold-bar"));
    h.click(fold.center());
    assert!(h.state.prefs.bar_folded(), "the triangle folds the bar");
    h.wait(0.08);
    h.save(&dir.join("18-dark-folding.bmp"));
    h.move_to(pos2(400.0, 120.0));
    h.wait(0.4);
    h.save(&dir.join("19-dark-folded.bmp"));
    h.move_to(pos2(300.0, 8.0));
    h.wait(0.3);
    h.save(&dir.join("20-dark-folded-strip-hover.bmp"));
    h.click(pos2(300.0, 8.0));
    assert!(!h.state.prefs.bar_folded(), "the folded strip unfolds the bar");
    h.wait(0.4);
    assert!(h.rect_of(Id::new("settings")).width() > 0.0);

    // The same mix at a sensible level: the smoothing at different buffer lengths and amounts.
    for (seconds, smoothing, name) in [
        (3.0, 40, "22a-smoothing-3s-40"),
        (16.0, 40, "22b-smoothing-16s-40"),
        (60.0, 40, "22c-smoothing-60s-40"),
        (16.0, 0, "22d-smoothing-16s-0"),
        (16.0, 100, "22e-smoothing-16s-100"),
    ] {
        let mut h = Harness::with_audio(default_size, ThemeType::Dark, BufferSizeUnit::Seconds, hot_mix(seconds + 1.0, 0.45));
        h.params.buffer_size.seconds.store(seconds, Ordering::Relaxed);
        h.params.smoothing.store(smoothing, Ordering::Relaxed);
        h.move_to(pos2(700.0, 10.0));
        h.wait(0.8);
        h.save(&dir.join(format!("{name}.bmp")));
    }

    // The smoothing slider: dragging sets it, double-clicking resets it.
    let mut h = Harness::new(default_size, ThemeType::Dark, BufferSizeUnit::Seconds, 7.0);
    h.wait(0.1);
    h.click(h.rect_of(Id::new("settings")).center());
    h.wait(0.4);
    let slider = h.rect_of(Id::new("smoothing"));
    h.drag(slider.left_center() + vec2(10.0, 0.0), slider.left_center() + vec2(slider.width() * 0.75, 0.0), 5);
    assert_eq!(h.params.smoothing.load(Ordering::Relaxed), 75);
    h.wait(0.2);
    h.save(&dir.join("23-dark-smoothing-slider.bmp"));
    h.click(slider.center());
    h.click(slider.center());
    assert_eq!(h.params.smoothing.load(Ordering::Relaxed), crate::waveform::DEFAULT_SMOOTHING);
    h.key(Key::Escape);
    h.wait(0.3);

    // The clear button in the top bar.
    let clear = h.rect_of(Id::new("clear-buffer"));
    h.move_to(clear.center());
    h.wait(1.0);
    h.save(&dir.join("24-dark-clear-tooltip.bmp"));
    h.click(clear.center());
    h.wait(0.3);
    h.save(&dir.join("25-dark-cleared-from-bar.bmp"));

    // Folded in the light theme, at the smallest size.
    let mut h = Harness::new((600.0, 150.0), ThemeType::Light, BufferSizeUnit::Beats, 7.0);
    h.state.prefs.set_bar_folded(true);
    h.wait(0.5);
    h.save(&dir.join("21-light-min-size-folded.bmp"));

    // Smallest window, dark, double-click selects a whole sound.
    let mut h = Harness::new((600.0, 150.0), ThemeType::Dark, BufferSizeUnit::Seconds, 7.0);
    h.wait(0.1);
    let x = 7.0 + (600.0 - 14.0) * 0.28;
    h.click(pos2(x, 100.0));
    h.click(pos2(x, 100.0));
    h.move_to(pos2(560.0, 30.0));
    h.wait(0.3);
    h.save(&dir.join("8-dark-min-size-double-click.bmp"));
}

/// A loud waveform with a selection in both themes, the gain, and the paused state.
#[test]
#[ignore = "writes preview images; run with --ignored"]
fn render_loud_previews() {
    let dir = std::env::var_os("PREVIEW_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/preview"));
    std::fs::create_dir_all(&dir).unwrap();
    let size = (super::DEFAULT_SIZE.0 as f32, super::DEFAULT_SIZE.1 as f32);
    for (theme, name) in [(ThemeType::Dark, "dark"), (ThemeType::Light, "light")] {
        let mut h = Harness::with_audio(size, theme, BufferSizeUnit::Seconds, hot_mix(12.0, 0.45));
        h.params.waveform_gain.store(12, Ordering::Relaxed);
        h.wait(0.5);
        h.drag(pos2(200.0, 60.0), pos2(420.0, 60.0), 6);
        h.move_to(pos2(600.0, 20.0));
        h.state.shared.set_paused(true);
        h.wait(0.5);
        h.save(&dir.join(format!("30-{name}-loud-selection.bmp")));
        h.move_to(pos2(310.0, 160.0));
        h.wait(0.5);
        h.save(&dir.join(format!("31-{name}-loud-selection-hover.bmp")));
        // The top bar standing in for the title bar, open and folded.
        let mut h = Harness::with_audio(size, theme, BufferSizeUnit::Beats, hot_mix(12.0, 0.45));
        h.state.shared.parent_window.set_title_bar_removed_for_tests();
        h.wait(0.3);
        h.save(&dir.join(format!("33-{name}-title-bar.bmp")));
        h.state.prefs.set_bar_folded(true);
        h.wait(0.5);
        h.save(&dir.join(format!("34-{name}-title-bar-folded.bmp")));
        let mut h = Harness::with_audio(size, theme, BufferSizeUnit::Beats, hot_mix(12.0, 0.45));
        h.wait(0.1);
        h.click(h.rect_of(Id::new("settings")).center());
        h.wait(0.5);
        h.save(&dir.join(format!("32-{name}-settings.bmp")));
    }
}

/// Clicking the buffer size once edits it, with the old value selected so typing replaces it.
#[test]
fn clicking_the_buffer_size_edits_it() {
    let mut h = Harness::new((720.0, 200.0), ThemeType::Dark, BufferSizeUnit::Seconds, 1.0);
    h.wait(0.1);
    let value = h.rect_of(Id::new("buffer-value")).center();
    h.click(value);
    h.wait(0.05);
    h.frame(vec![Event::Text("25".to_owned())]);
    h.key(Key::Enter);
    assert_eq!(h.params.buffer_size.seconds.load(Ordering::Relaxed), 25.0);
    assert!(h.state.seconds_edit.is_none());

    // Dragging still changes it without opening the text field.
    h.wait(0.5);
    let value = h.rect_of(Id::new("buffer-value")).center();
    h.drag(value, value + vec2(60.0, 0.0), 6);
    assert!(h.params.buffer_size.seconds.load(Ordering::Relaxed) > 25.0);
    assert!(h.state.seconds_edit.is_none());
}

/// Hits recorded exactly on the beat are drawn on the grid lines, and the grid offset moves the
/// lines by exactly the latency it's set to.
#[test]
fn hits_on_the_beat_are_drawn_on_the_grid() {
    for latency in [0usize, 2_400] {
        // 120 BPM at 48 kHz: a beat is 24000 frames.
        let mut audio = [vec![0.0f32; 7 * 48_000], vec![0.0f32; 7 * 48_000]];
        for beat in 1..14 {
            for channel in &mut audio {
                let start = beat * 24_000 + latency;
                channel[start..start + 4_000].fill(0.8);
            }
        }
        let mut h = Harness::with_audio((720.0, 200.0), ThemeType::Dark, BufferSizeUnit::Beats, audio);
        h.params.smoothing.store(0, Ordering::Relaxed);
        h.params.grid_offset_auto.store(false, Ordering::Relaxed);
        h.params.grid_offset.store(latency as f32 / 48.0, Ordering::Relaxed);
        h.wait(1.0);
        let errors = h.state.view.onset_errors_for_tests(24_000);
        assert!(errors.len() >= 12, "{errors:?}");
        // Within a column (half a point), or two where the summary's buckets don't line up.
        assert!(errors.iter().all(|error| error.abs() <= 2.0), "latency {latency}: {errors:?}");
    }
}

/// With audio arriving late while the transport plays, the grid finds the hits by itself.
#[test]
fn the_grid_lines_itself_up_with_late_audio() {
    let mut h = Harness::with_audio((720.0, 200.0), ThemeType::Dark, BufferSizeUnit::Beats, [Vec::new(), Vec::new()]);
    h.params.smoothing.store(0, Ordering::Relaxed);
    // 120 BPM, hits 64.5 ms after every beat.
    let latency = 3_096;
    let frame = |position: usize| if position % 24_000 >= latency && position % 24_000 < latency + 4_000 { 0.8 } else { 0.0 };
    let block = (SAMPLE_RATE as f64 * FRAME) as usize;
    h.state.shared.set_steady_since_for_tests(0);
    for index in 0..(7 * 60) {
        let audio: Vec<f32> = (index * block..(index + 1) * block).map(frame).collect();
        h.writer.write(&[&audio, &audio]);
        h.frame(Vec::new());
    }
    let offset = h.params.grid_offset.load(Ordering::Relaxed);
    assert!((offset - 64.5).abs() < 2.0, "found {offset}");
    h.wait(1.0);
    let errors = h.state.view.onset_errors_for_tests(24_000);
    assert!(errors.len() >= 10 && errors.iter().all(|error| error.abs() <= 2.0), "{errors:?}");
}

#[test]
fn option_scroll_changes_the_gain() {
    let mut h = Harness::new((720.0, 200.0), ThemeType::Dark, BufferSizeUnit::Seconds, 2.0);
    h.move_to(pos2(400.0, 120.0));
    let mut scroll = |modifiers: Modifiers, y: f32| {
        h.modifiers = modifiers;
        h.frame(vec![Event::MouseWheel { unit: MouseWheelUnit::Point, delta: vec2(0.0, y), modifiers }]);
        h.wait(0.5);
        h.params.waveform_gain.load(Ordering::Relaxed)
    };
    assert_eq!(scroll(Modifiers::NONE, 40.0), 0);
    let louder = scroll(Modifiers::ALT, 40.0);
    assert!((4..=5).contains(&louder), "{louder}");
    assert!(scroll(Modifiers::ALT, -80.0) < 0);
    assert_eq!(scroll(Modifiers::ALT, 2_000.0), 24);
}

/// The pictures in the README, as BMPs in `PREVIEW_DIR` (default `target/preview`). Convert them
/// to PNG for `docs/images`, e.g. with `sips -s format png`.
#[test]
#[ignore]
fn render_readme_images() {
    let dir = std::env::var_os("PREVIEW_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/preview"));
    std::fs::create_dir_all(&dir).unwrap();
    let size = (super::DEFAULT_SIZE.0 as f32, super::DEFAULT_SIZE.1 as f32);

    // Beats mode on a drum loop: a one-bar selection with its drag-out half hovered.
    let mut h = Harness::with_audio(size, ThemeType::Dark, BufferSizeUnit::Beats, hot_mix(9.0, 0.45));
    h.state.prefs.set_clips_folder(dir.join("clips")).unwrap();
    h.wait(0.1);
    h.drag(pos2(186.0, 150.0), pos2(357.0, 150.0), 8);
    let selection = h.selection().expect("dragging selects");
    let middle = 7.0 + 706.0 * (selection.start as f32 + selection.len as f32 / 2.0) / 384_000.0;
    h.move_to(pos2(middle, 155.0));
    h.wait(0.5);
    h.save(&dir.join("dark.bmp"));

    // The light theme with the settings open.
    let mut h = Harness::new(size, ThemeType::Light, BufferSizeUnit::Seconds, 7.0);
    h.wait(0.1);
    h.drag(pos2(170.0, 120.0), pos2(320.0, 120.0), 8);
    h.click(h.rect_of(Id::new("settings")).center());
    h.wait(0.5);
    h.save(&dir.join("light-settings.bmp"));
}
