//! What a store's users read and write, and what its sessions allocate,
//! counted where it costs them next to nothing (gofractally/psitri#63). (The
//! C++ library has no counterpart yet; the names here are the ones it is to
//! use.)
//!
//! # The rules every counter here keeps
//!
//! * **One writer, no locked instruction.** Each of the 64 session numbers has
//!   a block of 64-bit words on cache lines of its own ([`SessionIo`], aligned
//!   to 128 bytes). A session is used by one thread at a time, so its block
//!   has one writer, which adds with a load and a relaxed store. No other
//!   session writes those lines.
//! * **A sampler sums.** Whoever reports (a health sample, a monitor) loads the
//!   words with relaxed loads. A sum may be a few events behind; it is never
//!   wrong by more than what was under way.
//! * **Totals only.** Nothing here reads a clock. A rate is two readings and
//!   the time between them, worked out by the sampler.
//! * **Only what the code has in hand.** On the paths every read and every
//!   write takes, a counter is given a size that was just read or just
//!   written: nothing is looked up for it. The one place that looks something
//!   up is a read that won the read cache's draw, which has left the fast path
//!   already (see below for what it does there).
//!
//! # Where the blocks live
//!
//! In the memory of the process that has the store open for writing, owned by
//! what the allocator and its [`crate::HealthReader`]s share: not in a file.
//! The figures are since this open (as `session_ops.bin`'s are, which is
//! zeroed at every open and read by no other process), so a file would add
//! only a layout to keep. A store opened read-only has no sessions and no
//! counts. A block is zero when the store is opened and is not cleared when
//! its number is given to a new session: sums over the blocks do not decrease
//! while the store is open.
//!
//! # What is counted, and where
//!
//! | word | added by | where |
//! |---|---|---|
//! | `user_read_bytes` | the session's thread | the engine's public reads: bytes of the keys and values handed to the caller |
//! | `user_write_bytes` | the session's thread | the engine's public writes that succeeded: bytes of the keys and values the caller gave |
//! | `allocated_bytes`, `background_allocated_bytes` | the session's thread | wherever the session moves the allocation position of its segment: by how much |
//! | `read_samples`, `hot_*`, `cold_*`, the heat table | the session's thread | a read that won the read cache's draw ([`crate::read_cache`]): off the path of a read that loses it |
//!
//! (`user_read_bytes` is counted with the crate's feature `user-read-bytes`,
//! which is on by default. Without it that count is compiled out and stays
//! 0: a build for measuring what the count costs a read. Cargo builds one
//! `sal` for a whole program, with the feature on if any crate of the build
//! asks for it, and a dependency on `sal`, `sal_art_ref` or `psitri` with
//! its default features does: the count is off only where every one of them
//! is taken without. [`USER_READ_BYTES_COUNTED`] says what a build got.)
//!
//! # Bytes allocated: the advance of the allocation positions
//!
//! A segment is written from its start; its allocation position is where the
//! next object goes. Only the session that owns the segment moves it: for an
//! object it allocates, for a copy it makes of one (a writer's copy of a
//! shared object, the compactor's copy of a live one, a promotion into the
//! read cache), and at a sync, for the sync header and whatever the sync
//! leaves unused behind it (the rest of a page when pages are protected, the
//! rest of the segment when the sync closes it:
//! `StoreHealth::sync_padding_bytes` is that part). Each of those adds what it
//! moved the position by to the session's block, so the sum over the blocks is
//! the advance of all allocation positions since the store was opened: what
//! the store's sessions wrote into its segments, which against
//! `user_write_bytes` is the write amplification.
//!
//! A session adds to one of two words, by what it is for
//! ([`SessionKind`]): a background session's allocations (the compactor's
//! copies and promotions, with their sync headers) are told apart from those
//! of the users' sessions, whatever numbers the sessions had.
//!
//! Within one use of a segment, one thing moves its position back: the
//! compactor gives back a copy it could not publish because the object was
//! released or moved meanwhile. Those bytes stay counted (they were written,
//! and a total that never decreases is worth more to a sampler than those few
//! bytes). A segment that is emptied and given out again starts at 0 again:
//! that is another use, not a move back, and changes no count. What recovery
//! does to a position when the store is opened is no session's and is not
//! counted.
//!
//! What a sync leaves unused is part of the advance (the position is past
//! it), and it can be most of a segment: a session that ends closes its
//! segment wherever it stands. Bytes actually written, objects and sync
//! headers, are `allocated_bytes` less `StoreHealth::sync_padding_bytes`, to
//! within 4 bytes a sync (the padding is what a header's region has beyond
//! 64 bytes, and a header is 68). One case is further off: a sync whose flush
//! or page protection fails after its header was written has moved the
//! position, and that advance is counted here, but the sync is not counted in
//! `StoreHealth::syncs`, nor its padding.
//!
//! (The positions themselves are in the segments' footers, in the segment
//! file. A sampler that read them there would touch a page of every segment
//! and the line its writer stores to at each allocation, could not be exact
//! about a segment emptied and given out again between two readings, and
//! would have to be kept out of a file that is being cut at close. A load and
//! a store on the writer's own line cost a writer nothing that the engine's
//! benchmarks can show.)
//!
//! # Hot and cold reads are estimated from the reads the cache samples
//!
//! Whether an object lies in a pinned segment is not something a read knows:
//! it has the object's location, and the segment's state is another word in
//! another place. A read that loses the read cache's draw touches no memory
//! for the cache, and it touches none for these counters either. A read that
//! wins the draw (rare while the store is busy: the difficulty sees to that)
//! already leaves the fast path. There it now also loads the number of
//! segments and the segment's state word (for the `pinned` flag), works out
//! how many reads it stands for (`1 / p`, `p` being the chance it had of
//! winning, [`reads_per_win`]: an object of `c` cache lines wins with `(gap /
//! c + 1) / 2^64`; one integer and one floating-point division), and adds to
//! three words of the block (the sample, the reads, their bytes) and to one
//! word of the session's table by segment, which it reaches through two
//! pointers. The sums are unbiased estimates of the reads (and of their
//! bytes) that found their object in a pinned segment and in another one.
//! They cover the reads the read cache draws for at all: of objects of at
//! most 4,096 bytes whose control block is an ordinary one, through a session
//! that samples for the cache (every session but the compactor's and the
//! release thread's; not the reads a session makes while it initializes or
//! changes an object), while the read cache is on. `read_samples` is the
//! number of draws won, which says how much evidence is behind an estimate.
//!
//! A read, here, is of one object: a lookup reads every node on its way to
//! what it looks for, and each is drawn for by itself. These are not the
//! reads of the public interface, and their bytes are the sizes of the
//! objects read, not of the keys and values handed over.
//!
//! When the difficulty is at its easiest (a store whose reads do not fill the
//! cache's budget), every read of a small object wins, and pays this at every
//! read, as it pays what the cache does with a winner.
//!
//! The same reads are added to a table of the session's own by segment
//! ([`SessionIoTable::segment_reads`] merges the 64 tables): reads per
//! segment, for a picture of where the reads go. A table is made in pieces of
//! 8 KiB on the winning read that first needs them: its directory once per
//! session number, and a piece for each range of 1,024 segments the number's
//! sessions sample a read in.
//!
//! The estimates are kept as `f64` (in the bits of an atomic word): `1 / p`
//! is not a whole number, and rounding it would bias the sums where draws are
//! won often.

