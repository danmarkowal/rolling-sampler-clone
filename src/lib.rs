use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI8, AtomicU8, Ordering};

use nih_plug::prelude::*;
use nih_plug_egui::EguiState;

use crate::recorder::{Recorder, RecorderWriter};
use crate::shared::SharedState;
use crate::silence::SilenceGate;

mod buffer_size;
mod clip;
mod constants;
mod editor;
mod files;
mod grid_sync;
mod platform;
mod preferences;
mod recorder;
mod shared;
mod silence;
mod timeline;
mod waveform;

pub struct RollingSamplerClone {
    params: Arc<RollingSamplerCloneParams>,
    shared: Arc<SharedState>,

    /// The audio thread's side of the recording. Created in `initialize()`.
    writer: Option<RecorderWriter>,
    was_playing: bool,
    silence: SilenceGate,
}

#[derive(Params)]
pub struct RollingSamplerCloneParams {
    // We want the GUI state to persist between different instances
    #[persist = "egui-state"]
    egui_state: Arc<EguiState>,

    #[nested(group = "buffer-size")]
    buffer_size: Arc<buffer_size::BufferSize>,

    /// Clears the buffer when the transport starts playing
    #[persist = "clear-on-play"]
    clear_on_play: Arc<AtomicBool>,

    /// Removes silence at the beginning and end of a clip before it is dragged or copied.
    /// Clips that consist of only silence aren't exported at all.
    #[persist = "trim-silence"]
    trim_silence: Arc<AtomicBool>,

    /// In beats mode, selections snap to the grid.
    #[persist = "snap-to-grid"]
    snap_to_grid: Arc<AtomicBool>,

    /// How much the drawn waveform is smoothed, in percent (see [`waveform::envelope_reach`]).
    #[persist = "waveform-smoothing"]
    smoothing: Arc<AtomicU8>,

    /// How much larger the waveform is drawn, in dB. The audio itself isn't changed.
    #[persist = "waveform-gain"]
    waveform_gain: Arc<AtomicI8>,

    /// Stops recording while the input has been silent for a while (see [`silence`]).
    #[persist = "pause-when-silent"]
    pause_when_silent: Arc<AtomicBool>,

    /// How much later than the reported song position the audio arrives, in milliseconds. Hosts
    /// may not account for the latency of other plugins in the position they report, and there's
    /// no way to ask them for it.
    #[persist = "grid-offset"]
    grid_offset: Arc<AtomicF32>,

    /// Measures the grid offset from the recording (see [`grid_sync`]) instead of leaving it to
    /// the user. The result goes into `grid_offset`.
    #[persist = "grid-offset-auto"]
    grid_offset_auto: Arc<AtomicBool>,
    // The theme, hints, the folded top bar and the clips folder are the user's, not the
    // project's: see [`preferences`].
}

impl Default for RollingSamplerCloneParams {
    fn default() -> Self {
        Self {
            egui_state: EguiState::from_size(editor::DEFAULT_SIZE.0, editor::DEFAULT_SIZE.1),
            buffer_size: Arc::new(buffer_size::BufferSize::default()),
            clear_on_play: Arc::new(AtomicBool::new(false)),
            trim_silence: Arc::new(AtomicBool::new(true)),
            snap_to_grid: Arc::new(AtomicBool::new(true)),
            smoothing: Arc::new(AtomicU8::new(waveform::DEFAULT_SMOOTHING)),
            waveform_gain: Arc::new(AtomicI8::new(0)),
            pause_when_silent: Arc::new(AtomicBool::new(false)),
            grid_offset: Arc::new(AtomicF32::new(0.0)),
            grid_offset_auto: Arc::new(AtomicBool::new(true)),
        }
    }
}

impl Default for RollingSamplerClone {
    fn default() -> Self {
        Self {
            params: Arc::new(RollingSamplerCloneParams::default()),
            shared: Arc::new(SharedState::default()),
            writer: None,
            was_playing: false,
            silence: SilenceGate::default(),
        }
    }
}

