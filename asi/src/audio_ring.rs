//! Shared Linux/Wine PCM ring, included by both binaries (no OS dependencies).
//!
//! Wire layout is unchanged: little-endian u32 completed-block counter, then
//! 32 slots of 3840 bytes. There is one writer; it never resets the counter
//! on capture restart. Only the newest 31 completed blocks are readable.
//!
//! Every concurrent access, including PCM, MUST use aligned AtomicU32s.
//! The native mapping should use memmap2::MmapRaw, not dereference a MmapMut
//! into overlapping byte slices while peers may access the atomic words.
//! A Release counter store / Acquire counter load publishes completed PCM,
//! but does NOT by itself protect a slot against reuse. PCM words also use
//! Release / Acquire. If a read observes any word from a reuse of slot `seq`,
//! it synchronizes with that write, hence with the preceding publication of
//! counter `seq + 32`. The final counter load must then reject the copy.
//! Distance 32 is rejected because reuse can start BEFORE counter 33 is
//! published. A fence around a non-atomic memcpy would still be a data race.
//!
//! Wrapping-counter bound: fewer than 2^32 - SLOTS blocks may be published
//! during one read attempt (about 994 days at 20 ms/block). Sequence arithmetic
//! also assumes the caller discards stale cursors rather than retaining them
//! for a full lap. Failed copies must never reach the mixer.
//!
//! Platform contract: x86_64 little-endian, coherent shared file mappings of
//! the SAME local file (Linux MAP_SHARED / Wine MapViewOfFile FILE_MAP_READ).
//! Aligned lock-free 32-bit atomics operate on the shared physical pages;
//! neither msync nor FlushViewOfFile is needed for visibility. This is an
//! OS/hardware ABI contract, not a Rust guarantee for arbitrary processes,
//! remote filesystems, emulated atomics, or buffered ReadFile/seek_read.
//! Old non-atomic peers must not run concurrently with this implementation.

#[cfg(not(all(target_arch = "x86_64", target_endian = "little", target_has_atomic = "32")))]
compile_error!("audio ring requires x86_64 little-endian lock-free 32-bit atomics");

use std::sync::atomic::{AtomicU32, Ordering};

pub const SLOTS: usize = 32;
pub const BLOCK: usize = 3840;
pub const BYTES: usize = 4 + SLOTS * BLOCK;
const WORDS: usize = BLOCK / 4;

pub struct Ring<'a> {
    words: &'a [AtomicU32],
}

impl<'a> Ring<'a> {
    /// # Safety
    /// `base` must be 4-byte aligned and readable for BYTES bytes for `'a`.
    /// The backing file must not shrink or be reinitialized while mapped.
    /// All peers must follow this module's atomic protocol; initialization
    /// happens before peers start. No overlapping non-atomic references or
    /// accesses to the mapping are permitted during use.
    pub unsafe fn from_raw(base: *const u8) -> Self {
        assert_eq!(base as usize % std::mem::align_of::<AtomicU32>(), 0);
        Self {
            words: unsafe { std::slice::from_raw_parts(base.cast(), BYTES / 4) },
        }
    }

    pub fn head(&self) -> u32 {
        self.words[0].load(Ordering::Acquire)
    }

    /// # Safety
    /// The mapping must be writable, with exactly one writer, including
    /// across capture restarts. No reader may consume a failed validation.
    pub unsafe fn publish(&self, block: &[u8; BLOCK]) -> u32 {
        let seq = self.head();
        let start = 1 + seq as usize % SLOTS * WORDS;
        for (word, bytes) in self.words[start..start + WORDS].iter().zip(block.chunks_exact(4)) {
            word.store(u32::from_le_bytes(bytes.try_into().unwrap()), Ordering::Release);
        }
        let end = seq.wrapping_add(1);
        self.words[0].store(end, Ordering::Release);
        end
    }

    /// Copy a completed block, returning false for unpublished, stale or
    /// concurrently reused slots. The caller must track a real cursor, starting
    /// at zero for a new session or at head() when attaching; this counter has
    /// no epoch and cannot distinguish invented cursors before session start.
    /// `out` is unspecified on false.
    pub fn read(&self, seq: u32, out: &mut [u8; BLOCK]) -> bool {
        self.read_with(seq, out, |_| {})
    }