use crate::config::MAX_SEGMENT_COUNT;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use core::sync::atomic::{AtomicPtr, AtomicU64};

/// Session numbers (`session_data::session_cap`).
pub const SESSION_CAP: usize = 64;
const _: () =
    assert!(SESSION_CAP == crate::mapped_memory::allocator_state::session_data::SESSION_CAP);

/// What a session number is in use for, as whoever started the session said
/// ([`crate::AllocatorSession::new_of_kind`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum SessionKind {
    /// Allocates and commits.
    Write = 1,
    /// Reads committed trees.
    Read = 2,
    /// A session no user started: the compactor's, the release thread's, an
    /// engine's own (through which it reads for a user where the user's
    /// session cannot be entered: the user bytes counted there are still
    /// users', so a split of them by the kind of the row is not exact; their
    /// sum over all rows is).
    Background = 3,
}
impl SessionKind {
    fn from_word(word: u64) -> Option<SessionKind> {
        match word {
            1 => Some(SessionKind::Write),
            2 => Some(SessionKind::Read),
            3 => Some(SessionKind::Background),
            _ => None,
        }
    }
}

/// The counters of one session number, or their sum over the numbers, as a
/// sampler read them. Totals since the store was opened. (The four estimates
/// are kept as `f64` and given here to the nearest whole number.)
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct SessionIoCounts {
    /// Bytes of keys and values the engine handed to its caller.
    pub user_read_bytes: u64,
    /// Bytes of keys and values the engine's caller gave it in writes that
    /// succeeded (a removal counts its key).
    pub user_write_bytes: u64,
    /// Bytes the sessions moved the allocation positions of their segments
    /// by: objects, copies of objects, sync headers and what a sync leaves
    /// unused behind its header. All sessions, the background ones included.
    pub allocated_bytes: u64,
    /// The part of `allocated_bytes` allocated by background sessions
    /// ([`SessionKind::Background`]: the compactor's copies and promotions).
    pub background_allocated_bytes: u64,
    /// Reads that won the read cache's draw: the evidence behind the four
    /// estimates below.
    pub read_samples: u64,
    /// Estimated reads of objects that lay in a pinned segment.
    pub hot_reads: u64,
    /// Estimated bytes of those objects.
    pub hot_read_bytes: u64,
    /// Estimated reads of objects that lay in a segment that was not pinned.
    pub cold_reads: u64,
    /// Estimated bytes of those objects.
    pub cold_read_bytes: u64,
}
impl SessionIoCounts {
    /// Adds `other` to this.
    pub fn add(&mut self, other: &SessionIoCounts) {
        self.user_read_bytes = self.user_read_bytes.wrapping_add(other.user_read_bytes);
        self.user_write_bytes = self.user_write_bytes.wrapping_add(other.user_write_bytes);
        self.allocated_bytes = self.allocated_bytes.wrapping_add(other.allocated_bytes);
        self.background_allocated_bytes = self
            .background_allocated_bytes
            .wrapping_add(other.background_allocated_bytes);
        self.read_samples = self.read_samples.wrapping_add(other.read_samples);
        self.hot_reads = self.hot_reads.wrapping_add(other.hot_reads);
        self.hot_read_bytes = self.hot_read_bytes.wrapping_add(other.hot_read_bytes);
        self.cold_reads = self.cold_reads.wrapping_add(other.cold_reads);
        self.cold_read_bytes = self.cold_read_bytes.wrapping_add(other.cold_read_bytes);
    }
}

