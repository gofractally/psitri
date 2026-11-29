#pragma once
#include <ucc/hash/lehmer64.h>
#include <ucc/hash/xxhash.h>
#include <array>
#include <atomic>
#include <bit>
#include <chrono>
#include <cstdint>
#include <filesystem>
#include <optional>
#include <sal/block_allocator.hpp>
#include <sal/storage_full.hpp>
#include <sal/control_block.hpp>
#include <sal/crash_point.hpp>
#include <sal/debug.hpp>
#include <sal/mapping.hpp>
#include <sal/numbers.hpp>
#include <sal/simd_utils.hpp>
#include <span>
#include <thread>
#include <ucc/typed_int.hpp>
namespace sal
{
   /**
    * When address are allocated they are assigned a sequence number
    * which is used to track the order of allocation across threads and
    * facilitate recovery when multiple segments have the same node with
    * the same address. 
    */
   // 48-bit little-endian version, explicitly packed (no padding, no bitfield ambiguity).
   // Groundwork for an MVCC creation-version; currently carries the allocation seq counter.
   struct version_t
   {
      uint8_t bytes[6];
      constexpr version_t(uint64_t v = 0) noexcept
          : bytes{uint8_t(v), uint8_t(v >> 8), uint8_t(v >> 16),
                  uint8_t(v >> 24), uint8_t(v >> 32), uint8_t(v >> 40)}
      {
      }
      constexpr uint64_t get() const noexcept
      {
         return uint64_t(bytes[0]) | (uint64_t(bytes[1]) << 8) | (uint64_t(bytes[2]) << 16) |
                (uint64_t(bytes[3]) << 24) | (uint64_t(bytes[4]) << 32) | (uint64_t(bytes[5]) << 40);
      }
      constexpr operator uint64_t() const noexcept { return get(); }
      constexpr bool operator==(const version_t&) const = default;
   } __attribute__((packed));
   static_assert(sizeof(version_t) == 6);

   class ptr_address_seq
   {
     public:
      ptr_address address;   // the control-block index (the stable identity)
      version_t   sequence;  // 48-bit; alloc seq today, MVCC creation-version later

      constexpr ptr_address_seq() noexcept : address(0), sequence(0) {}
      constexpr ptr_address_seq(ptr_address addr, uint64_t seq) noexcept : address(addr), sequence(seq) {}

      constexpr      operator ptr_address() const { return address; }
      constexpr bool operator==(const ptr_address_seq& other) const = default;
   } __attribute__((packed));
   static_assert(sizeof(ptr_address_seq) == 10, "address(4) + version(6)");

   using alloc_hint = std::span<const ptr_address>;

   namespace detail
   {
      static constexpr uint32_t ptrs_per_zone       = 1 << 22;  // 4 million
      static constexpr uint32_t zone_size_bytes     = ptrs_per_zone * sizeof(control_block);  // 32
      static constexpr uint32_t max_allocated_zones = (1ull << 32) / ptrs_per_zone;
      using zone_number = ucc::typed_int<uint16_t, struct zone_number_tag>;

      struct zone_free_list
      {
         std::array<std::atomic<uint64_t>, ptrs_per_zone / 64> free_ptrs;
      };
      struct ptr_alloc_header
      {
         /// zone number with most free ptrs
         std::atomic<uint16_t> min_alloc_zone;

         /// total allocations in this zone
         std::atomic<uint32_t> alloc_seq;
         std::atomic<uint64_t> total_allocations;

         /// @return the sequence number of the allocation
         uint32_t inc_alloc_count(ptr_address ptr)
         {
            total_allocations.fetch_add(1, std::memory_order_relaxed);
            const auto zone       = *ptr / ptrs_per_zone;
            auto       prior_used = zone_alloc_count[zone].fetch_add(1, std::memory_order_relaxed);

            /**
             * When adding to a zone we might no longer be the valid "min zone", 
             * so if we are considered the "min zone" we may need to update the min
             * zone to the lowest zone. We don't know what the true lowest is, but
             * we can quickly calculate the average per zone, so if our zone is above
             * average then we know, with certainty, that we are no longer the min zone.
             */
            auto min_zone = min_alloc_zone.load(std::memory_order_relaxed);
            if (min_zone == zone and prior_used >= average_allocations())
               update_min_zone();

            return alloc_seq.fetch_add(1, std::memory_order_relaxed);
         }
         void update_min_zone()
         {
            uint32_t min_zone  = 0;
            uint32_t min_count = zone_alloc_count[0].load(std::memory_order_relaxed);
            uint32_t num_zones = allocated_zones.load(std::memory_order_relaxed);
            for (uint32_t i = 1; i < num_zones; ++i)
            {
               auto zmin = zone_alloc_count[i].load(std::memory_order_relaxed);
               if (zmin < min_count)
               {
                  min_zone  = i;
                  min_count = zmin;
               }
            }
            //            SAL_WARN("min_zone: {} min_count: {}", min_zone, min_count);
            min_alloc_zone.store(min_zone, std::memory_order_release);
         }

