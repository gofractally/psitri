//! `sal/health.hpp`: a store's health figures, read passively
//! (gofractally/psibase#2396), and the per-session operation counts of
//! `sal/mapped_memory/session_op_stats.hpp`.
//!
//! [`HealthReader::sample`] fills a [`StoreHealth`] from atomics of the mapped
//! `header`, of `session_ops.bin` and of the control-block header, and from a
//! few atomics the allocator keeps beside them. It reads no segment (neither
//! data nor footer), takes no lock a writer, the compactor or the provider
//! takes (not the provider mutex, not an engine's lock), allocates nothing,
//! walks no directory and asks the filesystem nothing. Any thread may call it
//! while writers and the compactor run. The figures are loaded one after
//! another with relaxed loads: they may disagree with each other by what
//! happened between two loads. (Only the two positions of a queue are
//! loaded in an order that matters: [`queue_usage`].)
//!
//! One exception, and only where the store's owner has set a wait since
//! sealing ([`crate::Allocator::set_compact_min_sealed_ms`]; the default is
//! none): to count the compactable segments as the compactor would, a sample
//! then reads the close time in the footer of each segment that is over its
//! threshold, one word in the segment's last page. That page is the
//! segment's sync and footer page and as a rule in memory; where it is not,
//! the sample waits for it to be read from the file.
//!
//! The reader is a handle of its own: it shares with the allocator only the
//! regions of those files (and of the segment file, for those footers) and a
//! gate. The allocator closes the gate before it
//! unmaps anything (waiting for a sample that is under way, which takes
//! microseconds, or with a wait since sealing set as long as its footer reads
//! take); a reader that outlives its store answers `None`. While a close
//! cuts the free segments off the file's end the gate holds samples back:
//! one that comes then waits for the cut, and counts what is left.
//!
//! The fields have the names and meanings of the C++ `sal::store_health`.

use crate::config::{MAX_SEGMENT_COUNT, SEGMENT_SIZE};
use crate::mapped_memory::allocator_state as state;
use crate::mapping::MemRegion;
use crate::shutdown_record::PriorShutdown;
use core::sync::atomic::Ordering::{Acquire, Relaxed, SeqCst};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8};
use std::sync::Arc;

/// `mapped_memory::session_operation`: the kinds of operation counted per
/// session in `session_ops.bin`, in the file's order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum SessionOperation {
    CursorGet = 0,
    CursorFind,
    CursorLowerBound,
    CursorUpperBound,
    CursorSeek,
    CursorNext,
    CursorPrev,
    CursorValue,
    CursorValueSize,
    CursorCountKeys,
    CursorKeyInfo,
    TxnGet,
    TxnLowerBound,
    TxnUpperBound,
    TxnInsert,
    TxnUpdate,
    TxnUpsert,
    TxnUpsertSorted,
    TxnRemove,
    TxnRemoveRangeAny,
    TxnRemoveRangeCounted,
    TreeUpsert,
    TreeRemove,
    TreeRemoveRangeAny,
    TreeRemoveRangeCounted,
}
/// `session_operation_count`.
pub const SESSION_OPERATION_COUNT: usize = 25;
const _: () =
    assert!(SessionOperation::TreeRemoveRangeCounted as usize + 1 == SESSION_OPERATION_COUNT);
/// `session_operation_names`.
pub const SESSION_OPERATION_NAMES: [&str; SESSION_OPERATION_COUNT] = [
    "cursor.get",
    "cursor.find",
    "cursor.lower_bound",
    "cursor.upper_bound",
    "cursor.seek",
    "cursor.next",
    "cursor.prev",
    "cursor.value",
    "cursor.value_size",
    "cursor.count_keys",
    "cursor.key_info",
    "txn.get",
    "txn.lower_bound",
    "txn.upper_bound",
    "txn.insert",
    "txn.update",
    "txn.upsert",
    "txn.upsert_sorted",
    "txn.remove",
    "txn.remove_range_any",
    "txn.remove_range_counted",
    "tree.upsert",
    "tree.remove",
    "tree.remove_range_any",
    "tree.remove_range_counted",
];

/// `session_ops.bin` (`mapped_memory::session_operation_stats`): a header of
/// one cache line, then 64 rows of 25 counters, each row padded to whole
/// cache lines (256 bytes with lines of 64 and of 128).
pub(crate) mod session_ops {
    use super::state::LINE;
    pub const SESSIONS: usize = 64;
    pub const ROW_BYTES: usize = 256;
    pub const ROWS: usize = LINE;
    pub const BYTES: usize = ROWS + SESSIONS * ROW_BYTES;
    pub const MAGIC: u64 = 0x7073_6974_7269_6f70; // "psitriop"
    /// `session_operation_slot::syncs`, then `sync_padding_bytes`: two words
    /// behind the 25 counters, in what was padding of the row.
    pub const SYNCS: usize = super::SESSION_OPERATION_COUNT * 8;
    pub const SYNC_PADDING_BYTES: usize = SYNCS + 8;
    const _: () = assert!(SYNCS == 200 && SYNC_PADDING_BYTES + 8 <= ROW_BYTES);
    const _: () = assert!(ROW_BYTES % LINE == 0 && ROW_BYTES >= super::SESSION_OPERATION_COUNT * 8);
}

/// `session_operation_slot::sync_header_own_bytes`: the bytes of a sync
/// header's region that are the header's own.
pub const SYNC_HEADER_OWN_BYTES: u64 = 64;

/// The compaction thresholds as configured, MiB: `(unpinned, pinned)`. Two
/// bytes of the mapped configuration, loaded as atomics
/// ([`crate::Allocator::set_compact_thresholds`] stores them while this runs).
pub(crate) fn configured_thresholds_mb(header: MemRegion) -> (u32, u32) {
    use crate::config::RuntimeConfig as C;
    use core::mem::offset_of;
    let at = state::OFFSET_CONFIG;
    (
        header
            .atomic_u8(at + offset_of!(C, compact_unpinned_unused_threshold_mb))
            .load(Relaxed) as u32,
        header
            .atomic_u8(at + offset_of!(C, compact_pinned_unused_threshold_mb))
            .load(Relaxed) as u32,
    )
}
/// What the compactor goes by now: the configured threshold of each kind (a
/// segment's `pinned` flag says which applies to it).
pub(crate) fn thresholds_in_force(header: MemRegion) -> crate::compactor::CompactThresholds {
    let (unpinned, pinned) = configured_thresholds_mb(header);
    crate::compactor::CompactThresholds {
        unpinned_bytes: crate::compactor::compact_threshold_bytes(unpinned),
        pinned_bytes: crate::compactor::compact_threshold_bytes(pinned),
        cannot_grow_bytes: 0,
        // (not in the mapped configuration: `HealthShared::thresholds_now`)
        min_sealed_ms: 0,
    }
}