/// One session number as a sampler sees it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct SessionIoRow {
    /// What the number is in use for now; `None`: it is free (or was taken
    /// this instant, and its session has not said yet; or its session is
    /// ending, and has not given it back yet).
    pub kind: Option<SessionKind>,
    /// Its counters. They are those of every session that has had the number
    /// since the store was opened.
    pub counts: SessionIoCounts,
}

/// Segments one piece of a session's heat table covers.
const HEAT_CHUNK: usize = 1024;
const HEAT_CHUNKS: usize = MAX_SEGMENT_COUNT as usize / HEAT_CHUNK;
const _: () = assert!(MAX_SEGMENT_COUNT as usize % HEAT_CHUNK == 0);
type HeatChunk = [AtomicU64; HEAT_CHUNK];
type HeatDir = [AtomicPtr<HeatChunk>; HEAT_CHUNKS];

/// The words of one session number. See the module documentation.
#[repr(C, align(128))]
pub(crate) struct SessionIo {
    user_read_bytes: AtomicU64,
    user_write_bytes: AtomicU64,
    /// Bytes allocated while the number was a user's session's (kinds `Write`
    /// and `Read`), and while it was a background session's.
    user_allocated_bytes: AtomicU64,
    background_allocated_bytes: AtomicU64,
    read_samples: AtomicU64,
    /// The four estimates: `f64` bits.
    hot_reads: AtomicU64,
    hot_read_bytes: AtomicU64,
    cold_reads: AtomicU64,
    cold_read_bytes: AtomicU64,
    /// [`SessionKind`] as a number; 0 while the session number is free.
    kind: AtomicU64,
    /// Estimated reads by segment (`f64` bits), in pieces made when the
    /// session first samples a read in their range: a session that samples
    /// nothing has no table.
    heat: AtomicPtr<HeatDir>,
}
const _: () = assert!(core::mem::size_of::<SessionIo>() == 128);

