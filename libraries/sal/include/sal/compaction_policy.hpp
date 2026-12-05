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
      friend bool operator==(const compact_thresholds&, const compact_thresholds&) = default;
   };

   /// The freed-space count of a segment in which nothing is live: everything but its
   /// footer. (The count never reaches segment_size: the footer is never freed.)
   inline constexpr uint64_t wholly_freed_bytes = segment_size - mapped_memory::segment_footer_size;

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
    * threshold of its kind.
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
             freed >= ((flags & meta::pinned) ? thresholds.pinned_bytes
                                              : thresholds.unpinned_bytes);
   }
}  // namespace sal
