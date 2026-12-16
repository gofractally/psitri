#pragma once
// Whether a segment qualifies for compaction now (gofractally/psitri#52).
//
// ONE function decides it: sal::qualifies. The compactor's pass
// (allocator::compact_pinned_segment, compact_unpinned_segment) and the health
// figures' count of compactable segments (allocator::health) both call it, so the
// two cannot disagree, and a change of policy is a change of this function's body.
// The Rust port has the same function with the same cases (sal::compactor::qualifies).
#include <cstdint>

#include <sal/config.hpp>
#include <sal/mapped_memory/segment.hpp>
#include <sal/numbers.hpp>

namespace sal
{
   /// The freed space from which a segment is worth compacting, in bytes, by kind.
   /// Made from the configured thresholds (MiB) by compact_threshold_bytes.
   struct compact_thresholds
   {
      uint64_t unpinned_bytes = 0;
      uint64_t pinned_bytes   = 0;
      /// Not 0 while the store cannot grow: space is then what is short, not write
      /// volume, and a segment qualifies from this much freed space on, whatever its
      /// kind (deadest_min_freed_bytes; allocator::compact_deadest_segments takes the
      /// deadest of them). 0: the store can grow, the thresholds above decide alone.
      uint64_t cannot_grow_bytes = 0;
      friend bool operator==(const compact_thresholds&, const compact_thresholds&) = default;

      /// What the threshold passes go by (compact_pinned_segment,
      /// compact_unpinned_segment): the thresholds of the two kinds alone.
      constexpr compact_thresholds for_threshold_pass() const noexcept
      {
         return {unpinned_bytes, pinned_bytes, 0};
      }
      /// What the pass of a store that cannot grow goes by (compact_deadest_segments):
      /// the cannot-grow clause alone.
      static constexpr compact_thresholds for_deadest_pass() noexcept;
   };

   /// The least freed space from which a segment of a store that cannot grow is worth
   /// moving (64 KiB).
   inline constexpr uint64_t deadest_min_freed_bytes = 64 * 1024;
   constexpr compact_thresholds compact_thresholds::for_deadest_pass() noexcept
   {
      return {~uint64_t(0), ~uint64_t(0), deadest_min_freed_bytes};
   }

   /// The freed-space count of a segment in which nothing is live: everything but its
   /// footer. (The count never reaches segment_size: the footer is never freed.)
   inline constexpr uint64_t wholly_freed_bytes = segment_size - mapped_memory::segment_footer_size;

   /// The gate of a compaction pass: the freed space the segments it moves must hold
   /// between them for the move to give one whole segment back. That is what one
   /// segment holds, the segment less its footer, and not segment_size: N segments
   /// that hold this much freed space have at most N - 1 segments of live data to be
   /// copied, and a segment with nothing live in it holds exactly this much and no
   /// more. (Compared with segment_size, one wholly freed segment never passed the gate
   /// alone: it waited, 32 MiB of the file, until a second segment of its kind
   /// qualified. gofractally/psitri#67)
   inline constexpr uint64_t gives_a_segment_back = wholly_freed_bytes;

   /// A configured threshold (MiB, 0..max_compact_threshold_mb) in bytes of freed
   /// space. The largest value means "only a segment that is wholly freed": it is the
   /// freed count of such a segment, not segment_size, which no count reaches. (A
   /// value above the range, which only a configuration given at open can hold, stays
   /// what it always was: more than any segment frees, so nothing qualifies.)
   constexpr uint64_t compact_threshold_bytes(uint32_t mb) noexcept
   {
      return mb == max_compact_threshold_mb ? wholly_freed_bytes : uint64_t(mb) * MB;
   }

   /**
    * Does segment `seg` qualify for compaction now?
    *
    * @param seg        the segment (not looked at today: for a policy that keeps state
    *                   per segment)
    * @param freed      its freed-space count, bytes (segment_meta)
    * @param flags      its state word (segment_meta::segment_flags)
    * @param now_ms     the store's clock, milliseconds (sal::get_current_time_msec, the
    *                   base of a segment's vage); not looked at today
    * @param thresholds the thresholds in force (allocator::compact_thresholds_now)
    *
    * Today: the state word gives the segment to the compactor (read-only and in no
    * other state; `pinned` is beside the state) and its freed space is at or over the
    * threshold of its kind, or, while the store cannot grow, at or over
    * thresholds.cannot_grow_bytes.
    *
    * (What a pass then does with the segments that qualify is the pass's. A threshold
    * pass moves the n youngest of them when those give back a segment between them,
    * and when they do not, the n deadest if those do (gofractally/psitri#66); the pass
    * of a store that cannot grow moves the deadest of them on the same condition.)
    */
   constexpr bool qualifies(segment_number            seg,
                            uint32_t                  freed,
                            uint32_t                  flags,
                            uint64_t                  now_ms,
                            const compact_thresholds& thresholds) noexcept
   {
      (void)seg;
      (void)now_ms;
      using meta = mapped_memory::segment_meta;
      return meta::may_compact(flags) &&
             (freed >= ((flags & meta::pinned) ? thresholds.pinned_bytes
                                               : thresholds.unpinned_bytes) ||
              (thresholds.cannot_grow_bytes != 0 && freed >= thresholds.cannot_grow_bytes));
   }
}  // namespace sal
