use std::{fmt::Display, sync::{Arc, atomic::Ordering}};

use crossbeam::atomic::AtomicCell;
use nih_plug::prelude::*;
use serde::{Serialize, Deserialize};

#[derive(Enum, Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum BufferSizeUnit {
    #[default]
    #[serde(rename = "seconds")]
    Seconds,
    #[serde(rename = "notes")]
    Notes,
}

impl Display for BufferSizeUnit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BufferSizeUnit::Seconds => write!(f, "Seconds"),
            BufferSizeUnit::Notes => write!(f, "Notes"),
        }
    }
}

#[derive(Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Note(pub u32, pub u32);

impl Display for Note {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.1 == 1  {
            write!(f, "{}", self.0)
        } else {
            write!(f, "{}/{}", self.0, self.1)
        }
    }
}

#[derive(Params)]
pub(crate) struct BufferSize {
    #[persist = "unit"]
    pub unit: Arc<AtomicCell<BufferSizeUnit>>,

    #[persist = "seconds"]
    pub seconds: Arc<AtomicF32>,

    #[persist = "notes"]
    pub notes: Arc<AtomicCell<Note>>,
}

impl BufferSize {
    fn get_buffer_size(&self, sample_rate: f32, bpm: f32, time_sig_denom: u32) -> usize {
        let unit_arc = self.unit.clone();
        match unit_arc.load() {
            BufferSizeUnit::Seconds => {
                let seconds_arc = self.seconds.clone();
                (sample_rate * seconds_arc.load(Ordering::Acquire)).round() as usize
            },
            BufferSizeUnit::Notes => {
                let notes_arc = self.notes.clone();
                let notes = notes_arc.load();
                (sample_rate * (60.0 / bpm) * ((notes.0 as f32) / (notes.1 as f32)) * (time_sig_denom as f32)).round() as usize
            },
        }
    }
}
