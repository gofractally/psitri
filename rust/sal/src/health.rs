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
//! happened between two loads.
//!
//! The reader is a handle of its own: it shares with the allocator only the
//! regions of those files and a gate. The allocator closes the gate before it
//! unmaps anything (waiting for a sample that is under way, which takes
//! microseconds); a reader that outlives its store answers `None`.
//!
//! The fields have the names and meanings of the C++ `sal::store_health`.

use crate::config::{MAX_SEGMENT_COUNT, SEGMENT_SIZE};
use crate::mapped_memory::allocator_state as state;
use crate::mapping::MemRegion;
use crate::shutdown_record::PriorShutdown;
use core::sync::atomic::Ordering::{Relaxed, SeqCst};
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
const _: () = assert!(SessionOperation::TreeRemoveRangeCounted as usize + 1 == SESSION_OPERATION_COUNT);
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
    const _: () = assert!(ROW_BYTES % LINE == 0 && ROW_BYTES >= super::SESSION_OPERATION_COUNT * 8);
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
    /// nothing ahead: 0 unless a C++ owner left some.)
    pub segments_queued: u32,
    /// Flag `pinned`. This port pins nothing: 0.
    pub segments_pinned: u32,
    /// Segments the compactor would take now: read-only and in no other state
    /// (`may_compact`), with freed space at or over the threshold the
    /// compactor thread of this port goes by
    /// ([`crate::compactor::compact_threshold_bytes`]).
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
    /// Failed mlock calls of the segment provider. This port locks nothing: 0.
    pub mlock_failures: u64,
    /// The promotion threshold as the header holds it. This port promotes
    /// nothing, so it stays what the header was created with.
    pub cache_difficulty: u64,
    /// Operations by kind ([`SessionOperation`]), summed over the 64 rows of
    /// `session_ops.bin`. Zeroed at open only. All 0 on a store opened
    /// read-only (it has no sessions).
    pub operations: [u64; SESSION_OPERATION_COUNT],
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

const GATE_CLOSED: u32 = 1 << 31;
const PRIOR_UNKNOWN: u8 = 255;

/// What a [`HealthReader`] and its allocator share.
pub(crate) struct HealthShared {
    header: MemRegion,
    /// `session_ops.bin`; empty for a store opened read-only.
    session_ops: MemRegion,
    /// The control-block allocator's header file and where its
    /// `allocated_zones` lies; or no region and the number itself (a store
    /// opened read-only).
    ptrs: (MemRegion, usize, u32),
    /// Samples under way (low bits) and "the regions are going away" (the high
    /// bit). Written by samplers and by the allocator's drop only: nothing on
    /// a writer's path touches it.
    gate: AtomicU32,
    /// Bytes of the segment file that are mapped (the allocator's `segs_len`).
    pub(crate) segs_len: AtomicU64,
    limit_bytes: AtomicU64,
    limit_kind: AtomicU8,
    pub(crate) cannot_grow: AtomicBool,
    prior_shutdown: AtomicU8,
    /// The compactor's threshold, fixed at open.
    compact_threshold: AtomicU64,
}
// SAFETY: the regions are used only between `enter` and `leave` (or by the
// allocator itself, which keeps them mapped), and only through atomics.
unsafe impl Send for HealthShared {}
unsafe impl Sync for HealthShared {}

impl HealthShared {
    pub(crate) fn new(
        header: MemRegion,
        session_ops: MemRegion,
        ptrs: (MemRegion, usize, u32),
        segs_len: u64,
        compact_threshold: u64,
    ) -> HealthShared {
        HealthShared {
            header,
            session_ops,
            ptrs,
            gate: AtomicU32::new(0),
            segs_len: AtomicU64::new(segs_len),
            limit_bytes: AtomicU64::new(0),
            limit_kind: AtomicU8::new(HealthLimitKind::None as u8),
            cannot_grow: AtomicBool::new(false),
            prior_shutdown: AtomicU8::new(PRIOR_UNKNOWN),
            compact_threshold: AtomicU64::new(compact_threshold),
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
    pub(crate) fn set_compact_threshold(&self, bytes: u64) {
        self.compact_threshold.store(bytes, Relaxed);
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
        self.gate.fetch_or(GATE_CLOSED, SeqCst);
        while self.gate.load(SeqCst) & !GATE_CLOSED != 0 {
            std::thread::yield_now();
        }
    }
    fn enter(&self) -> bool {
        if self.gate.fetch_add(1, SeqCst) & GATE_CLOSED != 0 {
            self.gate.fetch_sub(1, SeqCst);
            return false;
        }
        true
    }
    fn leave(&self) {
        self.gate.fetch_sub(1, SeqCst);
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
        let compact_threshold = self.compact_threshold.load(Relaxed);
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
            // `may_compact`, on the word already loaded
            if flags & !m::PINNED == m::READ_ONLY && freed as u64 >= compact_threshold {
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
        if self.session_ops.len() >= session_ops::BYTES {
            for session in 0..session_ops::SESSIONS {
                let row = session_ops::ROWS + session * session_ops::ROW_BYTES;
                for (op, total) in out.operations.iter_mut().enumerate() {
                    *total =
                        total.wrapping_add(self.session_ops.atomic_u64(row + op * 8).load(Relaxed));
                }
            }
        }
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
/// holds the mapped header's region and a gate, not the store. See the module
/// documentation for what a sample does and does not touch.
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
        if !self.shared.enter() {
            return None;
        }
        let out = self.shared.sample();
        self.shared.leave();
        Some(out)
    }
    /// The meta of the first `out.len()` segments, for a map of the segments.
    /// Returns how many were written: min(`out.len()`, segments in the file).
    /// `None` once the store has been dropped.
    pub fn segments(&self, out: &mut [SegmentHealth]) -> Option<usize> {
        if !self.shared.enter() {
            return None;
        }
        let n = self.shared.segments(out);
        self.shared.leave();
        Some(n)
    }
}