impl Plugin for RollingSamplerClone {
    const NAME: &'static str = "Rolling Sampler Clone";
    const VENDOR: &'static str = "danmarkowal";
    const URL: &'static str = "https://github.com/danmarkowal/";
    const EMAIL: &'static str = "danmarkowal@gmail.com";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[
        // stereo
        AudioIOLayout {
            main_input_channels: NonZeroU32::new(2),
            main_output_channels: NonZeroU32::new(2),

            aux_input_ports: &[],
            aux_output_ports: &[],

            names: PortNames::const_default(),
        },
        // mono
        AudioIOLayout {
            main_input_channels: NonZeroU32::new(1),
            main_output_channels: NonZeroU32::new(1),
            ..AudioIOLayout::const_default()
        },
    ];

    type SysExMessage = ();
    type BackgroundTask = ();

    fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    fn initialize(
        &mut self,
        audio_io_layout: &AudioIOLayout,
        buffer_config: &BufferConfig,
        _context: &mut impl InitContext<Self>,
    ) -> bool {
        let sample_rate = buffer_config.sample_rate;
        let channels = audio_io_layout
            .main_input_channels
            .map_or(1, NonZeroU32::get) as usize;

        // Hosts re-initialize for all sorts of reasons (bypassing, changing the block size, ...).
        // Keep the recording unless it can't hold the new format.
        let reusable = self.writer.as_ref().is_some_and(|writer| {
            let recorder = writer.recorder();
            recorder.sample_rate() == sample_rate && recorder.num_channels() == channels
        });
        if !reusable {
            // Allocates up to a couple of minutes of audio, which is fine here: `initialize()` is
            // never called on the audio thread.
            let recorder = Arc::new(Recorder::for_sample_rate(sample_rate, channels));
            self.writer = Some(RecorderWriter::new(recorder.clone()));
            self.shared.publish_recorder(recorder);
        }

        true
    }

    fn process(
        &mut self,
        buffer: &mut Buffer,
        _aux: &mut AuxiliaryBuffers,
        context: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        let transport = context.transport();
        self.shared.publish_transport(transport);

        let Some(writer) = self.writer.as_mut() else {
            return ProcessStatus::KeepAlive;
        };

        let playing = transport.playing;
        if playing && !self.was_playing && self.params.clear_on_play.load(Ordering::Relaxed) {
            writer.clear();
        }
        self.was_playing = playing;

        let sample_rate = writer.recorder().sample_rate();
        let frames = buffer.samples() as u64;
        // The audio passes through untouched; we only listen.
        let block = buffer.as_slice_immutable();
        let silent = self.params.pause_when_silent.load(Ordering::Relaxed)
            && silence::is_silent(block, constants::SILENCE_THRESHOLD);
        let buffer_frames = self.params.buffer_size.frames(sample_rate, self.shared.tempo_info());
        let was_paused = self.silence.is_paused();
        let recording = self
            .silence
            .should_record(silent, frames, silence::hold_frames(buffer_frames, sample_rate));
        self.shared.set_paused(!recording);
        if !recording {
            // The song position isn't published either, so the view holds still.
            return ProcessStatus::KeepAlive;
        }

        if was_paused && self.params.buffer_size.unit.load() == buffer_size::BufferSizeUnit::Beats {
            let has_audio = writer.recorder().valid_from() < writer.position();
            if has_audio {
                writer.write_silence(self.shared.resume_padding(transport, writer.position(), sample_rate));
            }
        }
        self.shared.publish_song_position(transport, writer.position(), sample_rate);
        writer.write(block);

        // Keep being processed while the input is silent. Hosts that suspend silent plugins would
        // otherwise stop the timeline and squash pauses out of the recording.
        ProcessStatus::KeepAlive
    }

    fn editor(&mut self, _async_executor: AsyncExecutor<Self>) -> Option<Box<dyn Editor>> {
        editor::create(self.params.clone(), self.shared.clone())
    }
}

impl Vst3Plugin for RollingSamplerClone {
    const VST3_CLASS_ID: [u8; 16] = *b"dmkrollingsample";
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] = &[Vst3SubCategory::Analyzer];
}

nih_export_vst3!(RollingSamplerClone);
