//! Lock-free single-producer/single-consumer primitives used on the audio path.
//!
//! * [`SpscRing<T>`] — bounded FIFO used for PCM frames (worker → audio callback),
//!   track markers (worker → audio callback) and callback events (callback → engine).
//!   Neither side ever takes a lock or allocates.
//! * [`TapRing`] — independent ring for the UI spectrum tap. Every slot is an
//!   atomic, so the audio callback only does relaxed stores and the reader never
//!   blocks the playback path.

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;

#[repr(align(64))]
struct Pad<T>(T);

struct RingInner<T: Copy> {
    buf: Box<[UnsafeCell<MaybeUninit<T>>]>,
    cap: usize,
    mask: usize,
    write: Pad<AtomicUsize>,
    read: Pad<AtomicUsize>,
}

// SAFETY: the SPSC contract (enforced by the producer/consumer split, neither is
// Clone) guarantees a single producer and a single consumer. Slots in
// [read, write) are owned by the consumer, slots in [write, read + cap) by the
// producer, so no two threads touch the same slot at the same time.
unsafe impl<T: Copy + Send> Send for RingInner<T> {}
unsafe impl<T: Copy + Send> Sync for RingInner<T> {}

/// Bounded lock-free FIFO. Obtain a producer/consumer pair from [`SpscRing::new`].
pub struct SpscRing<T: Copy>(std::marker::PhantomData<T>);

impl<T: Copy> SpscRing<T> {
    /// Create a ring with `capacity` slots (rounded up to a power of two, at least 2).
    pub fn new(capacity: usize) -> (SpscProducer<T>, SpscConsumer<T>) {
        let cap = capacity.next_power_of_two().max(2);
        let mut buf = Vec::with_capacity(cap);
        for _ in 0..cap {
            buf.push(UnsafeCell::new(MaybeUninit::<T>::uninit()));
        }
        let inner = Arc::new(RingInner {
            buf: buf.into_boxed_slice(),
            cap,
            mask: cap - 1,
            write: Pad(AtomicUsize::new(0)),
            read: Pad(AtomicUsize::new(0)),
        });
        (
            SpscProducer { inner: inner.clone() },
            SpscConsumer { inner },
        )
    }
}


/// Cloneable factory used by the engine to mint producer/consumer endpoints for
/// a ring when (re)building the output stream or starting the worker. The SPSC
/// contract is upheld by the owner: at most one live producer and one live
/// consumer at any time.
#[derive(Clone)]
pub struct RingFactory<T: Copy> {
    inner: Arc<RingInner<T>>,
}

impl<T: Copy> RingFactory<T> {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.next_power_of_two().max(2);
        let mut buf = Vec::with_capacity(cap);
        for _ in 0..cap {
            buf.push(UnsafeCell::new(MaybeUninit::<T>::uninit()));
        }
        Self {
            inner: Arc::new(RingInner {
                buf: buf.into_boxed_slice(),
                cap,
                mask: cap - 1,
                write: Pad(AtomicUsize::new(0)),
                read: Pad(AtomicUsize::new(0)),
            }),
        }
    }

    pub fn producer(&self) -> SpscProducer<T> {
        SpscProducer {
            inner: self.inner.clone(),
        }
    }

    pub fn consumer(&self) -> SpscConsumer<T> {
        SpscConsumer {
            inner: self.inner.clone(),
        }
    }

    pub fn capacity(&self) -> usize {
        self.inner.cap
    }
}

/// Producer half of an [`SpscRing`]. Not `Clone`: there must be exactly one producer.
pub struct SpscProducer<T: Copy> {
    inner: Arc<RingInner<T>>,
}

/// Consumer half of an [`SpscRing`]. Not `Clone`: there must be exactly one consumer.
pub struct SpscConsumer<T: Copy> {
    inner: Arc<RingInner<T>>,
}

impl<T: Copy> SpscProducer<T> {
    #[inline]
    pub fn capacity(&self) -> usize {
        self.inner.cap
    }

