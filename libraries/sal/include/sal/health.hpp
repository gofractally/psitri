#pragma once
// A store's health figures, read passively (gofractally/psibase#2396).
//
// allocator::health() fills a store_health from atomics of the mapped `header`,
// `session_ops.bin` and the control-block header, and from a few atomics the
// allocator object keeps. It reads no segment (neither data nor footer), takes no
// lock, allocates nothing, walks no directory and asks the filesystem nothing. Any
// thread may call it, a session or not, while writers, the compactor and the
// provider run. The figures are loaded one after another with relaxed loads: they
// may disagree with each other by what happened between two loads (a segment
// counted in two states or in none, a total a few operations ahead of another).
//
// The caller keeps the allocator alive for the length of the call.
#include <array>
#include <cstdint>

#include <sal/mapped_memory/session_op_stats.hpp>

namespace sal
{
   /// Which bound the store's limit is.
   enum class health_limit_kind : uint8_t
   {
      none            = 0,  ///< no limit configured and the disk is not the nearer bound
      configured_size = 1,  ///< runtime_config::max_database_size
      disk_space      = 2,  ///< what the filesystem had free when the provider last asked
   };

   /// How the previous read-write owner left the store, as the engine found it before
   /// it opened the store (allocator::set_prior_shutdown). The values of
   /// sal::shutdown_state, and `unknown` when no engine has said.
   enum class health_prior_shutdown : uint8_t
   {
      clean           = 0,
      process_stopped = 1,
      system_stopped  = 2,
      unknown         = 255,
   };

   struct store_health
   {
      // ── the segment file ──────────────────────────────────────────────────────
      /// Bytes of the segment file as mapped (the allocator's own count; no stat).
      uint64_t store_bytes = 0;
      /// The size the store may not exceed, as the provider thread last worked it out
      /// (at open, then at most a quarter second old while the provider runs). With
      /// limit_kind none: the address space reserved at open. 0: not worked out yet.
      uint64_t limit_bytes = 0;
      health_limit_kind limit_kind = health_limit_kind::none;
      /// The last attempt to grow was refused (cleared when growth is possible again).
      bool cannot_grow = false;
      /// The compactor thread's `running` flag.
      bool compactor_running = false;
      health_prior_shutdown prior_shutdown = health_prior_shutdown::unknown;

      // ── segments, by the state word of each segment's meta ────────────────────
      // The five states exclude each other: with nothing in transit their counts add
      // up to segment_count.
      /// Segments in the file: store_bytes / segment size.
      uint32_t segment_count = 0;
      uint32_t segments_free      = 0;  ///< flag free
      uint32_t segments_active    = 0;  ///< flag active: a session writes it
      /// Flag read_only without pending: frozen by its writer, holding data.
      uint32_t segments_read_only = 0;
      /// Flag pending (the word also keeps read_only): emptied by the compactor,
      /// waiting in the recycle queue for readers.
      uint32_t segments_pending = 0;
      uint32_t segments_queued    = 0;  ///< flag queued: prepared, waiting for a session
      /// Flag pinned (beside any state). The mlock bitmap is mutex-guarded and is not
      /// read; this is the flag the provider sets with it.
      uint32_t segments_pinned = 0;
      /// Segments that qualify for compaction now (sal::qualifies): read-only and in no
      /// other state (segment_meta::may_compact), with freed space at or over the
      /// configured threshold for their kind (compact_pinned_unused_threshold_mb for
      /// pinned, compact_unpinned_unused_threshold_mb for the others). A pass moves
      /// segments only when those it would move give back a whole segment between
      /// them: this can stay above 0 while nothing is moved. The freed space is taken
      /// as the compactor takes it: without what its own copies left unused in a
      /// segment it filled (allocator::freed_to_gain; a record of the process that
      /// compacts, so another process's sample of the store counts those bytes too).
      uint32_t segments_compactable = 0;
      /// Sum of freed space over segments that are not free.
      uint64_t reclaimable_bytes = 0;

      // ── readers and sessions ──────────────────────────────────────────────────
      /// Positions of the recycle queue between the oldest position a session holds
      /// locked and the queue's end (its push position). 0: no session holds a
      /// position behind the end.
      uint32_t oldest_reader_lag = 0;
      /// Session numbers in use (of 64), the store's own background sessions included.
      uint32_t sessions = 0;
      /// Emptied segments in the recycle queue (capacity 1024).
      uint32_t recycled_queue_depth = 0;
      /// Zones of control blocks allocated.
      uint32_t control_block_zones = 0;