/// Entries waiting in the 64 circular buffers that start at `first`, each of
/// `size` bytes (its two positions follow its payload): two loads for each
/// buffer, nothing else.
///
/// A buffer's read position is loaded BEFORE its push position, as the
/// buffer's own `usage()` loads them. The difference is then what waited at
/// the first load and what was pushed until the second: not less than what
/// waited, which is the side to err on for whoever waits for nothing to be
/// pending, and it may be more by whatever was pushed between the two loads
/// (a sampler that is taken off its processor there may come back many
/// thousands of pushes later). So a buffer counts for what it can hold at
/// most ([`waiting`]), and the sum of the 64 cannot wrap.
///
/// (Loaded the other way round and not bounded, a push and a pop between the
/// two loads left the read position ahead of the push position that had been
/// loaded, and the buffer counted for nearly 2^64: gofractally/psitri#67.
/// Nothing in the memory model promises that the order of the loads keeps
/// that case away, since the consumer stores its position relaxed: where
/// the read position is ahead all the same, the buffer counts for nothing.)
pub(crate) fn queue_usage(header: MemRegion, first: usize, size: usize) -> u64 {
    let payload = size - 2 * state::LINE;
    let (push, read) = state::session_data::positions(payload);
    // (an entry is an address: 4 bytes)
    let capacity = (payload / 4) as u64;
    (0..state::session_data::SESSION_CAP)
        .map(|i| {
            let at = first + i * size;
            let read = header.atomic_u64(at + read).load(Acquire);
            let push = header.atomic_u64(at + push).load(Acquire);
            waiting(read, push, capacity)
        })
        .sum()
}
/// What a circular buffer of `capacity` entries holds, from its read position
/// and a push position loaded after it: never more than `capacity`, and none
/// where the read position is ahead (see [`queue_usage`]).
#[inline]
fn waiting(read: u64, push: u64, capacity: u64) -> u64 {
    push.saturating_sub(read).min(capacity)
}

/// C++ `sal::health_limit_kind`: which bound the store's limit is.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(u8)]
pub enum HealthLimitKind {
    /// No limit configured and the disk is not the nearer bound.
    #[default]
    None = 0,
    /// `RuntimeConfig::max_database_size`.
    ConfiguredSize = 1,
    /// What the filesystem had free when the store last asked.
    DiskSpace = 2,
}