         void dec_alloc_count(ptr_address ptr)
         {
            const auto zone  = *ptr / ptrs_per_zone;
            auto       prior = zone_alloc_count[zone].fetch_sub(1, std::memory_order_relaxed);

            /**
             * When removing from a zone we might become the new "min zone", or at least
             * be lower than what is considered the current "min zone" which may be anywhere
             * between the abs min and the average. 
             */
            auto maz      = min_alloc_zone.load(std::memory_order_acquire);
            auto maz_used = zone_alloc_count[maz].load(std::memory_order_relaxed);

            if (prior - 1 < maz_used)
            {
               //              SAL_INFO("min_zone: {} prior: {} maz_used: {}", zone, prior, maz_used);
               min_alloc_zone.store(zone, std::memory_order_release);
            }

            total_allocations.fetch_sub(1, std::memory_order_relaxed);
         }
         uint32_t average_allocations() const
         {
            return total_allocations.load(std::memory_order_relaxed) /
                   allocated_zones.load(std::memory_order_relaxed);
         }

         /// the number of zones allocated
         std::atomic<uint32_t> allocated_zones;

         /// Per-process control-block mlock diagnostics, published on open/growth.
         std::atomic<uint64_t> control_block_header_mlock_pinned;
         std::atomic<uint64_t> control_block_zone_mlock_success_regions;
         std::atomic<uint64_t> control_block_zone_mlock_failed_regions;
         std::atomic<uint64_t> control_block_zone_mlock_skipped_regions;
         std::atomic<uint64_t> control_block_zone_mlock_success_bytes;
         std::atomic<uint64_t> control_block_zone_mlock_failed_bytes;
         std::atomic<uint64_t> control_block_zone_mlock_skipped_bytes;
         std::atomic<uint64_t> control_block_freelist_mlock_success_regions;
         std::atomic<uint64_t> control_block_freelist_mlock_failed_regions;
         std::atomic<uint64_t> control_block_freelist_mlock_skipped_regions;
         std::atomic<uint64_t> control_block_freelist_mlock_success_bytes;
         std::atomic<uint64_t> control_block_freelist_mlock_failed_bytes;
         std::atomic<uint64_t> control_block_freelist_mlock_skipped_bytes;

         /// for each zone, the number of allocated pointers in the zone, max 1024 zones
         /// for 4 billion pointers (2^32)
         std::array<std::atomic<uint32_t>, (1ull << 32) / ptrs_per_zone> zone_alloc_count;
      };
      // The header and the free maps of the control-block files (`ptrs`, `iref` and
      // their `free_list.bin`) have no stamp of their own: see the pinned layout in
      // mapped_memory/allocator_state.hpp.
      static_assert(sizeof(ptr_alloc_header) == 4224 && sizeof(zone_free_list) == 524288,
                    "the layout of a mapped file changed: raise "
                    "allocator_state::layout_version (allocator_state.hpp)");
   }  // namespace detail

   struct allocation
   {
      ptr_address_seq addr_seq;
      control_block*  ptr;
   };

   /**
    * What a zoned slot file (control blocks, share counters) remembers about a zone it
    * could not add because the filesystem had no room. Such a refusal is no reason to
    * fail an allocation while the zones there are have free slots: the allocator goes on
    * using them, asks again at most every tenth of a second, and says "full" only when
    * no slot is left.
    */
   struct zone_growth_gate
   {
      std::atomic<int>     refused{0};   // errno of the refusal, 0 when the last try worked
      std::atomic<int64_t> retry_at{0};  // steady_clock ticks: not before this
      static int64_t now() noexcept
      {
         return std::chrono::steady_clock::now().time_since_epoch().count();
      }
      bool may_try() const noexcept
      {
         return refused.load(std::memory_order_relaxed) == 0 ||
                now() >= retry_at.load(std::memory_order_relaxed);
      }
      void was_refused(int err) noexcept
      {
         retry_at.store(now() + std::chrono::steady_clock::duration(
                                    std::chrono::milliseconds(100))
                                    .count(),
                        std::memory_order_relaxed);
         refused.store(err, std::memory_order_release);
      }
      void worked() noexcept { refused.store(0, std::memory_order_release); }
      static bool is_full(int err) noexcept
      {
         return err == ENOSPC || err == EDQUOT || err == EFBIG;
      }
   };

