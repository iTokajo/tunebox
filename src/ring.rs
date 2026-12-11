//! Minimal lock-free single-producer / single-consumer ring of f32 samples.

use std::cell::UnsafeCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

pub struct Ring {
    buf: Box<[UnsafeCell<f32>]>,
    head: AtomicUsize, // next write (producer)
    tail: AtomicUsize, // next read (consumer)
}

// Safety: only one producer writes to slots in [tail+len, head) region and only
// one consumer reads [tail, head); indices are published with acquire/release.
unsafe impl Sync for Ring {}
unsafe impl Send for Ring {}

impl Ring {
    pub fn new(capacity: usize) -> Arc<Self> {
        let buf = (0..capacity + 1).map(|_| UnsafeCell::new(0.0)).collect();
        Arc::new(Self {
            buf,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        })
    }

    fn cap(&self) -> usize {
        self.buf.len()
    }

    pub fn len(&self) -> usize {
        let h = self.head.load(Ordering::Acquire);
        let t = self.tail.load(Ordering::Acquire);
        (h + self.cap() - t) % self.cap()
    }

    pub fn free(&self) -> usize {
        self.cap() - 1 - self.len()
    }

    /// Producer: pushes as many samples as fit, returns how many were written.
    pub fn push(&self, data: &[f32]) -> usize {
        let n = data.len().min(self.free());
        let mut h = self.head.load(Ordering::Relaxed);
        for &s in &data[..n] {
            unsafe { *self.buf[h].get() = s };
            h = (h + 1) % self.cap();
        }
        self.head.store(h, Ordering::Release);
        n
    }

    /// Consumer: fills `out`, returns how many samples were real data.
    pub fn pop(&self, out: &mut [f32]) -> usize {
        let n = out.len().min(self.len());
        let mut t = self.tail.load(Ordering::Relaxed);
        for o in &mut out[..n] {
            *o = unsafe { *self.buf[t].get() };
            t = (t + 1) % self.cap();
        }
        self.tail.store(t, Ordering::Release);
        n
    }

    /// Consumer: drops everything currently buffered.
    pub fn clear(&self) {
        let h = self.head.load(Ordering::Acquire);
        self.tail.store(h, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn wraps_around() {
        let r = super::Ring::new(4);
        assert_eq!(r.push(&[1.0, 2.0, 3.0, 4.0, 5.0]), 4);
        let mut o = [0.0; 2];
        assert_eq!(r.pop(&mut o), 2);
        assert_eq!(o, [1.0, 2.0]);
        assert_eq!(r.push(&[6.0, 7.0]), 2);
        let mut o = [0.0; 5];
        assert_eq!(r.pop(&mut o), 4);
        assert_eq!(&o[..4], &[3.0, 4.0, 6.0, 7.0]);
    }
}