      // ── the compactor ─────────────────────────────────────────────────────────
      /// When the compactor last reported being alive: milliseconds since the Unix
      /// epoch by the SYSTEM (wall) clock, the clock segment_thread stamps with. 0:
      /// never started.
      int64_t compactor_last_alive_ms = 0;
      /// System clock now minus compactor_last_alive_ms, not below 0. A step of the
      /// wall clock shows here. The compactor reports between segments: while it moves
      /// one large segment the age grows.
      uint64_t compactor_heartbeat_age_ms = 0;

      // ── totals since open (the caller takes differences) ──────────────────────
      /// Bytes synced, summed over the 64 session slots. A slot's count is zeroed at
      /// open only, never when its number is given to a new session, so the sum does
      /// not decrease while the store is open.
      uint64_t bytes_written = 0;
      /// Failed mlock calls of the segment provider.
      uint64_t mlock_failures = 0;
      /// The promotion threshold as the store keeps it (64 bits; all ones minus the
      /// gap that a random number must fall in).
      uint64_t cache_difficulty = 0;
      /// Operations by kind (mapped_memory::session_operation), summed over the 64
      /// rows of session_ops.bin. Zeroed at open only: monotone while open.
      std::array<uint64_t, mapped_memory::session_operation_count> operations{};

      // ── added for gofractally/psitri#52 (appended: the fields above keep their
      //    places) ─────────────────────────────────────────────────────────────────
      /// The size of a segment, bytes (sal::segment_size).
      uint64_t segment_bytes = 0;
      /// The compaction thresholds in force, in BYTES of freed space: what
      /// segments_compactable was counted against and what the compactor's next pass
      /// goes by (allocator::set_compact_thresholds changes them). A configured value
      /// of N MiB is N * 2^20, except the largest (the segment size), which is
      /// sal::wholly_freed_bytes: only a segment with nothing live in it.
      uint64_t compact_unpinned_threshold_bytes = 0;
      uint64_t compact_pinned_threshold_bytes   = 0;
      /// The address space asked of the system for the segment file at this open,
      /// bytes: not max_database_size itself but what the store asks for to be able to
      /// reach it (and to have it raised while open): the filesystem's capacity when
      /// no limit is configured, four times the limit and at least 64 GiB when one is,
      /// at most 32 TiB.
      uint64_t address_space_asked_bytes = 0;
      /// What the system granted: the same, or a half, a quarter, ... of it when it
      /// refused. The segment file cannot grow past it in this open.
      /// (Both are the READ-WRITE owner's: a read-only open reports what the last
      /// owner recorded, 0 for a store whose last owner predates the record.)
      uint64_t address_space_granted_bytes = 0;
      /// Bytes the compactor has copied since open (the copies of what was live in the
      /// segments it compacted, and of what it promoted to the cache). Zeroed at open.
      /// bytes_written counts these bytes too, once they are synced (the compactor
      /// writes through a session of its own, one of the 64 slots summed there).
      uint64_t compactor_bytes_copied = 0;
      /// Syncs of a segment that wrote a sync header (segment::sync; one that finds
      /// nothing new writes none and is not counted), summed over the 64 session rows
      /// of session_ops.bin, the compactor's included. Zeroed at open.
      uint64_t syncs = 0;
      /// Over those syncs: the bytes the header's region took of its segment less the
      /// 64 bytes of the header itself. A sync of a segment that is being written
      /// ends at the next boundary of an OS page (round_up(position + 64, page size)),
      /// so this is the rest of that page; a marker or terminal header of one grain
      /// (128 bytes) adds 64; the sync that closes a finalized segment has its region
      /// reach the segment's end and adds that tail. Measurement only: none of it is
      /// in a segment's freed count because of this counter. Zeroed at open.
      uint64_t sync_padding_bytes = 0;
      /// The operator's limit as configured for this open (runtime_config::
      /// max_database_size, or what set_storage_limits last gave), bytes; 32 TiB
      /// (sal::max_database_size) when none is configured.
      ///
      /// THE STORE IS CAPPED BELOW ITS CONFIGURED SIZE exactly when
      ///    address_space_granted_bytes < address_space_asked_bytes   (the system
      ///        refused the reservation; it was halved), and
      ///    address_space_granted_bytes < max_database_size_bytes     (what was
      ///        granted is less than the limit the operator set).
      /// The first alone is not that: the store asks for four times its limit (so
      /// that the limit can be raised while open), and a half of that still holds it.
      /// The second alone is not that either: with no limit configured the store asks
      /// for the filesystem's capacity, which is below 32 TiB on most machines.
      uint64_t max_database_size_bytes = 0;
   };

   /// One segment of the segment map: its meta as it lies in the header (16 bytes).
   struct segment_health
   {
      uint64_t vage  = 0;  ///< virtual age, milliseconds (the store's own time base)
      uint32_t freed = 0;  ///< bytes freed in the segment
      uint32_t flags = 0;  ///< segment_meta::segment_flags
   };
   static_assert(sizeof(segment_health) == 16);
}  // namespace sal