   /**
    * This allocator is used to manage the storage of shared pointers to
    * objects in shared memory. Traditionally there are two places where
    * std::control_block's state (its control block) is stored, with the object
    * it points to (eg. make_shared) or as its own heap allocation as in
    * (std::control_block<T>(new T)).
    * 
    * When building data structures, (e.g a Copy on Write (COW) Trie), each node needs to
    * store up to 257 shared pointers. Each COW requires copying these shared pointers,
    * which means accessing 257 locations in memory just to increment a reference count.
    * 
    * Ideally we would only need to access 32 cachelines to update 256 reference counts,
    * but with traditional allocation strategies we usually have to load 256 cachelines.
    * 
    * This allocator uses a memory mapped file to store the shared pointers tightly packed
    * and provides a 32 bit ptr_address to each shared pointer. Furthermore, the allocator
    * gives the caller the power to provide hints about cachelines it would prefer to use.
    * 
    * In this way data structures such as COW tries can build nodes that easily compress
    * the number of bytes needed to store pointers while also minimizing cache misses when
    * retaining/releasing/visiting all children.
    * 
    * The allocator grows in blocks (zones) of 32 mb, of 4 million control_blocks, and will utilize 
    * the allocation zone until it is 50% full, at which point it will allocate a new zone. 
    * From this point on, the allocator will switch zones whenever a zone becomes the least
    * filled or when it goes above the average filled zone. 
    * 
    * Data is stored in 3 files, a header file contains meta information that helps identify
    * the lest filled, a bitmap file that tracks which pointers are free, and a data file
    * that contains the shared pointers.
    * 
    * Given the contiguous nature of the memory mapping, a pointer's address is a direct
    * offset into the datafile and the bitmap file which makes alloc/free/get operations
    * very fast.
    */
   class control_block_alloc
   {
     public:
      struct mlock_stats
      {
         bool                         header_pinned = false;
         block_allocator::mlock_stats zones;
         block_allocator::mlock_stats free_list;
      };

      /**
       *  @param dir the directory to store the page table and pages
       */
      control_block_alloc(const std::filesystem::path& dir,
                          access_mode                  mode = access_mode::read_write);
      ~control_block_alloc();

      mlock_stats get_mlock_stats() const noexcept
      {
         return {_header->pinned(), _zone_allocator->get_mlock_stats(),
                 _zone_free_list->get_mlock_stats()};
      }

