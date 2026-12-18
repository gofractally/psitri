#pragma once
#include <atomic>

namespace sal
{
   /**
    * Whether this process locks mapped database memory into RAM (mlock).
    *
    * OFF by default. While it is off nothing in sal calls mlock or munlock,
    * nothing is logged about RLIMIT_MEMLOCK, and every mlock counter stays 0:
    *
    *  - the control-block files (header.bin, zone.bin, free_list.bin) are
    *    mapped and not locked;
    *  - the pinned cache budget (max_pinned_cache_size_mb) is not capped to
    *    RLIMIT_MEMLOCK;
    *  - a segment of the pinned cache is still marked pinned, which decides
    *    where hot objects are placed and how the segment is compacted, but
    *    its pages are not locked.
    *
    * This is what the Rust port does unless Allocator::set_mlock_pinned turns
    * locking on. Locking was unconditional before; on a machine whose
    * RLIMIT_MEMLOCK is below one 32 MB block (8 MB on a stock Ubuntu account)
    * it could not succeed and every open reported so.
    *
    * Set it before a database is opened. Turning it off later does not unlock
    * what is already locked, and turning it on later does not lock what is
    * already mapped.
    */
   namespace detail
   {
      inline std::atomic<bool> memory_locking_on{false};
   }
   inline bool memory_locking() noexcept
   {
      return detail::memory_locking_on.load(std::memory_order_relaxed);
   }
   inline void set_memory_locking(bool on) noexcept
   {
      detail::memory_locking_on.store(on, std::memory_order_relaxed);
   }
}  // namespace sal