/// C++ `sal::store_health`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct StoreHealth {
    /// Bytes of the segment file as mapped (the allocator's own count; no stat).
    pub store_bytes: u64,
    /// The size the store may not exceed, as it was last worked out: at open,
    /// then whenever a writer is admitted against the limits (that is when
    /// this port asks the filesystem; the C++ provider thread asks every
    /// quarter second). With `limit_kind` `None`: the address space reserved
    /// at open. 0: not worked out yet.
    pub limit_bytes: u64,
    pub limit_kind: HealthLimitKind,
    /// The last attempt to grow was refused (cleared when one succeeds).
    pub cannot_grow: bool,
    /// The compactor thread's `running` flag.
    pub compactor_running: bool,
    /// How the previous read-write owner left the store, as the engine found
    /// it before it opened the store ([`crate::Allocator::set_prior_shutdown`]).
    /// `None`: no engine has said (C++ `unknown`, 255).
    pub prior_shutdown: Option<PriorShutdown>,

    /// Segments in the file: `store_bytes` / segment size.
    pub segment_count: u32,
    /// By the state word of each segment's meta: flag `free`. The five states
    /// exclude each other: with nothing in transit their counts add up to
    /// `segment_count`.
    pub segments_free: u32,
    /// Flag `active`: a session writes it.
    pub segments_active: u32,
    /// Flag `read_only` without `pending`: frozen by its writer, holding data.
    pub segments_read_only: u32,
    /// Flag `pending` (the word also keeps `read_only`): emptied by the
    /// compactor, waiting in the recycle queue for readers.
    pub segments_pending: u32,
    /// Flag `queued`: prepared, waiting for a session. (This port prepares
    /// nothing ahead, whatever the number of write sessions: a session that
    /// needs a segment takes a free one, or grows the file, under the
    /// provider's lock. 0 unless a C++ owner left some. The C++ keeps one
    /// per active write session, at least one: gofractally/psitri#52.)
    pub segments_queued: u32,
    /// Flag `pinned`: segments the provider marked for new and hot objects
    /// (at most the pinned cache's budget of them).
    pub segments_pinned: u32,
    /// Segments that qualify for compaction now: read-only and in no other
    /// state (`may_compact`), with freed space at or over the threshold the
    /// compactor thread of this port goes by: [`crate::compactor::qualifies`]
    /// with [`crate::Allocator::compact_thresholds_now`], as its pass does
    /// (with a wait since sealing set, `compact_min_sealed_ms`, a segment
    /// over its threshold counts once it has been sealed that long). A pass
    /// moves segments only when those it would move give back a whole
    /// segment between them: this can stay above 0 while nothing is moved.
    /// The freed space is taken as the compactor takes it: without what its
    /// own copies left unused in a segment it filled (a record of the process
    /// that compacts; a sample taken through another open of the store
    /// counts those bytes too).
    pub segments_compactable: u32,
    /// Sum of freed space over segments that are not free.
    pub reclaimable_bytes: u64,

    /// Positions of the recycle queue between the oldest position a session
    /// holds locked and the queue's end (its push position). 0: no session
    /// holds a position behind the end.
    pub oldest_reader_lag: u32,
    /// Session numbers in use (of 64), the compactor's included.
    pub sessions: u32,
    /// Emptied segments in the recycle queue (capacity 1024).
    pub recycled_queue_depth: u32,
    /// Zones of control blocks allocated.
    pub control_block_zones: u32,

    /// When the compactor last reported being alive: milliseconds since the
    /// Unix epoch by the system (wall) clock. 0: never started.
    pub compactor_last_alive_ms: i64,
    /// System clock now minus `compactor_last_alive_ms`, not below 0. The
    /// compactor reports between segments.
    pub compactor_heartbeat_age_ms: u64,

    /// Bytes synced, summed over the 64 session slots. A slot is zeroed at
    /// open only, never when its number is given to a new session: the sum
    /// does not decrease while the store is open.
    pub bytes_written: u64,
    /// Failed mlock calls of the segment provider (none are made unless
    /// [`crate::Allocator::set_mlock_pinned`] is on).
    pub mlock_failures: u64,
    /// The read cache's promotion threshold now (the controller moves it).
    pub cache_difficulty: u64,
    /// The read cache's totals since the store was created (bytes promoted,
    /// by where from and where to; what was left where it was).
    pub read_cache: crate::CacheTotals,
    /// Addresses the sessions queued for promotion that the compactor has not
    /// looked at yet (the 64 read-cache queues together).
    pub read_cache_backlog: u64,
    /// Deferred releases: what waits now, and the counters since this process
    /// opened the store ([`crate::ReleaseStats`]). All zero on a store opened
    /// read-only.
    pub release: crate::ReleaseStats,
    /// Operations by kind ([`SessionOperation`]), summed over the 64 rows of
    /// `session_ops.bin`. Zeroed at open only. All 0 on a store opened
    /// read-only (it has no sessions).
    pub operations: [u64; SESSION_OPERATION_COUNT],

    // ── added for gofractally/psitri#52 (appended, as in the C++) ─────────────
    /// The size of a segment, bytes.
    pub segment_bytes: u64,
    /// The compaction thresholds as configured, in BYTES of freed space
    /// ([`crate::Allocator::set_compact_thresholds`] changes them; C++
    /// `compact_unpinned_threshold_bytes`, `compact_pinned_threshold_bytes`).
    /// A configured value of N MiB is N * 2^20, except the largest (the
    /// segment size), which is [`crate::compactor::WHOLLY_FREED_BYTES`]: only a
    /// segment with nothing live in it. Each applies to the segments of its
    /// kind, by the `pinned` flag.
    pub compact_unpinned_threshold_bytes: u64,
    pub compact_pinned_threshold_bytes: u64,
    /// The address space asked of the system for the segment file at this
    /// open, bytes: not `max_database_size` itself but what the store asks for
    /// to be able to reach it (the filesystem's capacity when no limit is
    /// configured, four times the limit and at least 64 GiB when one is, at
    /// most 32 TiB). On a store opened read-only (which reserves nothing): as
    /// its last read-write owner left it; 0 when that owner did not record it.
    pub address_space_asked_bytes: u64,
    /// What the system granted: the same, or a half, a quarter, ... of it when
    /// it refused. The segment file cannot grow past it in this open. Less
    /// than `address_space_asked_bytes`: the request was refused. (Both are the
    /// read-write owner's, in C++ too: a read-only open reports what the last
    /// owner recorded.)
    pub address_space_granted_bytes: u64,
    /// Bytes the compactor has copied since open (the copies of what was live
    /// in the segments it compacted). Zeroed at open. `bytes_written` counts
    /// these bytes too, once they are synced (the compactor writes through a
    /// session of its own, one of the 64 slots summed there).
    pub compactor_bytes_copied: u64,
    /// Syncs of a segment that wrote a sync header (one that finds nothing new
    /// writes none and is not counted), summed over the 64 session rows of
    /// `session_ops.bin`, the compactor's included. Zeroed at open.
    pub syncs: u64,
    /// Over those syncs: the bytes the header's region took of its segment
    /// less the 64 bytes of the header itself. A sync of a segment that is
    /// being written ends at the next boundary of an OS page, so this is the
    /// rest of that page; a marker or terminal header of one grain (128 bytes)
    /// adds 64; the sync that closes a finalized segment has its region reach
    /// the segment's end and adds that tail. Zeroed at open.
    pub sync_padding_bytes: u64,
    /// The operator's limit as configured for this open
    /// (`RuntimeConfig::max_database_size`; on a store opened read-only, what
    /// `set_reported_limits` was given), bytes; 32 TiB when none is configured.
    ///
    /// THE STORE IS CAPPED BELOW ITS CONFIGURED SIZE exactly when
    /// `address_space_granted_bytes < address_space_asked_bytes` (the system
    /// refused the reservation; it was halved) and
    /// `address_space_granted_bytes < max_database_size_bytes` (what was
    /// granted is less than the limit the operator set). The first alone is
    /// not that (the store asks for four times its limit), nor the second
    /// (with no limit the store asks for the filesystem's capacity).
    pub max_database_size_bytes: u64,

    // ── added for gofractally/psitri#63 (appended; the C++ `store_health` does
    // not have these yet) ─────────────────────────────────────────────────────
    /// What the sessions read, wrote and allocated, summed over the 64
    /// session numbers ([`crate::session_io`]): bytes of keys and values
    /// handed to callers and given by them, bytes the allocation positions
    /// advanced by (against the bytes given: the write amplification), and
    /// the estimated reads that found their object in a pinned segment and in
    /// another. Since the store was opened; all 0 on a store opened read-only
    /// (it has no sessions).
    pub io: crate::SessionIoCounts,
    /// Session numbers in use now by what they were started for
    /// ([`crate::SessionKind`]): readers, writers, and the store's own
    /// threads. Together: `sessions` (the figures of a sample are loaded one
    /// after another, so while sessions start and end the three need not add
    /// up to it).
    pub read_sessions: u32,
    pub write_sessions: u32,
    pub background_sessions: u32,
    /// The least time a segment has been sealed before the threshold of its
    /// kind takes it, milliseconds
    /// ([`crate::Allocator::set_compact_min_sealed_ms`]); 0: no wait. A
    /// setting of this open, not of the store.
    pub compact_min_sealed_ms: u64,
}

/// C++ `sal::segment_health`: one segment's meta as it lies in the header.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(C)]
pub struct SegmentHealth {
    /// Virtual age, as the store keeps it.
    pub vage: u64,
    /// Bytes freed in the segment.
    pub freed: u32,
    /// `segment_meta::segment_flags` (1 read-only, 2 pinned, 4 active,
    /// 8 pending, 16 free, 32 queued).
    pub flags: u32,
}
const _: () = assert!(core::mem::size_of::<SegmentHealth>() == 16);

