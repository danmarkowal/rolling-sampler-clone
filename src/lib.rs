use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use nih_plug::prelude::*;
use nih_plug_egui::EguiState;

use crate::recorder::{Recorder, RecorderWriter};
use crate::shared::SharedState;

mod buffer_size;
mod clip;
mod constants;
mod editor;
mod files;
mod platform;
mod preferences;
mod recorder;
mod shared;
mod timeline;
mod waveform;

pub struct RollingSamplerClone {
    params: Arc<RollingSamplerCloneParams>,
    shared: Arc<SharedState>,

    /// The audio thread's side of the recording. Created in `initialize()`.
    writer: Option<RecorderWriter>,
    was_playing: bool,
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
        self.shared
            .publish_song_position(transport, writer.position(), writer.recorder().sample_rate());

        // The audio passes through untouched; we only listen.
        writer.write(buffer.as_slice_immutable());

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