/// One more, by the word's only writer: a load and a store.
#[inline(always)]
fn add(word: &AtomicU64, by: u64) {
    word.store(word.load(Relaxed).wrapping_add(by), Relaxed);
}
#[inline(always)]
fn add_f64(word: &AtomicU64, by: f64) {
    word.store((f64::from_bits(word.load(Relaxed)) + by).to_bits(), Relaxed);
}
fn load_f64(word: &AtomicU64) -> f64 {
    f64::from_bits(word.load(Relaxed))
}
/// An estimate to the nearest whole number.
fn load_rounded(word: &AtomicU64) -> u64 {
    load_f64(word).round() as u64
}

/// A zeroed `T`, made on the heap (a piece of a heat table is 8 KiB: too much
/// for a reader's stack), to be freed as a `Box<T>`.
///
/// # Safety
/// `T` must not be zero-sized, and all bytes zero must be a valid value of it
/// (here: arrays of atomics and of [`SessionIo`]).
unsafe fn zeroed_box<T>() -> *mut T {
    let layout = std::alloc::Layout::new::<T>();
    // SAFETY: the caller's: `T` is not zero-sized.
    let p = unsafe { std::alloc::alloc_zeroed(layout) } as *mut T;
    if p.is_null() {
        std::alloc::handle_alloc_error(layout);
    }
    p
}
/// The piece `slot` points to, made if there is none. Only the session's
/// thread makes pieces of its own table; the exchange is so that a use this
/// module does not intend (two threads on one session number) loses a count,
/// not a piece.
///
/// # Safety
/// As [`zeroed_box`] for `T`; and what `slot` points to must be freed only
/// when `slot` is no longer borrowed (`Drop for SessionIo`, which has the
/// block to itself).
unsafe fn piece<T>(slot: &AtomicPtr<T>) -> &T {
    let mut p = slot.load(Acquire);
    if p.is_null() {
        // SAFETY: the caller's.
        let new = unsafe { zeroed_box::<T>() };
        match slot.compare_exchange(core::ptr::null_mut(), new, Release, Acquire) {
            Ok(_) => p = new,
            Err(theirs) => {
                // SAFETY: `new` came from `zeroed_box` just now and was not shared.
                unsafe { drop(Box::from_raw(new)) };
                p = theirs;
            }
        }
    }
    // SAFETY: the caller's: not freed while `slot` is borrowed.
    unsafe { &*p }
}

/// Whether this build counts `user_read_bytes` (the feature
/// `user-read-bytes`). Where it does not, the figure is 0 and says nothing
/// of what was read.
pub const USER_READ_BYTES_COUNTED: bool = cfg!(feature = "user-read-bytes");