/// The gate between the samples and the allocator's unmapping of what they
/// read: a count of the samples under way, and above it two bits. Every
/// operation is sequentially consistent; nothing on a writer's path touches
/// it.
pub(crate) struct Gate(AtomicU32);
/// The regions are going away: no sample starts any more.
const GATE_CLOSED: u32 = 1 << 31;
/// Samples are held back for a moment ([`Gate::hold`]).
const GATE_HELD: u32 = 1 << 30;
impl Gate {
    pub(crate) const fn new() -> Gate {
        Gate(AtomicU32::new(0))
    }
    /// Runs `sample` counted as a sample under way, for as long as it runs
    /// (also when it panics: a count left raised would hang every hold and
    /// the close). `None`, and `sample` is not run, once the gate is closed.
    pub(crate) fn inside<R>(&self, sample: impl FnOnce() -> R) -> Option<R> {
        let _inside = self.enter()?;
        Some(sample())
    }
    /// A sample starts: counted until the value returned is dropped. `None`
    /// once the gate is closed; while it is held, waited for (and then
    /// `None` if the gate was closed meanwhile). The count goes up only
    /// from a word that has neither bit, so once either is set no sample
    /// starts.
    fn enter(&self) -> Option<Inside<'_>> {
        let mut gate = self.0.load(SeqCst);
        loop {
            if gate & GATE_CLOSED != 0 {
                return None;
            }
            if gate & GATE_HELD != 0 {
                std::thread::yield_now();
                gate = self.0.load(SeqCst);
                continue;
            }
            match self.0.compare_exchange_weak(gate, gate + 1, SeqCst, SeqCst) {
                Ok(_) => return Some(Inside(self)),
                Err(now) => gate = now,
            }
        }
    }
    /// No sample starts from here on, and the ones under way are waited for.
    pub(crate) fn close(&self) {
        self.0.fetch_or(GATE_CLOSED, SeqCst);
        self.wait_for_samples();
    }
    /// No sample is under way when this returns, and one that comes while
    /// the value returned is alive waits until it is dropped. One hold at a
    /// time (the first to end would let samples start under the other): the
    /// one caller is the store's owner, in its close.
    pub(crate) fn hold(&self) -> SamplesHeld<'_> {
        self.0.fetch_or(GATE_HELD, SeqCst);
        self.wait_for_samples();
        SamplesHeld(self)
    }
    fn wait_for_samples(&self) {
        while self.0.load(SeqCst) & !(GATE_CLOSED | GATE_HELD) != 0 {
            std::thread::yield_now();
        }
    }
}
/// [`Gate::enter`]: a sample under way.
struct Inside<'a>(&'a Gate);
impl Drop for Inside<'_> {
    fn drop(&mut self) {
        self.0 .0.fetch_sub(1, SeqCst);
    }
}
/// [`Gate::hold`]: samples start again when this is dropped.
pub(crate) struct SamplesHeld<'a>(&'a Gate);
impl Drop for SamplesHeld<'_> {
    fn drop(&mut self) {
        self.0 .0.fetch_and(!GATE_HELD, SeqCst);
    }
}

const PRIOR_UNKNOWN: u8 = 255;

/// What a [`HealthReader`] and its allocator share.
pub(crate) struct HealthShared {
    header: MemRegion,
    /// The segment file as the allocator has it mapped. Read only where a
    /// wait since sealing is set, and then only the close time in the footer
    /// of a segment that is over its threshold
    /// ([`crate::compactor::sealed_ms_for`]).
    segs: MemRegion,
    /// [`crate::Allocator::set_compact_min_sealed_ms`]: process memory, not
    /// the store's configuration.
    min_sealed_ms: AtomicU64,
    /// The sessions' I/O counters ([`crate::session_io`]): process memory,
    /// alive as long as this value.
    pub(crate) io: crate::session_io::SessionIoTable,
    /// `session_ops.bin`; empty for a store opened read-only.
    session_ops: MemRegion,
    /// The control-block allocator's header file and where its
    /// `allocated_zones` lies; or no region and the number itself (a store
    /// opened read-only).
    ptrs: (MemRegion, usize, u32),
    /// Samples under way, "the regions are going away" and "wait a moment".
    /// Written by samplers, by the allocator's drop and by a close that cuts
    /// the segment file's free tail: nothing on a writer's path touches it.
    gate: Gate,
    /// Bytes of the segment file that are mapped (the allocator's `segs_len`).
    pub(crate) segs_len: AtomicU64,
    limit_bytes: AtomicU64,
    limit_kind: AtomicU8,
    pub(crate) cannot_grow: AtomicBool,
    prior_shutdown: AtomicU8,
    /// The store could not be given one more segment when the limits were last
    /// worked out (`evaluate_limits`: `room_segments` 0). This is what
    /// `compact_deadest_segments` goes by; `cannot_grow` is only set by a
    /// refusal of the filesystem.
    no_room: AtomicBool,
    /// `max_database_size` as configured for this open.
    max_database_size: AtomicU64,
    /// The deferred releases' shared state and counters ([`crate::release`]).
    pub(crate) release: crate::release::ReleaseState,
    /// Per segment, the bytes that the compactor's own copying left unused in
    /// it and that are counted in its freed space: the sync headers of its
    /// passes with their padding, and the end no object fitted in. Process
    /// memory, not the store's: one count for every segment the file can
    /// have under this open, none for a store opened read-only (it has no
    /// compactor). See [`HealthShared::freed_to_gain`].
    left_by_copies: Box<[AtomicU32]>,
}
// SAFETY: the regions are used only inside the gate ([`Gate::inside`]) or by
// the allocator itself, which keeps them mapped, and only through atomics.
unsafe impl Send for HealthShared {}
unsafe impl Sync for HealthShared {}

