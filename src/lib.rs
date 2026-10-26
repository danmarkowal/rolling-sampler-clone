use std::sync::{Arc, atomic::AtomicBool};

use circular_buffer::HeapCircularBuffer;

use crossbeam::{
    atomic::AtomicCell,
    channel::{self, Receiver, bounded},
};

use nih_plug::prelude::*;
use nih_plug_egui::{EguiState, create_egui_editor};

use crate::{constants::WAVEFORM_SAMPLES, waveform_ring::waveform_ring};

mod buffer_size;
mod constants;
mod editor;
mod files;
mod message;
mod waveform_ring;

pub struct RollingSamplerClone {
    params: Arc<RollingSamplerCloneParams>,

    /// This is where we actually store the audio samples
    recording_buffers: Vec<HeapCircularBuffer<f32>>,
    waveform_writer: waveform_ring::Writer,
    remaining_waveform_samples: Box<[f32]>,
    remaining_len: usize,

    message_receiver: Receiver<message::PluginMessage>,
    editor_state: Arc<editor::EditorState>,
}

#[derive(Params)]
pub struct RollingSamplerCloneParams {
    // We want the GUI state to persist between different instances
    #[persist = "egui-state"]
    egui_state: Arc<EguiState>,

    #[nested(group = "buffer-size")]
    buffer_size: Arc<buffer_size::BufferSize>,

    #[persist = "gui-theme"]
    theme_type: Arc<AtomicCell<editor::ThemeType>>,

    /// Clears the buffer when the transport starts playing
    #[persist = "clear-on-play"]
    clear_on_play: Arc<AtomicBool>,

    /// Removes silence at the beginning and end of an audio clip before it is saved
    /// This excludes the first and last samples in the clip if they are equal to zero
    /// Audio clips that consist of only silence won't be saved regardless
    #[persist = "trim-silence"]
    trim_silence: Arc<AtomicBool>,
    // / Directory where saved clips are stored
    // #[persist = "clip_path"]
    // clip_path: Arc<Mutex<PathBuf>>
}

impl Default for RollingSamplerCloneParams {
    fn default() -> Self {
        Self {
            egui_state: EguiState::from_size(600, 150),
            buffer_size: Arc::new(buffer_size::BufferSize {
                unit: Arc::new(AtomicCell::new(buffer_size::BufferSizeUnit::Seconds)),
                seconds: Arc::new(AtomicF32::new(10.0)),
                notes: Arc::new(AtomicCell::new(buffer_size::Note(1, 4))),
            }),
            theme_type: Arc::new(AtomicCell::new(editor::ThemeType::Dark)),
            clear_on_play: Arc::new(AtomicBool::new(false)),
            trim_silence: Arc::new(AtomicBool::new(true)),
            // clip_path: Arc::new(Mutex::new(dir::default_clip_dir()))
        }
    }
}

// I presume that this is how we set the state of the plugin when it is first loaded
impl Default for RollingSamplerClone {
    fn default() -> Self {
        let (message_sender, message_receiver) = bounded(1);
        let (waveform_writer, waveform_reader) = waveform_ring(WAVEFORM_SAMPLES as usize);

        Self {
            params: Arc::new(RollingSamplerCloneParams::default()),

            // Buffer size cannot be zero
            recording_buffers: Vec::new(),
            waveform_writer,
            remaining_waveform_samples: vec![0.0; 1].into_boxed_slice(),
            remaining_len: 0,

            message_receiver,
            editor_state: Arc::new(editor::EditorState {
                selection_range: AtomicCell::new(None),
                waveform_reader,
                message_sender,
            }),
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

    fn params(&self) -> std::sync::Arc<dyn Params> {
        self.params.clone()
    }

    fn initialize(
        &mut self,
        audio_io_layout: &AudioIOLayout,
        buffer_config: &BufferConfig,
        context: &mut impl InitContext<Self>,
    ) -> bool {
        let sample_rate = buffer_config.sample_rate.round() as u32;
        let max_recording_buffer_size = sample_rate * constants::SECONDS_RANGE.end().round() as u32;
        let channel_count = audio_io_layout
            .main_output_channels
            .unwrap_or(NonZeroU32::new(1).unwrap());

        // Channel count may have changed so we need to resize the recording buffers accordingly
        self.recording_buffers.resize(
            channel_count.get() as usize,
            HeapCircularBuffer::<f32>::with_capacity(max_recording_buffer_size as usize),
        );

        for buffer in self.recording_buffers.iter_mut() {
            // Buffer size may have changed so we need to resize the recording buffers accordingly
            buffer.resize(max_recording_buffer_size as usize);
        }

        let chunk_size = ((buffer_config.sample_rate / constants::WAVEFORM_SAMPLES as f32).round()
            as usize)
            .max(1);
        self.remaining_waveform_samples = vec![0.0; chunk_size].into_boxed_slice();
        self.remaining_len = 0;

        true
    }

    fn process(
        &mut self,
        buffer: &mut Buffer,
        _aux: &mut AuxiliaryBuffers,
        context: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        // Append samples to recording buffer
        for channel_samples in buffer.iter_samples() {
            for (i, sample) in channel_samples.into_iter().enumerate() {
                self.recording_buffers[i].push_back(sample.to_f32());
            }
        }

        let chunk_size = self.remaining_waveform_samples.len();

        for channel_samples in buffer.iter_samples() {
            // Mono mixdown of this time step
            let n = channel_samples.len() as f32;
            let mono = channel_samples.into_iter().map(|s| *s).sum::<f32>() / n;

            // Append to the fixed-size buffer
            self.remaining_waveform_samples[self.remaining_len] = mono;
            self.remaining_len += 1;

            // Reduce to one waveform point and reset
            if self.remaining_len == chunk_size {
                let average =
                    self.remaining_waveform_samples.iter().sum::<f32>() / chunk_size as f32;
                self.waveform_writer.push(&[average]);
                self.remaining_len = 0;
            }
        }

        // Use try_recv so it doesn't block
        while let Ok(message) = self.message_receiver.try_recv() {
            match message {
                message::PluginMessage::ClearBuffer => todo!(),
                message::PluginMessage::SaveClip => todo!(),
                message::PluginMessage::UpdateBufferSize => todo!(),
            }
        }

        ProcessStatus::Normal
    }

    fn editor(&mut self, _async_executor: AsyncExecutor<Self>) -> Option<Box<dyn Editor>> {
        let params = self.params.clone();
        let egui_state = params.egui_state.clone();
        let editor_state = self.editor_state.clone();

        create_egui_editor(
            params.egui_state.clone(),
            editor_state,
            move |ctx, _| {
                editor::build_ui(ctx);
            },
            move |ctx, _, editor_state| {
                editor::update_ui(ctx, editor_state, &egui_state, &params);
            },
        )
    }
}

impl Vst3Plugin for RollingSamplerClone {
    const VST3_CLASS_ID: [u8; 16] = *b"dmkrollingsample";
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] = &[Vst3SubCategory::Analyzer];
}

nih_export_vst3!(RollingSamplerClone);