impl SessionIo {
    /// The engine handed `bytes` of keys and values to its caller.
    #[cfg_attr(not(feature = "user-read-bytes"), allow(dead_code))]
    #[inline(always)]
    pub(crate) fn user_read(&self, bytes: u64) {
        add(&self.user_read_bytes, bytes);
    }
    /// The engine's caller gave `bytes` of keys and values in a write that
    /// succeeded.
    #[inline(always)]
    pub(crate) fn user_write(&self, bytes: u64) {
        add(&self.user_write_bytes, bytes);
    }
    /// The word a session of `kind` adds what it allocates to
    /// ([`allocated`]).
    pub(crate) fn allocated_word(&self, kind: SessionKind) -> &AtomicU64 {
        match kind {
            SessionKind::Background => &self.background_allocated_bytes,
            SessionKind::Write | SessionKind::Read => &self.user_allocated_bytes,
        }
    }
    /// A read of an object of `size` bytes in `segment` won the read cache's
    /// draw and stands for `reads` reads ([`reads_per_win`]).
    pub(crate) fn sampled_read(&self, segment: u32, pinned: bool, reads: f64, size: u64) {
        add(&self.read_samples, 1);
        let (count, bytes) = if pinned {
            (&self.hot_reads, &self.hot_read_bytes)
        } else {
            (&self.cold_reads, &self.cold_read_bytes)
        };
        add_f64(count, reads);
        add_f64(bytes, reads * size as f64);
        if (segment as usize) < HEAT_CHUNKS * HEAT_CHUNK {
            // SAFETY: both are arrays of atomics (not zero-sized, zero is
            // valid), freed only by `drop`, which has `self` to itself.
            let chunk = unsafe {
                let dir = piece(&self.heat);
                piece(&dir[segment as usize / HEAT_CHUNK])
            };
            add_f64(&chunk[segment as usize % HEAT_CHUNK], reads);
        }
    }
    pub(crate) fn set_kind(&self, kind: Option<SessionKind>) {
        self.kind.store(kind.map_or(0, |k| k as u64), Relaxed);
    }
    fn row(&self) -> SessionIoRow {
        let background = self.background_allocated_bytes.load(Relaxed);
        SessionIoRow {
            kind: SessionKind::from_word(self.kind.load(Relaxed)),
            counts: SessionIoCounts {
                user_read_bytes: self.user_read_bytes.load(Relaxed),
                user_write_bytes: self.user_write_bytes.load(Relaxed),
                allocated_bytes: self
                    .user_allocated_bytes
                    .load(Relaxed)
                    .wrapping_add(background),
                background_allocated_bytes: background,
                read_samples: self.read_samples.load(Relaxed),
                hot_reads: load_rounded(&self.hot_reads),
                hot_read_bytes: load_rounded(&self.hot_read_bytes),
                cold_reads: load_rounded(&self.cold_reads),
                cold_read_bytes: load_rounded(&self.cold_read_bytes),
            },
        }
    }
    /// The four estimates as they are kept.
    fn estimates(&self) -> [f64; 4] {
        [
            load_f64(&self.hot_reads),
            load_f64(&self.hot_read_bytes),
            load_f64(&self.cold_reads),
            load_f64(&self.cold_read_bytes),
        ]
    }
    /// Adds this session's estimated reads of the first `out.len()` segments.
    fn add_segment_reads(&self, out: &mut [f64]) {
        let dir = self.heat.load(Acquire);
        if dir.is_null() {
            return;
        }
        // SAFETY: as in `piece`: freed only by `drop`.
        let dir = unsafe { &*dir };
        for (slot, out) in dir.iter().zip(out.chunks_mut(HEAT_CHUNK)) {
            let chunk = slot.load(Acquire);
            if chunk.is_null() {
                continue;
            }
            // SAFETY: as above.
            let chunk = unsafe { &*chunk };
            for (word, total) in chunk.iter().zip(out) {
                *total += load_f64(word);
            }
        }
    }
}
impl Drop for SessionIo {
    fn drop(&mut self) {
        let dir = *self.heat.get_mut();
        if dir.is_null() {
            return;
        }
        // SAFETY: the pointers came from `zeroed_box` (`piece`), and nothing
        // else refers to them: `&mut self`.
        unsafe {
            for slot in (*dir).iter_mut() {
                let chunk = *slot.get_mut();
                if !chunk.is_null() {
                    drop(Box::from_raw(chunk));
                }
            }
            drop(Box::from_raw(dir));
        }
    }
}