      /**
       *  @throw std::runtime_error if no ptrs are available
       *  @return an the address of the allocated control_block and a pointer to the control_block 
       * @brief this will attempt to allocate on one of the least filled cachelines
       * within the current zone. 
       */
      allocation alloc()
      {
         // each thread will look to a different cacheline in the zone minimizing contention
         static std::atomic<uint64_t>     seed(0);
         static thread_local lehmer64_rng rnd(seed.fetch_add(1, std::memory_order_relaxed));
         int                              attempts     = 0;
         int                              empty_scans  = 0;
         int                              cas_failures = 0;
         do
         {
            // if average allocations is > 50% then we need to add a new zone. A zone the
            // filesystem has no room for is not asked for again at every allocation, and
            // is no failure while there are free slots (zone_growth_gate).
            if (_header_ptr->average_allocations() > detail::ptrs_per_zone / 2) [[unlikely]]
            {
               if (_growth.may_try())
                  ensure_capacity(num_allocated_zones() + 1);
               else if (free_slots() == 0)
                  throw_out_of_slots();
            }

            auto  min_zone       = _header_ptr->min_alloc_zone.load(std::memory_order_relaxed);
            auto* zone_free_base = _free_list_base + ((detail::ptrs_per_zone / 64) * min_zone);

            /// pick 1 64 byte cacheline ( 8 uint64_t ) to scan free bits from
            static constexpr uint32_t n64_per_zone = detail::ptrs_per_zone / 64;
            uint64_t                  start_index  = rnd.next() % n64_per_zone;
            start_index &= ~7ull;  // round down to nearest multiple of 8

            // Load 8 uint64_t (64 bytes = 512 free-list bits) from the zone.
            //
            // Fast path: cast to uint8_t* and use SIMD popcount to find the
            // byte with the most free slots. This is a speculative heuristic —
            // the actual allocation always goes through an atomic CAS in
            // try_alloc(), so a torn/stale read only causes a harmless retry.
            //
            // Safe path: load each uint64_t atomically, then scan the local
            // copy. Required under ThreadSanitizer to avoid UB reports, and
            // available via SAL_STRICT_ATOMICS for paranoid builds.
#if defined(SAL_STRICT_ATOMICS) || defined(__SANITIZE_THREAD__) || \
    (defined(__has_feature) && __has_feature(thread_sanitizer))
            alignas(128) uint64_t free_bits[8];
            for (int i = 0; i < 8; ++i)
               free_bits[i] = zone_free_base[start_index + i].load(std::memory_order_relaxed);
            uint8_t* free_bytes = reinterpret_cast<uint8_t*>(free_bits);
#else
            uint8_t* free_bytes = reinterpret_cast<uint8_t*>(zone_free_base + start_index);
#endif

            // get an index of the byte with the most set (free) bits
            int most_free_byte = max_pop_cnt8_index64(free_bytes);

            if (free_bytes[most_free_byte] == 0) [[unlikely]]
            {
               ++empty_scans;

               if (++attempts >= 1000 && (attempts % 1000) == 0) [[unlikely]]
               {
                  // Exponential backoff: yield after 1K attempts, then
                  // progressively longer sleeps.
                  if (attempts < 10000)
                     std::this_thread::yield();
                  else
                     std::this_thread::sleep_for(std::chrono::microseconds(
                         std::min(attempts / 100, 10000)));  // cap at 10ms
               }

               if (attempts == 10000 || attempts == 100000 || attempts == 1000000) [[unlikely]]
               {
                  auto total  = _header_ptr->total_allocations.load(std::memory_order_relaxed);
                  auto zones  = _header_ptr->allocated_zones.load(std::memory_order_relaxed);
                  auto avg    = _header_ptr->average_allocations();
                  auto mz     = _header_ptr->min_alloc_zone.load(std::memory_order_relaxed);
                  auto mz_cnt = _header_ptr->zone_alloc_count[mz].load(std::memory_order_relaxed);
                  SAL_WARN("alloc spinning: {} attempts ({} empty scans, {} CAS fails)  "
                           "total_alloc={}  zones={}  avg/zone={}  min_zone={} (count={})  "
                           "capacity={}  utilization={:.1f}%",
                           attempts, empty_scans, cas_failures,
                           total, zones, avg, mz, mz_cnt,
                           uint64_t(zones) * detail::ptrs_per_zone,
                           100.0 * total / (uint64_t(zones) * detail::ptrs_per_zone));
               }

               if (attempts >= 1024 * 1024)
               {
                  auto total = _header_ptr->total_allocations.load(std::memory_order_relaxed);
                  auto zones = _header_ptr->allocated_zones.load(std::memory_order_relaxed);
                  SAL_ERROR("FATAL: failed to allocate control block after 1M attempts. "
                            "total_alloc={}  zones={}  capacity={}",
                            total, zones, uint64_t(zones) * detail::ptrs_per_zone);
                  throw std::runtime_error("failed to allocate control block after 1M attempts");
               }
               continue;
            }

            auto optalloc = try_alloc(ptr_address(min_zone * detail::ptrs_per_zone +
                                                  start_index * 64 + most_free_byte * 8));
            if (not optalloc) [[unlikely]]
            {
               ++cas_failures;
               if (cas_failures >= 1000 && (cas_failures % 1000) == 0)
                  std::this_thread::yield();
               continue;
            }

            return *optalloc;
         } while (_header_ptr->total_allocations.load(std::memory_order_acquire) < (1ull << 32));
         [[likely]] throw std::runtime_error("failed to allocate");
      }