    /// Frames currently queued (approximate snapshot).
    #[inline]
    pub fn len(&self) -> usize {
        let w = self.inner.write.0.load(Ordering::Relaxed);
        let r = self.inner.read.0.load(Ordering::Acquire);
        w.wrapping_sub(r)
    }

    #[inline]
    pub fn free(&self) -> usize {
        self.inner.cap - self.len()
    }

    #[inline]
    pub fn push(&self, value: T) -> bool {
        let w = self.inner.write.0.load(Ordering::Relaxed);
        let r = self.inner.read.0.load(Ordering::Acquire);
        if w.wrapping_sub(r) >= self.inner.cap {
            return false;
        }
        let idx = w & self.inner.mask;
        // SAFETY: slot idx is free; only the producer writes it.
        unsafe {
            (*self.inner.buf[idx].get()).write(value);
        }
        self.inner.write.0.store(w.wrapping_add(1), Ordering::Release);
        true
    }

    /// Push as many values as fit; returns the number written.
    pub fn push_slice(&self, src: &[T]) -> usize {
        let w = self.inner.write.0.load(Ordering::Relaxed);
        let r = self.inner.read.0.load(Ordering::Acquire);
        let free = self.inner.cap - w.wrapping_sub(r);
        let n = free.min(src.len());
        if n == 0 {
            return 0;
        }
        let mask = self.inner.mask;
        let start = w & mask;
        let first = n.min(self.inner.cap - start);
        // SAFETY: the [start, start + n) slots are free and owned by the producer.
        unsafe {
            let dst0 = (*self.inner.buf[start].get()).as_mut_ptr();
            std::ptr::copy_nonoverlapping(src.as_ptr(), dst0, first);
            if n > first {
                let dst1 = (*self.inner.buf[0].get()).as_mut_ptr();
                std::ptr::copy_nonoverlapping(src.as_ptr().add(first), dst1, n - first);
            }
        }
        self.inner.write.0.store(w.wrapping_add(n), Ordering::Release);
        n
    }
}

impl<T: Copy> SpscConsumer<T> {
    #[inline]
    pub fn capacity(&self) -> usize {
        self.inner.cap
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn len(&self) -> usize {
        let w = self.inner.write.0.load(Ordering::Acquire);
        let r = self.inner.read.0.load(Ordering::Relaxed);
        w.wrapping_sub(r)
    }

    #[inline]
    pub fn pop(&self) -> Option<T> {
        let r = self.inner.read.0.load(Ordering::Relaxed);
        let w = self.inner.write.0.load(Ordering::Acquire);
        if r == w {
            return None;
        }
        let idx = r & self.inner.mask;
        // SAFETY: slot idx was published by the producer (write acquired above)
        // and is owned by the consumer until the read pointer advances.
        let v = unsafe { (*self.inner.buf[idx].get()).assume_init_read() };
        self.inner.read.0.store(r.wrapping_add(1), Ordering::Release);
        Some(v)
    }

    /// Pop up to `dst.len()` values; returns the number read.
    pub fn pop_into(&self, dst: &mut [T]) -> usize {
        let r = self.inner.read.0.load(Ordering::Relaxed);
        let w = self.inner.write.0.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r);
        let n = avail.min(dst.len());
        if n == 0 {
            return 0;
        }
        let mask = self.inner.mask;
        let start = r & mask;
        let first = n.min(self.inner.cap - start);
        // SAFETY: slots [r, r + n) were published by the producer.
        unsafe {
            let src0 = (*self.inner.buf[start].get()).as_ptr();
            std::ptr::copy_nonoverlapping(src0, dst.as_mut_ptr(), first);
            if n > first {
                let src1 = (*self.inner.buf[0].get()).as_ptr();
                std::ptr::copy_nonoverlapping(src1, dst.as_mut_ptr().add(first), n - first);
            }
        }
        self.inner.read.0.store(r.wrapping_add(n), Ordering::Release);
        n
    }