/// The blocks of the 64 session numbers.
pub(crate) struct SessionIoTable {
    rows: Box<[SessionIo; SESSION_CAP]>,
}
impl Default for SessionIoTable {
    fn default() -> SessionIoTable {
        // SAFETY: all bytes zero is a valid `SessionIo` (zero counters, no
        // kind, a null table), and the array is not zero-sized; the pointer
        // is from `zeroed_box` and not shared.
        SessionIoTable {
            rows: unsafe { Box::from_raw(zeroed_box::<[SessionIo; SESSION_CAP]>()) },
        }
    }
}
impl SessionIoTable {
    pub(crate) fn session(&self, session: u32) -> &SessionIo {
        &self.rows[session as usize]
    }
    /// One row per session number, into the first 64 of `out`. Returns how
    /// many were written.
    pub(crate) fn rows(&self, out: &mut [SessionIoRow]) -> usize {
        let n = out.len().min(SESSION_CAP);
        for (row, out) in self.rows.iter().zip(&mut out[..n]) {
            *out = row.row();
        }
        n
    }
    /// The counters summed over the 64 numbers (the estimates summed as they
    /// are kept and rounded once), and the numbers in use by kind: (read,
    /// write, background).
    pub(crate) fn totals(&self) -> (SessionIoCounts, [u32; 3]) {
        let mut sum = SessionIoCounts::default();
        let mut estimates = [0f64; 4];
        let mut kinds = [0u32; 3];
        for row in self.rows.iter() {
            for (total, one) in estimates.iter_mut().zip(row.estimates()) {
                *total += one;
            }
            let row = row.row();
            sum.add(&row.counts);
            match row.kind {
                Some(SessionKind::Read) => kinds[0] += 1,
                Some(SessionKind::Write) => kinds[1] += 1,
                Some(SessionKind::Background) => kinds[2] += 1,
                None => {}
            }
        }
        let [hot_reads, hot_read_bytes, cold_reads, cold_read_bytes] =
            estimates.map(|e| e.round() as u64);
        (
            SessionIoCounts {
                hot_reads,
                hot_read_bytes,
                cold_reads,
                cold_read_bytes,
                ..sum
            },
            kinds,
        )
    }
    /// Estimated reads of each of the first `out.len()` segments since the
    /// store was opened, summed over the sessions' tables.
    pub(crate) fn segment_reads(&self, out: &mut [f64]) {
        out.fill(0.0);
        for row in self.rows.iter() {
            row.add_segment_reads(out);
        }
    }
}

/// How many reads a read that won the read cache's draw stands for: one over
/// its chance of winning. `should_cache` lets a
/// read of an object of `size_bytes` win when its random number is one of the
/// top `adjusted + 1` of the 2^64, `adjusted` being the difficulty's gap
/// divided by the object's size in cache lines (at least 1).
///
/// The arithmetic is spelled out because the C++ library is to give the same
/// number for the same arguments: `2^64 / (adjusted + 1)` in `f64`, the divisor
/// converted from the `u64` (saturated at `u64::MAX`).
pub fn reads_per_win(difficulty: u64, size_bytes: u32) -> f64 {
    const CACHELINE: u64 = 128;
    const TWO_64: f64 = 18_446_744_073_709_551_616.0;
    let clines = ((size_bytes as u64 + CACHELINE - 1) / CACHELINE).max(1);
    let gap = u64::MAX - difficulty;
    if gap == 0 {
        // only the one number `u64::MAX` wins
        return TWO_64;
    }
    let adjusted = (gap / clines).max(1);
    TWO_64 / adjusted.saturating_add(1) as f64
}