      /**
       * @brief first attempt to allocate with one of the hints, and if that fails,
       * then allocate on one of the least filled cachelines
       * within the current zone to reduce the likelihood of using a spot a future
       * alloc may want via a hint. 
       */
      allocation alloc(const alloc_hint& hint)
      {
         if (auto alloc = try_alloc(hint))
            return *alloc;
         //         if (hint.size() > 0)
         //         {
         //            SAL_ERROR("unable to allocate even with {} hints:", hint.size());
         //         }
         return alloc();
      }

      std::optional<allocation> try_alloc(ptr_address addr)
      {
         // Reserved sentinels (null/tombstone/…) are not real addresses; do not
         // resolve one to a cacheline (it would index far out of bounds).
         if (is_reserved_ptr_address(addr)) [[unlikely]]
            return std::nullopt;
         // round down to the nearest 16 element boundary
         uint32_t cl      = *addr & ~uint32_t(0x0f);
         uint32_t flblock = cl / 64;

         // the cacheline falls into these 64 bytes.
         std::atomic<uint64_t>& free_list = _free_list_base[flblock];

         // in a 128 byte cacheline, there are 16 8 byte ptrs ( aka 64 items)
         // cl has already been rounded down, so if we %64 we will get 0,
         // 16, 32, or 48, which is exaclty how many bytes we need to shift
         // the mask that identifies potential spots on same cacheline as hint
         const uint32_t base_offset    = cl % 64;
         uint64_t       base_clinebits = 0xffffull << base_offset;

         // now get the intersection of the mask and actual free bits to see if
         // we have anything.
         uint64_t flist            = free_list.load();
         uint64_t masked_free_bits = flist & base_clinebits;

         int cas_spins = 0;
         while (masked_free_bits)
         {
            // while there are free bits in the cacheline of the hint
            int  index = std::countr_zero(masked_free_bits);
            auto bit   = uint64_t(1ull) << index;
            if (not free_list.compare_exchange_strong(flist, flist ^ bit,
                                                      std::memory_order_acquire)) [[unlikely]]
            {
               masked_free_bits = flist & base_clinebits;
               if (++cas_spins > 100)
               {
                  // Heavy contention on this cacheline — bail out and let
                  // the outer loop pick a different one.
                  return std::nullopt;
               }
               continue;
            }
            ptr_address    ptr(flblock * 64 + index);
            SAL_CRASH_POINT("cb:bit_claimed");
            control_block& p = _ptr_base[*ptr];
            return allocation{{ptr, _header_ptr->inc_alloc_count(ptr)}, &p};
         }
         return std::nullopt;
      }

      /**
       * This will attempt to allocate in one of the cachelines provided by the hint.
       */
      std::optional<allocation> try_alloc(const alloc_hint& hint)
      {
         const uint32_t n = uint32_t(hint.size());
         if (n == 0)
            return std::nullopt;
         // Parking-lot scan: start at a ROTATING offset and wrap, instead of always
         // from index 0. If every alloc started at the front, the first branch's CB
         // cacheline packs full first and later allocs scan past a run of full front
         // cachelines (long average traversal). Rotating the start spreads the fills
         // evenly across the hint's cachelines, so most allocs hit a non-full one
         // immediately — same CB-cacheline clustering, far shorter average search.
         static thread_local uint32_t s_rot = 0;
         uint32_t                     idx = s_rot++ % n;  // per-thread rotating start
         for (uint32_t k = 0; k < n; ++k)
         {
            const ptr_address addr = hint[idx];
            if (++idx == n) idx = 0;             // wrap
            if (is_reserved_ptr_address(addr))   // null / tombstone / sentinel — not a hint
               continue;
            if (auto alloc = try_alloc(addr))
               return alloc;
         }
         return std::nullopt;
      }

      /// @pre address is a valid pointer address
      void free(ptr_address address) noexcept
      {
         assert((*address / detail::ptrs_per_zone) <
                _header_ptr->allocated_zones.load(std::memory_order_relaxed));
         assert(_ptr_base[*address].ref() == 0);

         release_address(address);
         SAL_CRASH_POINT("cb:bit_released");
         _header_ptr->dec_alloc_count(address);
      }

      /// @pre address is a valid pointer address returned from alloc()
      control_block& get(ptr_address address) noexcept
      {
         assert(address != null_ptr_address);
         assert((*address / detail::ptrs_per_zone) <
                _header_ptr->allocated_zones.load(std::memory_order_relaxed));

         return _ptr_base[*address];
      }

