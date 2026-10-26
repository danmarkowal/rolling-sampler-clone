use std::sync::{
    Arc,
    atomic::{AtomicU32, AtomicUsize, Ordering::*, fence},
};

struct Shared {
    data: Box<[AtomicU32]>,
    write_pos: AtomicUsize,
    mask: usize,
}

pub(crate) struct Writer(Arc<Shared>);

#[derive(Clone)]
pub(crate) struct Reader(Arc<Shared>);

pub(crate) fn waveform_ring(min_capacity: usize) -> (Writer, Reader) {
    let n = min_capacity.next_power_of_two();
    let data = (0..n)
        .map(|_| AtomicU32::new(0))
        .collect::<Vec<_>>()
        .into_boxed_slice();
    let shared = Arc::new(Shared {
        data,
        write_pos: AtomicUsize::new(0),
        mask: n - 1,
    });
    (Writer(shared.clone()), Reader(shared))
}

impl Writer {
    pub fn push(&mut self, samples: &[f32]) {
        let shared = &*self.0;
        let write_pos = shared.write_pos.load(Relaxed);
        for (i, &sample) in samples.iter().enumerate() {
            shared.data[write_pos.wrapping_add(i) & shared.mask].store(sample.to_bits(), Relaxed);
        }
        shared
            .write_pos
            .store(write_pos.wrapping_add(samples.len()), Release);
    }
}

impl Reader {
    pub fn cursor_pos(&self) -> usize {
        self.0.write_pos.load(Acquire) & self.0.mask
    }

    pub fn capacity(&self) -> usize {
        self.0.data.len()
    }

    pub fn snapshot(&self, out: &mut [f32]) -> usize {
        let shared = &*self.0;
        let n = shared.data.len();
        assert_eq!(out.len(), n);

        let cursor = shared.write_pos.load(Acquire);
        for (o, slot) in out.iter_mut().zip(shared.data.iter()) {
            *o = f32::from_bits(slot.load(Relaxed));
        }

        fence(Acquire);
        let after = shared.write_pos.load(Relaxed);
        after.wrapping_sub(cursor).min(n)
    }
}