    /// Discard everything currently queued without touching the producer side.
    pub fn drain(&self) -> usize {
        let w = self.inner.write.0.load(Ordering::Acquire);
        let r = self.inner.read.0.load(Ordering::Relaxed);
        let n = w.wrapping_sub(r);
        self.inner.read.0.store(w, Ordering::Release);
        n
    }

    /// Consumer-local read position (only meaningful on the consumer thread).
    #[inline]
    pub fn read_pos(&self) -> usize {
        self.inner.read.0.load(Ordering::Relaxed)
    }

    /// Producer write position (Acquire). Consumers may read slots in
    /// [`read_pos`, `write_pos`) through [`Self::slot`] and publish progress
    /// with [`Self::set_read`], avoiding one atomic pair per value.
    #[inline]
    pub fn write_pos(&self) -> usize {
        self.inner.write.0.load(Ordering::Acquire)
    }

    /// Read a slot at monotonic index `idx` (must be in [read_pos, write_pos)).
    #[inline]
    pub fn slot(&self, idx: usize) -> T {
        let i = idx & self.inner.mask;
        // SAFETY: caller guarantees idx lies in the published [read, write) range.
        unsafe { (*self.inner.buf[i].get()).assume_init_read() }
    }

    #[inline]
    pub fn set_read(&self, pos: usize) {
        self.inner.read.0.store(pos, Ordering::Release);
    }
}

// ---------------------------------------------------------------------------
// Tap ring (spectrum): callback writes, any thread reads the latest samples.
// ---------------------------------------------------------------------------

/// Number of samples kept for the spectrum tap (mono, post-volume).
pub const TAP_LEN: usize = 4096;

struct TapInner {
    slots: Box<[AtomicU32]>,
    mask: usize,
    len: usize,
    write: AtomicU32,
}

/// Producer half of the tap ring; lives inside the audio callback and only
/// performs relaxed atomic stores (no lock, no allocation, no syscall).
pub struct TapWriter {
    inner: Arc<TapInner>,
}

/// Reader half of the tap ring. Can live in the UI, daemon or legacy app.
pub struct TapReader {
    inner: Arc<TapInner>,
}

pub fn tap_ring(len: usize) -> (TapWriter, TapReader) {
    let len = len.next_power_of_two().max(8);
    let mut slots = Vec::with_capacity(len);
    for _ in 0..len {
        slots.push(AtomicU32::new(0));
    }
    let inner = Arc::new(TapInner {
        slots: slots.into_boxed_slice(),
        mask: len - 1,
        len,
        write: AtomicU32::new(0),
    });
    (
        TapWriter { inner: inner.clone() },
        TapReader { inner },
    )
}

impl TapWriter {
    /// Mint another writer handle for the same tap ring (used when an output
    /// stream is rebuilt; the previous writer is dropped with its stream).
    pub fn handle(&self) -> TapWriter {
        TapWriter {
            inner: self.inner.clone(),
        }
    }

    /// Store one mono sample. Lock-free, bounded work.
    #[inline]
    pub fn push(&self, sample: f32) {
        let w = self.inner.write.load(Ordering::Relaxed);
        let idx = (w as usize) & self.inner.mask;
        self.inner.slots[idx].store(sample.to_bits(), Ordering::Relaxed);
        self.inner.write.store(w.wrapping_add(1), Ordering::Release);
    }
}

impl TapReader {
    pub fn len(&self) -> usize {
        self.inner.len
    }

    pub fn is_empty(&self) -> bool {
        self.inner.write.load(Ordering::Acquire) == 0
    }