      /// @brief Try to get a pointer, returning nullptr if the address is invalid or freed
      /// @param address The address to look up
      /// @return A pointer to the control_block if it exists and is allocated, nullptr otherwise
      control_block* try_get(ptr_address address) noexcept
      {
         if ((*address / detail::ptrs_per_zone) >=
             _header_ptr->allocated_zones.load(std::memory_order_relaxed))
            return nullptr;

         if (is_free(address))
            return nullptr;

         auto& ptr = _ptr_base[*address];
         if (ptr.load(std::memory_order_relaxed).cacheline_offset ==
             control_block::max_cacheline_offset)
            return nullptr;

         return &ptr;
      }

      /**
       * @brief Get a control_block by address, allocating it if it doesn't exist
       * 
       * This method is used in recovery scenarios where we need to ensure a pointer
       * exists at a specific address. If the pointer already exists, it returns a
       * reference to the existing pointer. If it doesn't exist, it allocates a new
       * pointer at that address.
       * 
       * @param address The address to retrieve or allocate at
       * @return A reference to the control_block at the specified address
       * @throws std::runtime_error if allocation fails
       */
      control_block& get_or_alloc(ptr_address address)
      {
         assert(address != null_ptr_address);
         SAL_INFO("get_or_alloc: {}", address);
         if (auto ptr = try_get(address))
            return *ptr;

         ensure_capacity(*address / detail::ptrs_per_zone + 1);

         if (not claim_address(address)) [[unlikely]]
            throw std::runtime_error("failed to allocate");
         return _ptr_base[*address];
      }

      /**
       * This API is utilized to rebuild the allocator in the event of a 
       * a crash that corrupted the state.
       * @group recovery_api
       */
      /// @{
      // set all meta nodes to empty state
      void clear_all();
      /// Recovery: the sequence the next allocation gets (see recovery_location_index).
      void set_next_alloc_sequence(uint32_t next) noexcept
      {
         _header_ptr->alloc_seq.store(next, std::memory_order_relaxed);
      }

      // Flush control blocks, free list, and header. They are deliberately not
      // flushed on the commit path; recovery rebuilds them after an unclean stop.
      void sync(sync_type type) noexcept;

      // release all refs, if prior was <= 1 move to free list
      void release_unreachable();

      // set all refs > 1 to 1, leave 0 alone
      void reset_all_refs();

      /// @brief Returns the total number of used pointers across all regions
      /// @return The sum of all region use counts
      uint64_t used() const
      {
         return _header_ptr->total_allocations.load(std::memory_order_relaxed);
      }

      void clear_active_bits(ptr_address start, uint32_t num)
      {
         auto end = std::min<uint64_t>(*start + num, detail::ptrs_per_zone * num_allocated_zones());
         for (auto i = start; i < end; ++i)
            get(i).clear_pending_cache();
      }

      uint32_t num_allocated_zones() const
      {
         return _header_ptr->allocated_zones.load(std::memory_order_relaxed);
      }

      /// Slots not in use in the zones there are.
      uint64_t free_slots() const noexcept
      {
         const uint64_t capacity = uint64_t(num_allocated_zones()) * detail::ptrs_per_zone;
         const uint64_t used = _header_ptr->total_allocations.load(std::memory_order_relaxed) +
                               _testing_slots_withheld.load(std::memory_order_relaxed);
         return capacity > used ? capacity - used : 0;
      }
      /// [testing] Count `slots` more as in use when asked how many are free (a zone
      /// holds millions: a test cannot fill one to see what a full one does).
      void testing_withhold_slots(uint64_t slots) noexcept
      {
         _testing_slots_withheld.store(slots, std::memory_order_relaxed);
      }
      /// Add a zone now if the files can grow. False when they cannot (growth_refused_error
      /// says why, 0 meaning they are at their largest).
      bool try_add_zone()
      {
         const auto before = num_allocated_zones();
         if (before < detail::max_allocated_zones)
            ensure_capacity(before + 1);
         return num_allocated_zones() > before;
      }
      int growth_refused_error() const noexcept
      {
         return _growth.refused.load(std::memory_order_relaxed);
      }
      /// [testing] The next `count` attempts to add a zone are refused with `error`.
      void testing_fail_zone_growth(uint32_t count, int error)
      {
         _zone_allocator->testing_fail_reservations(count, error);
         _growth.retry_at.store(0, std::memory_order_relaxed);
      }