impl HealthShared {
    pub(crate) fn new(
        header: MemRegion,
        segs: MemRegion,
        session_ops: MemRegion,
        ptrs: (MemRegion, usize, u32),
        segs_len: u64,
        most_segments: u32,
    ) -> HealthShared {
        HealthShared {
            left_by_copies: (0..most_segments).map(|_| AtomicU32::new(0)).collect(),
            header,
            segs,
            min_sealed_ms: AtomicU64::new(0),
            io: Default::default(),
            session_ops,
            ptrs,
            gate: Gate::new(),
            segs_len: AtomicU64::new(segs_len),
            limit_bytes: AtomicU64::new(0),
            limit_kind: AtomicU8::new(HealthLimitKind::None as u8),
            cannot_grow: AtomicBool::new(false),
            prior_shutdown: AtomicU8::new(PRIOR_UNKNOWN),
            max_database_size: AtomicU64::new(0),
            no_room: AtomicBool::new(false),
            release: Default::default(),
        }
    }
    /// The limit as `evaluate_limits` just worked it out. Stored only when it
    /// differs, so that writers that find the same limit share the line
    /// read-only.
    pub(crate) fn publish_limit(&self, bytes: u64, kind: HealthLimitKind) {
        if self.limit_bytes.load(Relaxed) != bytes {
            self.limit_bytes.store(bytes, Relaxed);
        }
        if self.limit_kind.load(Relaxed) != kind as u8 {
            self.limit_kind.store(kind as u8, Relaxed);
        }
    }
    /// Stored only when it differs (see `publish_limit`).
    pub(crate) fn publish_no_room(&self, none: bool) {
        if self.no_room.load(Relaxed) != none {
            self.no_room.store(none, Relaxed);
        }
    }
    pub(crate) fn set_max_database_size(&self, bytes: i64) {
        self.max_database_size.store(bytes.max(0) as u64, Relaxed);
    }
    pub(crate) fn set_min_sealed_ms(&self, ms: u64) {
        self.min_sealed_ms.store(ms, Relaxed);
    }
    /// The thresholds in force: the configured ones as this port applies them,
    /// the wait since sealing set for this open, and the clause of a store
    /// that cannot grow while it cannot.
    pub(crate) fn thresholds_now(&self) -> crate::compactor::CompactThresholds {
        let mut t = thresholds_in_force(self.header);
        t.min_sealed_ms = self.min_sealed_ms.load(Relaxed);
        if self.cannot_grow.load(Relaxed) || self.no_room.load(Relaxed) {
            t.cannot_grow_bytes = crate::compactor::DEADEST_MIN_FREED_BYTES;
        }
        t
    }
    pub(crate) fn set_prior_shutdown(&self, prior: PriorShutdown) {
        let raw = match prior {
            PriorShutdown::Clean => 0,
            PriorShutdown::ProcessStopped => 1,
            PriorShutdown::SystemStopped => 2,
        };
        self.prior_shutdown.store(raw, Relaxed);
    }
    /// The allocator is about to unmap its files: no sample starts from here
    /// on, and the one that is under way (if any) is waited for.
    pub(crate) fn retire(&self) {
        self.gate.close();
    }
    /// The allocator is about to cut segments off the end of its file
    /// (`close`: the free tail) and stays usable for reads after it: no
    /// sample is under way when this returns, and one that comes while the
    /// value returned is alive waits until it is dropped. A sample can be
    /// reading a footer (with a wait since sealing set) of a segment it saw
    /// read-only a moment ago; the cut unmaps that page.
    pub(crate) fn hold_samples(&self) -> SamplesHeld<'_> {
        self.gate.hold()
    }

    /// The compactor's session counted `bytes` of segment `seg` as freed
    /// that hold no object and never held one: a sync header of its own with
    /// its padding, or the end of the segment that the next copy did not fit
    /// in.
    pub(crate) fn note_left_by_a_copy(&self, seg: u32, bytes: u32) {
        if let Some(left) = self.left_by_copies.get(seg as usize) {
            left.fetch_add(bytes, Relaxed);
        }
    }
    /// A session takes segment `seg` to fill it (the one way a segment comes
    /// to be written again): what a copy left in it described its last use.
    /// Stored only where it changes something.
    pub(crate) fn segment_taken_anew(&self, seg: u32) {
        if let Some(left) = self.left_by_copies.get(seg as usize) {
            if left.load(Relaxed) != 0 {
                left.store(0, Relaxed);
            }
        }
    }
    /// What moving segment `seg` can give back, of the `freed` bytes its
    /// count holds: what the compactor chooses by, and what health counts
    /// compactable segments by.
    ///
    /// The freed space of a segment the compactor filled is, when nothing in
    /// it has died, what its own copying left unused: a sync header for each
    /// segment it moved into it, and the end no object fitted in. A copy of
    /// that segment leaves an end like it in the segment it fills, so it
    /// gives nothing back, and a pass that took such segments for their
    /// count found as much to take when it was done: on a store that cannot
    /// grow, where a segment's worth between 64 segments is enough, it never
    /// ended. So those bytes are not counted here. They stay in the segment's
    /// freed space, which says what of the file holds nothing, and they count
    /// again the moment nothing in the segment is live: it then comes back
    /// whole, with nothing to copy.
    ///
    /// What a copy would give back is not recorded: an end of half a segment
    /// or more, and what a session left that has ended
    /// (`AllocatorSession::count_unused`). The headers are the exception. A
    /// segment filled from N others holds N of them, and a copy of it would
    /// leave one. They are a grain each, and with page protection up to a
    /// page: at most a page for every segment moved, each of which was moved
    /// for the freed space it held.
    ///
    /// The record is this process's. After a reopen it is empty, and the
    /// segments an earlier compactor filled count in full once more: each is
    /// moved at most once for it.
    pub(crate) fn freed_to_gain(&self, seg: u32, freed: u32) -> u32 {
        if freed as u64 >= crate::compactor::WHOLLY_FREED_BYTES {
            return freed;
        }
        match self.left_by_copies.get(seg as usize) {
            Some(left) => freed.saturating_sub(left.load(Relaxed)),
            None => freed,
        }
    }

    fn segment_count(&self) -> u32 {
        (self.segs_len.load(Relaxed) / SEGMENT_SIZE).min(MAX_SEGMENT_COUNT) as u32
    }
    /// The figures. The caller keeps the regions mapped (the gate, or being
    /// the allocator).
    pub(crate) fn sample(&self) -> StoreHealth {
        use state::segment_meta as m;
        let h = self.header;
        let mut out = StoreHealth {
            store_bytes: self.segs_len.load(Relaxed),
            limit_bytes: self.limit_bytes.load(Relaxed),
            limit_kind: match self.limit_kind.load(Relaxed) {
                1 => HealthLimitKind::ConfiguredSize,
                2 => HealthLimitKind::DiskSpace,
                _ => HealthLimitKind::None,
            },
            cannot_grow: self.cannot_grow.load(Relaxed),
            prior_shutdown: match self.prior_shutdown.load(Relaxed) {
                0 => Some(PriorShutdown::Clean),
                1 => Some(PriorShutdown::ProcessStopped),
                2 => Some(PriorShutdown::SystemStopped),
                _ => None,
            },
            ..StoreHealth::default()
        };
        out.segment_count = self.segment_count();
        // The compactor's thresholds and its decision (`compact_threshold_pass`): the same
        // loads of the mapped configuration, the same function.
        let thresholds = self.thresholds_now();
        let now_ms = crate::allocator::now_msec();
        out.max_database_size_bytes = self.max_database_size.load(Relaxed);
        let (unpinned_mb, pinned_mb) = configured_thresholds_mb(h);
        out.segment_bytes = SEGMENT_SIZE;
        out.compact_min_sealed_ms = thresholds.min_sealed_ms;
        out.compact_unpinned_threshold_bytes =
            crate::compactor::compact_threshold_bytes(unpinned_mb);
        out.compact_pinned_threshold_bytes = crate::compactor::compact_threshold_bytes(pinned_mb);
        out.address_space_asked_bytes = h
            .atomic_u64(state::OFFSET_ADDRESS_SPACE_ASKED)
            .load(Relaxed);
        out.address_space_granted_bytes = h
            .atomic_u64(state::OFFSET_ADDRESS_SPACE_GRANTED)
            .load(Relaxed);
        out.compactor_bytes_copied = h
            .atomic_u64(state::OFFSET_COMPACTOR_BYTES_COPIED)
            .load(Relaxed);
        for seg in 0..out.segment_count as usize {
            let at = state::OFFSET_SEGMENT_DATA + seg * m::SIZE;
            let flags = h.atomic_u32(at + m::FLAGS).load(Relaxed);
            let freed = h.atomic_u32(at + m::FREED_SPACE).load(Relaxed);
            out.segments_free += (flags & m::FREE != 0) as u32;
            out.segments_active += (flags & m::ACTIVE != 0) as u32;
            // (a pending segment keeps read_only beside pending: counted as pending)
            out.segments_read_only += (flags & (m::READ_ONLY | m::PENDING) == m::READ_ONLY) as u32;
            out.segments_pending += (flags & m::PENDING != 0) as u32;
            out.segments_queued += (flags & m::QUEUED != 0) as u32;
            out.segments_pinned += (flags & m::PINNED != 0) as u32;
            if flags & m::FREE == 0 {
                out.reclaimable_bytes += freed as u64;
            }
            // (as the compactor counts it: not what its own copies left unused)
            let to_gain = self.freed_to_gain(seg as u32, freed);
            // (a footer is read only with a wait since sealing set, and then
            // only of a segment that is over its threshold)
            let sealed_ms = crate::compactor::sealed_ms_for(
                self.segs,
                seg as u32,
                to_gain,
                flags,
                now_ms,
                &thresholds,
            );
            if crate::compactor::qualifies(
                seg as u32,
                to_gain,
                flags,
                sealed_ms,
                now_ms,
                &thresholds,
            ) {
                out.segments_compactable += 1;
            }
        }

        // the read-lock queue
        use state::read_lock_queue as rlq;
        let end = h.atomic_u64(rlq::RECYCLED_PUSH_POS).load(Relaxed);
        let read = h.atomic_u64(rlq::RECYCLED_READ_POS).load(Relaxed);
        out.recycled_queue_depth = end.wrapping_sub(read).min(rlq::RECYCLED_CAPACITY as u64) as u32;
        let mut lag = 0i32;
        for session in 0..64 {
            let locked = h
                .atomic_u64(rlq::SESSION_LOCKS + session * rlq::SESSION_LOCK_STRIDE)
                .load(Relaxed) as u32;
            if locked != u32::MAX {
                // (a position can be read as ahead of an end loaded before it: not a lag)
                lag = lag.max((end as u32).wrapping_sub(locked) as i32);
            }
        }
        out.oldest_reader_lag = lag as u32;
        out.sessions = 64
            - h.atomic_u64(state::session_data::FREE_SESSIONS)
                .load(Relaxed)
                .count_ones();
        let (ptrs_header, allocated_zones, fixed) = self.ptrs;
        out.control_block_zones = if ptrs_header.len() == 0 {
            fixed
        } else {
            ptrs_header.atomic_u32(allocated_zones).load(Relaxed)
        };

        // the compactor's `segment_thread_state`: running, pid, start, last alive
        let thread = state::OFFSET_COMPACT_THREAD_STATE;
        out.compactor_running = h.atomic_u8(thread).load(Relaxed) != 0;
        out.compactor_last_alive_ms = h.atomic_u64(thread + 16).load(Relaxed) as i64;
        if out.compactor_last_alive_ms != 0 {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64);
            out.compactor_heartbeat_age_ms = (now - out.compactor_last_alive_ms).max(0) as u64;
        }

        for session in 0..state::session_data::SESSION_CAP {
            out.bytes_written = out.bytes_written.wrapping_add(
                h.atomic_u64(state::session_data::TOTAL_BYTES_WRITTEN + session * 8)
                    .load(Relaxed),
            );
        }
        // `failed_mlock_regions`: the second of the provider's four counters
        out.mlock_failures = h.atomic_u64(state::provider::COUNTERS + 8).load(Relaxed);
        out.cache_difficulty = h
            .atomic_u64(state::cache_difficulty::CACHE_DIFFICULTY)
            .load(Relaxed);
        out.read_cache = crate::mapped_memory::cache_difficulty::CacheDifficulty::new(
            &self.header,
            state::OFFSET_CACHE_DIFFICULTY,
        )
        .totals();
        out.read_cache_backlog = queue_usage(
            h,
            state::session_data::RCACHE_QUEUE,
            state::session_data::RCACHE_QUEUE_SIZE,
        );
        out.release = self.release.stats(|| {
            queue_usage(
                h,
                state::session_data::RELEASE_QUEUE,
                state::session_data::RELEASE_QUEUE_SIZE,
            )
        });
        if self.session_ops.len() >= session_ops::BYTES {
            for session in 0..session_ops::SESSIONS {
                let row = session_ops::ROWS + session * session_ops::ROW_BYTES;
                for (op, total) in out.operations.iter_mut().enumerate() {
                    *total =
                        total.wrapping_add(self.session_ops.atomic_u64(row + op * 8).load(Relaxed));
                }
                out.syncs = out.syncs.wrapping_add(
                    self.session_ops
                        .atomic_u64(row + session_ops::SYNCS)
                        .load(Relaxed),
                );
                out.sync_padding_bytes = out.sync_padding_bytes.wrapping_add(
                    self.session_ops
                        .atomic_u64(row + session_ops::SYNC_PADDING_BYTES)
                        .load(Relaxed),
                );
            }
        }
        let (io, [read, write, background]) = self.io.totals();
        out.io = io;
        out.read_sessions = read;
        out.write_sessions = write;
        out.background_sessions = background;
        out
    }
    pub(crate) fn segments(&self, out: &mut [SegmentHealth]) -> usize {
        use state::segment_meta as m;
        let n = (self.segment_count() as usize).min(out.len());
        for (seg, entry) in out[..n].iter_mut().enumerate() {
            let at = state::OFFSET_SEGMENT_DATA + seg * m::SIZE;
            *entry = SegmentHealth {
                vage: self.header.atomic_u64(at + m::VAGE).load(Relaxed),
                freed: self.header.atomic_u32(at + m::FREED_SPACE).load(Relaxed),
                flags: self.header.atomic_u32(at + m::FLAGS).load(Relaxed),
            };
        }
        n
    }
}