    /// Copy the most recent samples in chronological order (oldest first).
    /// The output is cleared and refilled; capacity is reserved once.
    pub fn read_latest(&self, out: &mut Vec<f32>) {
        out.clear();
        out.reserve(self.inner.len);
        let w = self.inner.write.load(Ordering::Acquire);
        if w == 0 {
            return;
        }
        let n = (w as usize).min(self.inner.len);
        let start = w.wrapping_sub(n as u32);
        for i in 0..n {
            let idx = (start.wrapping_add(i as u32) as usize) & self.inner.mask;
            let bits = self.inner.slots[idx].load(Ordering::Relaxed);
            out.push(f32::from_bits(bits));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spsc_fifo_wraps_and_preserves_order() {
        let (tx, rx) = SpscRing::<u32>::new(8);
        assert_eq!(tx.capacity(), 8);
        for i in 0..5 {
            assert!(tx.push(i));
        }
        let mut out = Vec::new();
        for _ in 0..5 {
            out.push(rx.pop().unwrap());
        }
        assert_eq!(out, vec![0, 1, 2, 3, 4]);
        // wrap around the buffer (8 slots, so fill/drain in batches)
        for i in 10..18 {
            assert!(tx.push(i));
        }
        assert!(!tx.push(99), "ring must report full");
        for i in 10..18 {
            assert_eq!(rx.pop(), Some(i));
        }
        assert_eq!(rx.pop(), None);
        for i in 20..24 {
            assert!(tx.push(i));
        }
        for i in 20..24 {
            assert_eq!(rx.pop(), Some(i));
        }
    }

    #[test]
    fn spsc_full_and_push_slice_wrap() {
        let (tx, rx) = SpscRing::<u16>::new(8);
        let mut pushed = 0usize;
        for _ in 0..4 {
            pushed += tx.push_slice(&[1, 2, 3, 4, 5, 6]);
        }
        // 8 slots: 6 + 2
        assert_eq!(pushed, 8);
        assert_eq!(tx.free(), 0);
        let mut buf = [0u16; 3];
        assert_eq!(rx.pop_into(&mut buf), 3);
        assert_eq!(buf, [1, 2, 3]);
        assert_eq!(tx.push_slice(&[9, 9, 9, 9]), 3);
        let mut rest = [0u16; 16];
        let n = rx.pop_into(&mut rest);
        assert_eq!(n, 8);
        assert_eq!(rest[..8], [4, 5, 6, 1, 2, 9, 9, 9]);
    }

    #[test]
    fn spsc_batch_slot_api_matches_snapshot() {
        let (tx, rx) = SpscRing::<[f32; 2]>::new(4);
        assert!(tx.push([0.0, 0.0]));
        assert!(tx.push([1.0, 1.0]));
        assert!(tx.push([2.0, 2.0]));
        let r = rx.read_pos();
        let w = rx.write_pos();
        assert_eq!(w - r, 3);
        assert_eq!(rx.slot(r), [0.0, 0.0]);
        assert_eq!(rx.slot(r + 2), [2.0, 2.0]);
        rx.set_read(r + 2);
        assert_eq!(rx.len(), 1);
        assert_eq!(rx.pop(), Some([2.0, 2.0]));
    }

    #[test]
    fn spsc_drain_clears_queue_and_never_drops_new_data() {
        let (tx, rx) = SpscRing::<u32>::new(4);
        for i in 0..4 {
            assert!(tx.push(i));
        }
        assert_eq!(rx.drain(), 4);
        assert_eq!(tx.free(), 4);
        assert!(tx.push(42));
        assert_eq!(rx.pop(), Some(42));
    }

    #[test]
    fn tap_reads_latest_in_order_and_wraps() {
        let (tx, rx) = tap_ring(8);
        for i in 0..5 {
            tx.push(i as f32);
        }
        let mut out = Vec::new();
        rx.read_latest(&mut out);
        assert_eq!(out, vec![0.0, 1.0, 2.0, 3.0, 4.0]);
        for i in 5..13 {
            tx.push(i as f32);
        }
        rx.read_latest(&mut out);
        assert_eq!(out, (5..13).map(|i| i as f32).collect::<Vec<_>>());
        assert_eq!(rx.len(), 8);
        tx.push(13.0);
        rx.read_latest(&mut out);
        assert_eq!(out, (6..14).map(|i| i as f32).collect::<Vec<_>>());
    }
}
