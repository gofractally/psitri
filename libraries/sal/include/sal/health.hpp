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
      /// Segments the compactor would take now: read-only and in no other state
      /// (segment_meta::may_compact), with freed space at or over the configured
      /// threshold for their kind (compact_pinned_unused_threshold_mb for pinned,
      /// compact_unpinned_unused_threshold_mb for the others).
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