/// A handle through which a store's health figures are sampled, for a thread
/// that is not a session (a node's sampler). Cheap to clone and to keep: it
/// holds the regions of the files a sample reads (the mapped header,
/// `session_ops.bin`, the control-block header, and the segment file for the
/// footers a wait since sealing makes it read) and a gate, not the store. See
/// the module documentation for what a sample does and does not touch.
#[derive(Clone)]
pub struct HealthReader {
    shared: Arc<HealthShared>,
}
impl HealthReader {
    pub(crate) fn new(shared: Arc<HealthShared>) -> HealthReader {
        HealthReader { shared }
    }
    /// The figures now. `None` once the store has been dropped (its files are
    /// unmapped).
    pub fn sample(&self) -> Option<StoreHealth> {
        self.shared.gate.inside(|| self.shared.sample())
    }
    /// The meta of the first `out.len()` segments, for a map of the segments.
    /// Returns how many were written: min(`out.len()`, segments in the file).
    /// `None` once the store has been dropped.
    pub fn segments(&self, out: &mut [SegmentHealth]) -> Option<usize> {
        self.shared.gate.inside(|| self.shared.segments(out))
    }
    /// One row per session number (the first 64 of `out`): what the number is
    /// in use for and its I/O counters ([`crate::session_io`]). Returns how
    /// many were written. Process memory that lives as long as this handle:
    /// it answers after the store was dropped too, with the last figures.
    pub fn session_io(&self, out: &mut [crate::SessionIoRow]) -> usize {
        self.shared.io.rows(out)
    }
    /// Estimated reads of each of the first `out.len()` segments since the
    /// store was opened, from the reads the read cache sampled
    /// ([`crate::session_io`]), summed over the sessions. Two readings give
    /// the reads of each segment in between.
    pub fn segment_reads(&self, out: &mut [f64]) {
        self.shared.io.segment_reads(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// What `flag` is a little later: for a thread that must NOT have got
    /// somewhere. (A thread that is slow to start makes this pass where the
    /// gate is wrong, never fail where it is right.)
    fn a_little_later(flag: &AtomicBool) -> bool {
        std::thread::sleep(Duration::from_millis(50));
        flag.load(SeqCst)
    }

    #[test]
    fn a_hold_waits_for_the_sample_under_way_and_so_does_the_close() {
        for close in [false, true] {
            let gate = Gate::new();
            let inside = gate.enter().expect("open");
            let done = AtomicBool::new(false);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    if close {
                        gate.close();
                    } else {
                        drop(gate.hold());
                    }
                    done.store(true, SeqCst);
                });
                assert!(!a_little_later(&done), "close {close}");
                drop(inside);
            });
            assert!(done.load(SeqCst));
            // closed: no sample starts again; held and let go: one does
            assert_eq!(gate.enter().is_some(), !close);
        }
    }

    #[test]
    fn while_samples_are_held_one_that_comes_waits_and_then_starts() {
        let gate = Gate::new();
        let held = gate.hold();
        let entered = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let sample = scope.spawn(|| {
                let inside = gate.enter();
                entered.store(true, SeqCst);
                inside.is_some()
            });
            assert!(!a_little_later(&entered));
            drop(held);
            assert!(sample.join().unwrap());
        });
        assert_eq!(gate.0.load(SeqCst), 0);
    }

    #[test]
    fn the_gate_counts_samples_and_keeps_its_two_bits_apart() {
        let gate = Gate::new();
        let (a, b) = (gate.enter().unwrap(), gate.enter().unwrap());
        assert_eq!(gate.0.load(SeqCst), 2);
        drop(a);
        drop(b);
        assert_eq!(gate.0.load(SeqCst), 0);
        // a hold with nothing under way returns at once, and is over when
        // its value is dropped
        let held = gate.hold();
        assert_eq!(gate.0.load(SeqCst), GATE_HELD);
        drop(held);
        assert_eq!(gate.0.load(SeqCst), 0);
        // The close after a hold (a close in place, then the drop of the
        // store) does not wait, and no sample starts. A hold after the
        // close is nothing the allocator does; the gate takes it.
        gate.close();
        assert!(gate.enter().is_none());
        drop(gate.hold());
        assert_eq!(gate.0.load(SeqCst), GATE_CLOSED);
        assert!(gate.enter().is_none());
        // A sample that waits through a hold and finds the gate closed when
        // the hold ends: None. (The allocator never closes while it holds;
        // this is the gate's own word. A thread slow to start makes it an
        // enter after the close, which must be None as well.)
        let gate = Gate::new();
        let held = gate.hold();
        std::thread::scope(|scope| {
            let sample = scope.spawn(|| gate.enter().is_some());
            std::thread::sleep(Duration::from_millis(20));
            gate.0.fetch_or(GATE_CLOSED, SeqCst);
            drop(held);
            assert!(!sample.join().unwrap());
        });
    }

    /// What a reader's sample goes through: the sample runs counted, and
    /// not at all once the gate is closed.
    #[test]
    fn a_sample_runs_inside_the_gate_or_not_at_all() {
        let gate = Gate::new();
        assert_eq!(gate.inside(|| gate.0.load(SeqCst)), Some(1));
        assert_eq!(gate.0.load(SeqCst), 0);
        gate.close();
        let mut ran = false;
        assert_eq!(gate.inside(|| ran = true), None);
        assert!(!ran);
    }

    /// The property everything rests on: once the close has returned, or
    /// while a hold is alive, no sample is inside, whatever the samplers
    /// were doing at that instant. Samplers run flat out against a closer;
    /// `shut` is true exactly while none may be inside. (A gate that
    /// checked its bits and then counted, in two steps, fails this in most
    /// runs, not in every one: it is a race.)
    #[test]
    fn no_sample_is_inside_once_the_close_or_a_hold_has_returned() {
        for round in 0..200 {
            let gate = Gate::new();
            let shut = AtomicBool::new(false);
            std::thread::scope(|scope| {
                for _ in 0..3 {
                    scope.spawn(|| {
                        while gate
                            .inside(|| {
                                assert!(!shut.load(SeqCst), "started, round {round}");
                                std::hint::spin_loop();
                                assert!(!shut.load(SeqCst), "inside, round {round}");
                            })
                            .is_some()
                        {}
                    });
                }
                for _ in 0..20 {
                    let held = gate.hold();
                    shut.store(true, SeqCst);
                    std::hint::spin_loop();
                    shut.store(false, SeqCst);
                    drop(held);
                    std::thread::yield_now();
                }
                gate.close();
                shut.store(true, SeqCst);
            });
            assert_eq!(gate.0.load(SeqCst), GATE_CLOSED);
        }
    }

    /// A sample that panics leaves the gate: its count left raised would make
    /// the next hold, and the close, wait for ever.
    #[test]
    fn a_sample_that_panics_is_not_counted_for_ever() {
        let gate = Gate::new();
        // (unwinding without the panic hook: nothing is printed)
        let panicked = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
            gate.inside(|| std::panic::resume_unwind(Box::new("in a sample")))
        }));
        assert!(panicked.is_err());
        assert_eq!(gate.0.load(SeqCst), 0);
        drop(gate.hold());
        gate.close();
    }

    /// The part of the mapped header that holds the sessions' queues, zeroed
    /// (pages nothing touches cost nothing).
    struct Queues {
        _words: Vec<u64>,
        region: MemRegion,
    }
    fn queues() -> Queues {
        use state::session_data as sd;
        let bytes = sd::RELEASE_QUEUE + sd::SESSION_CAP * sd::RELEASE_QUEUE_SIZE;
        let mut words = vec![0u64; bytes.div_ceil(8)];
        // SAFETY: the vector is owned by the struct that holds the region and
        // is not resized.
        let region = unsafe { MemRegion::new(words.as_mut_ptr().cast(), bytes) };
        Queues {
            _words: words,
            region,
        }
    }
    /// As `Allocator::release_queued_now` and a health sample ask.
    fn release_backlog(q: &Queues) -> u64 {
        queue_usage(
            q.region,
            state::session_data::RELEASE_QUEUE,
            state::session_data::RELEASE_QUEUE_SIZE,
        )
    }

    /// One producer and one consumer on a queue, as a session and the release
    /// thread are, and a sampler beside them: no sample is more than a queue
    /// holds. (Loaded push position first and not bounded, a push and a pop
    /// between the two loads made the queue count for nearly 2^64:
    /// gofractally/psitri#67. A race: with that code this test fails in most
    /// runs, not in all. With today's it cannot fail: what bounds a sample is
    /// arithmetic, see the next test, not the order of two loads.)
    #[test]
    fn the_backlog_sampled_beside_a_producer_and_a_consumer_is_never_more_than_a_queue_holds() {
        use crate::mapped_memory::release_queue::{ReleaseQueue, CAPACITY};
        use crate::numbers::PtrAddress;
        let q = queues();
        let queue = ReleaseQueue::of_session(&q.region, 0);
        let stop = AtomicBool::new(false);
        let (worst, samples) = std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut next = 1u32;
                while !stop.load(Relaxed) {
                    if queue.try_push(PtrAddress(next)) {
                        next = next.wrapping_add(1);
                    }
                }
            });
            scope.spawn(|| {
                let mut out = [PtrAddress(0); 64];
                while !stop.load(Relaxed) {
                    queue.pop(&mut out);
                }
            });
            let (mut worst, mut samples) = (0u64, 0u64);
            let until = std::time::Instant::now() + Duration::from_millis(1500);
            while std::time::Instant::now() < until && worst <= CAPACITY {
                for _ in 0..1000 {
                    worst = worst.max(release_backlog(&q));
                }
                samples += 1000;
            }
            stop.store(true, SeqCst);
            (worst, samples)
        });
        assert!(
            worst <= CAPACITY,
            "a sample of {worst} waiting in a queue of {CAPACITY}, within {samples} samples"
        );
    }

    /// The arithmetic of that, without the race. Positions as a sampler that
    /// loaded the push position first could see them (the read position two
    /// pops further on) count for nothing, beside a queue with six waiting.
    /// Positions as a sampler sees them that was taken off its processor
    /// between its two loads, while five more than the queue holds were
    /// pushed and popped, count for a full queue. And positions that are not
    /// a queue's at all count for no more, so the sum of the queues cannot
    /// wrap, nor what a caller adds to it.
    #[test]
    fn a_queue_counts_for_nothing_where_the_read_position_is_ahead_and_never_for_more_than_it_holds(
    ) {
        use crate::mapped_memory::{rcache_queue, release_queue};
        use state::session_data as sd;
        let q = queues();
        let (push, read) = sd::positions(sd::RELEASE_QUEUE_SIZE - 2 * state::LINE);
        let set = |session: usize, pushed: u64, popped: u64| {
            let at = sd::RELEASE_QUEUE + session * sd::RELEASE_QUEUE_SIZE;
            q.region.atomic_u64(at + push).store(pushed, SeqCst);
            q.region.atomic_u64(at + read).store(popped, SeqCst);
        };
        let full = release_queue::CAPACITY;
        assert_eq!(release_backlog(&q), 0);
        set(0, 5, 7);
        set(1, 10, 4);
        assert_eq!(release_backlog(&q), 6);
        set(2, 1000 + full + 5, 1000);
        assert_eq!(release_backlog(&q), 6 + full);
        for session in 0..sd::SESSION_CAP {
            set(session, u64::MAX, 0);
        }
        assert_eq!(release_backlog(&q), sd::SESSION_CAP as u64 * full);
        assert_eq!(
            (
                waiting(7, 5, 8),
                waiting(4, 10, 8),
                waiting(3, 3, 8),
                waiting(1, 10, 8)
            ),
            (0, 6, 0, 8)
        );
        // the capacity a sample takes from a queue's size is the queue's own
        assert_eq!(
            ((sd::RELEASE_QUEUE_SIZE - 2 * state::LINE) / 4) as u64,
            release_queue::CAPACITY
        );
        assert_eq!(
            ((sd::RCACHE_QUEUE_SIZE - 2 * state::LINE) / 4) as u64,
            rcache_queue::CAPACITY
        );
    }
}