      /// the maximum address that could be allocated without
      /// resizing the file.
      uint32_t current_max_address_count() const
      {
         return detail::ptrs_per_zone * num_allocated_zones();
      }

      /// DEBUG: Call visitor(ptr_address, uint32_t ref) for each non-free slot
      template <typename Visitor>
      void for_each_allocated(Visitor&& visitor) const
      {
         auto nz = num_allocated_zones();
         for (uint32_t z = 0; z < nz; ++z)
         {
            uint32_t zone_base = z * detail::ptrs_per_zone;
            for (uint32_t i = 0; i < detail::ptrs_per_zone / 64; ++i)
            {
               uint64_t free_bits =
                   _free_list_base[zone_base / 64 + i].load(std::memory_order_relaxed);
               for (uint32_t bit = 0; bit < 64; ++bit)
               {
                  if (free_bits & (1ULL << bit))
                     continue;
                  ptr_address addr(zone_base + i * 64 + bit);
                  auto&       cb  = _ptr_base[*addr];
                  auto        ref = cb.ref();
                  visitor(addr, ref);
               }
            }
         }
      }

      /// DEBUG: Call visitor(ptr_address, control_block_data) for each non-free slot.
      template <typename Visitor>
      void for_each_allocated_control_block(Visitor&& visitor) const
      {
         auto nz = num_allocated_zones();
         for (uint32_t z = 0; z < nz; ++z)
         {
            uint32_t zone_base = z * detail::ptrs_per_zone;
            for (uint32_t i = 0; i < detail::ptrs_per_zone / 64; ++i)
            {
               uint64_t free_bits =
                   _free_list_base[zone_base / 64 + i].load(std::memory_order_relaxed);
               for (uint32_t bit = 0; bit < 64; ++bit)
               {
                  if (free_bits & (1ULL << bit))
                     continue;
                  ptr_address addr(zone_base + i * 64 + bit);
                  auto&       cb  = _ptr_base[*addr];
                  visitor(addr, cb.load(std::memory_order_relaxed));
               }
            }
         }
      }

     private:
      void        publish_mlock_stats() noexcept;
      void        ensure_capacity(uint32_t req_zones);
      inline bool claim_address(ptr_address address)
      {
         assert(is_free(address));
         //    SAL_WARN("claim_address: {}", address);
         assert((*address / detail::ptrs_per_zone) <
                _header_ptr->allocated_zones.load(std::memory_order_relaxed));

         auto& flb     = _free_list_base[*address / 64];
         auto  bit     = (1ull << (*address % 64));
         auto  current = flb.load(std::memory_order_relaxed);
         do
         {
            if (not(current & bit))
               return false;
         } while (not flb.compare_exchange_weak(current, current ^ bit, std::memory_order_acquire));

         return true;
      }

      bool is_free(ptr_address address)
      {
         return (_free_list_base[*address / 64].load(std::memory_order_relaxed) &
                 (1ull << (*address % 64)));
      }
      void release_address(ptr_address address)
      {
         //         SAL_WARN("release_address: {}", address);
         assert((*address / detail::ptrs_per_zone) <
                _header_ptr->allocated_zones.load(std::memory_order_relaxed));

         // fetch_or, not fetch_add: adding a bit that is already set carries into the
         // neighbouring address's bit and frees or claims a slot that is not ours.
         const uint64_t bit   = 1ull << (*address % 64);
         const uint64_t prior =
             _free_list_base[*address / 64].fetch_or(bit, std::memory_order_release);
         if (prior & bit) [[unlikely]]
            sal_double_free_abort(*address);
      }
      /**
       * used for allocating blocks of pages 16 MB at a time,
       * and then subdividing them into page objects and issuing
       * them as needed.
       */
      std::unique_ptr<block_allocator> _zone_allocator;
      std::unique_ptr<block_allocator> _zone_free_list;
      std::unique_ptr<mapping>         _header;
      std::filesystem::path            _dir;
      detail::ptr_alloc_header*        _header_ptr;
      control_block*                   _ptr_base       = nullptr;
      std::atomic<uint64_t>*           _free_list_base = nullptr;
      std::mutex                       _grow_mutex;
      zone_growth_gate                 _growth;
      std::atomic<uint64_t>            _testing_slots_withheld{0};
      [[noreturn]] void                throw_out_of_slots() const;
   };
}  // namespace sal