/// A session moved the allocation position of its segment by `bytes`:
/// `word` is the session's ([`SessionIo::allocated_word`]).
#[inline(always)]
pub(crate) fn allocated(word: &AtomicU64, bytes: u64) {
    add(word, bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_is_its_own_two_lines_and_starts_at_zero() {
        assert_eq!(core::mem::align_of::<SessionIo>(), 128);
        let table = SessionIoTable::default();
        let (sum, kinds) = table.totals();
        assert_eq!(sum, SessionIoCounts::default());
        assert_eq!(kinds, [0, 0, 0]);
        let a = table.session(0) as *const SessionIo as usize;
        let b = table.session(1) as *const SessionIo as usize;
        assert_eq!(b - a, 128);
        assert_eq!(a % 128, 0);
    }

    #[test]
    fn counts_are_summed_and_kinds_counted() {
        let table = SessionIoTable::default();
        table.session(3).user_read(100);
        table.session(3).user_read(28);
        table.session(9).user_write(7);
        table.session(63).user_read(1);
        table.session(3).set_kind(Some(SessionKind::Read));
        table.session(9).set_kind(Some(SessionKind::Write));
        table.session(10).set_kind(Some(SessionKind::Write));
        table.session(11).set_kind(Some(SessionKind::Background));
        let (sum, kinds) = table.totals();
        assert_eq!(sum.user_read_bytes, 129);
        assert_eq!(sum.user_write_bytes, 7);
        assert_eq!(kinds, [1, 2, 1]);
        let mut rows = [SessionIoRow::default(); SESSION_CAP];
        assert_eq!(table.rows(&mut rows), SESSION_CAP);
        assert_eq!(rows[3].kind, Some(SessionKind::Read));
        assert_eq!(rows[3].counts.user_read_bytes, 128);
        assert_eq!(rows[0].kind, None);
        // a number given back keeps its counts
        table.session(3).set_kind(None);
        assert_eq!(table.totals().0.user_read_bytes, 129);
        assert_eq!(table.totals().1, [0, 2, 1]);
    }

    #[test]
    fn sampled_reads_go_to_hot_or_cold_and_to_their_segment() {
        let table = SessionIoTable::default();
        let s = table.session(5);
        s.sampled_read(2, true, 1024.0, 256);
        s.sampled_read(2, true, 1024.0, 128);
        s.sampled_read(7, false, 512.0, 4096);
        table.session(6).sampled_read(7, false, 1.25, 128);
        // far apart: another piece of the table
        table.session(6).sampled_read(5000, true, 2.0, 128);
        let (sum, _) = table.totals();
        assert_eq!(sum.read_samples, 5);
        assert_eq!(sum.hot_reads, 2050);
        assert_eq!(sum.hot_read_bytes, 1024 * 256 + 1024 * 128 + 256);
        // (512 and 1.25, summed and then given to the nearest whole number)
        assert_eq!(sum.cold_reads, 513);
        assert_eq!(sum.cold_read_bytes, 512 * 4096 + 160);
        let mut reads = vec![9.0; 5001];
        table.segment_reads(&mut reads);
        assert_eq!(reads[2], 2048.0);
        assert_eq!(reads[7], 513.25);
        assert_eq!(reads[5000], 2.0);
        assert_eq!(reads.iter().sum::<f64>(), 2563.25);
        // a shorter map takes what it has room for
        let mut few = [1.0; 8];
        table.segment_reads(&mut few);
        assert_eq!(few, [0.0, 0.0, 2048.0, 0.0, 0.0, 0.0, 0.0, 513.25]);
        // a segment number no store has is counted, and put nowhere
        s.sampled_read(u32::MAX, false, 1.0, 128);
        assert_eq!(table.totals().0.read_samples, 6);
    }

    /// (The numbers a C++ `sal::reads_per_win` is to give too.)
    #[test]
    fn reads_per_win_is_one_over_the_chance_of_the_draw() {
        const TWO_64: f64 = 18_446_744_073_709_551_616.0;
        // every read of a one-line object wins
        assert_eq!(reads_per_win(0, 128), 1.0);
        assert_eq!(reads_per_win(0, 1), 1.0);
        assert_eq!(reads_per_win(0, 0), 1.0);
        // two lines: every other read
        assert_eq!(reads_per_win(0, 256), 2.0);
        assert_eq!(reads_per_win(0, 129), 2.0);
        // three lines: 2^64 / ((2^64 - 1) / 3 + 1), a hair under 3
        let three = reads_per_win(0, 384);
        assert!(three > 2.999_999 && three <= 3.0, "{three}");
        assert_eq!(reads_per_win(0, 4096), 32.0);
        // the initial difficulty: one draw in 1024 per cache line
        let initial = 0xFFC0_0000_0000_0000u64;
        assert_eq!(reads_per_win(initial, 128), 1024.0);
        assert_eq!(reads_per_win(initial, 256), 2048.0);
        assert_eq!(reads_per_win(initial, 4096), 32768.0);
        // half of all numbers win
        assert_eq!(reads_per_win(1 << 63, 128), 2.0);
        // the hardest: a gap of one (two numbers win), and of none (one does)
        assert_eq!(reads_per_win(u64::MAX - 1, 128), TWO_64 / 2.0);
        assert_eq!(reads_per_win(u64::MAX - 1, 4096), TWO_64 / 2.0);
        assert_eq!(reads_per_win(u64::MAX, 128), TWO_64);
        // against the draw itself: of the 2^16 numbers spread evenly over the
        // range, as many win as the estimate says
        for (difficulty, size) in [(0u64, 128u32), (0, 384), (1 << 63, 128), (3 << 62, 256)] {
            let wins = (0..1u64 << 16)
                .filter(|i| {
                    crate::mapped_memory::cache_difficulty::should_cache(
                        difficulty,
                        (i << 48) | 0xFFFF_FFFF_FFFF,
                        size,
                    )
                })
                .count() as f64;
            let expected = 65536.0 / reads_per_win(difficulty, size);
            assert!(
                (wins - expected).abs() <= 1.0,
                "{difficulty:#x} {size}: {wins} wins, {expected} expected"
            );
        }
    }

    #[test]
    fn allocation_is_told_apart_by_what_the_session_is_for() {
        let table = SessionIoTable::default();
        let s = table.session(4);
        allocated(s.allocated_word(SessionKind::Write), 4096);
        allocated(s.allocated_word(SessionKind::Read), 64);
        // the number is given to a background session later: what its users'
        // sessions allocated stays theirs
        allocated(s.allocated_word(SessionKind::Background), 1000);
        allocated(table.session(5).allocated_word(SessionKind::Background), 24);
        let mut rows = [SessionIoRow::default(); SESSION_CAP];
        table.rows(&mut rows);
        assert_eq!(rows[4].counts.allocated_bytes, 4096 + 64 + 1000);
        assert_eq!(rows[4].counts.background_allocated_bytes, 1000);
        let sum = table.totals().0;
        assert_eq!(sum.allocated_bytes, 4096 + 64 + 1000 + 24);
        assert_eq!(sum.background_allocated_bytes, 1024);
    }

    #[test]
    fn a_total_of_estimates_is_rounded_once() {
        // three sessions with a third of a read each are one read, not none
        let table = SessionIoTable::default();
        for n in [1, 2, 3] {
            table.session(n).sampled_read(0, false, 1.0 / 3.0, 300);
        }
        let mut rows = [SessionIoRow::default(); SESSION_CAP];
        table.rows(&mut rows);
        assert_eq!(rows[1].counts.cold_reads, 0);
        let sum = table.totals().0;
        assert_eq!(sum.cold_reads, 1);
        assert_eq!(sum.cold_read_bytes, 300);
        assert_eq!(sum.read_samples, 3);
    }
}