    fn read_with(&self, seq: u32, out: &mut [u8; BLOCK], mut after_word: impl FnMut(usize)) -> bool {
        let readable = |head: u32| {
            let distance = head.wrapping_sub(seq);
            distance > 0 && distance < SLOTS as u32
        };
        if !readable(self.head()) { return false; }
        let start = 1 + seq as usize % SLOTS * WORDS;
        for (i, (word, bytes)) in self.words[start..start + WORDS].iter()
            .zip(out.chunks_exact_mut(4)).enumerate()
        {
            bytes.copy_from_slice(&word.load(Ordering::Acquire).to_le_bytes());
            after_word(i);
        }
        readable(self.head())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory() -> Vec<AtomicU32> {
        (0..BYTES / 4).map(|_| AtomicU32::new(0)).collect()
    }

    fn block(value: u32) -> [u8; BLOCK] {
        let mut out = [0; BLOCK];
        for bytes in out.chunks_exact_mut(4) {
            bytes.copy_from_slice(&value.to_le_bytes());
        }
        out
    }

    #[test]
    fn layout_publication_and_restart() {
        assert_eq!(BYTES, 122884);
        let words = memory();
        let ring = Ring { words: &words };
        let mut out = [0; BLOCK];
        assert!(!ring.read(0, &mut out));
        assert_eq!(unsafe { ring.publish(&block(7)) }, 1);
        assert!(ring.read(0, &mut out));
        assert_eq!(out, block(7));
        let restarted = unsafe { Ring::from_raw(words.as_ptr().cast()) };
        assert_eq!(unsafe { restarted.publish(&block(8)) }, 2);
        assert!(ring.read(1, &mut out));
        assert_eq!(out, block(8));
    }

    #[test]
    fn oldest_slot_is_already_unsafe_before_next_publication() {
        let words = memory();
        let ring = Ring { words: &words };
        for n in 0..SLOTS { unsafe { ring.publish(&block(n as u32)); } }
        let mut out = [0; BLOCK];
        assert!(!ring.read(0, &mut out));
        assert!(ring.read(1, &mut out));
        assert_eq!(out, block(1));
    }

    #[test]
    fn reuse_mid_copy_is_rejected_even_before_reuse_is_published() {
        let words = memory();
        let ring = Ring { words: &words };
        for n in 0..SLOTS - 1 { unsafe { ring.publish(&block(n as u32)); } }
        let mut out = [0; BLOCK];
        assert!(!ring.read_with(0, &mut out, |i| {
            if i == WORDS / 2 {
                unsafe { ring.publish(&block(31)); }
                // Writer starts slot 0, then is descheduled before publishing 33.
                for word in &words[1..1 + WORDS] {
                    word.store(32, Ordering::Release);
                }
            }
        }));
        assert_eq!(ring.head(), 32);
    }

    #[test]
    fn counter_wrap() {
        let words = memory();
        let ring = Ring { words: &words };
        words[0].store(u32::MAX, Ordering::Release);
        assert_eq!(unsafe { ring.publish(&block(19)) }, 0);
        let mut out = [0; BLOCK];
        assert!(ring.read(u32::MAX, &mut out));
        assert_eq!(out, block(19));
        assert!(!ring.read(0, &mut out));
    }

    #[test]
    fn concurrent_reuse_never_accepts_mixed_payload() {
        let words = memory();
        let ring = Ring { words: &words };
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                for seq in 0..20_000 {
                    unsafe { ring.publish(&block(seq)); }
                    if seq % 17 == 0 { std::thread::yield_now(); }
                }
            });
            let mut out = [0; BLOCK];
            while !writer.is_finished() {
                let end = ring.head();
                for behind in [1, 15, 30, 31] {
                    if end < behind { continue; }
                    let seq = end.wrapping_sub(behind);
                    if ring.read(seq, &mut out) {
                        assert_eq!(out, block(seq));
                    }
                }
            }
            writer.join().unwrap();
            assert!(ring.read(19_999, &mut out));
            assert_eq!(out, block(19_999));
        });
    }
}
