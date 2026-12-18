#include <fstream>
#include <sys/mman.h>
#include <algorithm>
#include <array>
#include <cassert>
#include <cstring>
#include <filesystem>
#include <unordered_set>
#include <vector>
#include <sal/alloc_header.hpp>
#include <sal/memory_locking.hpp>
#include <sal/allocator.hpp>
#include <sys/stat.h>
#include <sal/allocator_impl.hpp>
#include <sal/debug.hpp>
#include <sys/statvfs.h>
#include <sal/seg_alloc_dump.hpp>
#include <sal/smart_ptr.hpp>

namespace sal
{
   static constexpr uint64_t types_file_magic = 0x73616c2d74797065ull;  // "sal-type"

   class recovery_visit_set
   {
     public:
      explicit recovery_visit_set(uint64_t address_count) : _bits((address_count + 63) / 64) {}

      bool first_visit(ptr_address addr) noexcept
      {
         uint64_t index = *addr;
         uint64_t word  = index >> 6;
         if (word >= _bits.size())
            return false;

         uint64_t mask  = uint64_t(1) << (index & 63);
         bool     first = (_bits[word] & mask) == 0;
         _bits[word] |= mask;
         return first;
      }

     private:
      std::vector<uint64_t> _bits;
   };

   class recovery_location_index
   {
     public:
      explicit recovery_location_index(uint64_t address_count)
          : _seen((address_count + 63) / 64),
            _whole((address_count + 63) / 64),
            _sequence(address_count),
            _location(address_count)
      {
      }

      /**
       * Whether the copy of `addr` at `new_loc` is the one the control block should
       * point at, given the copies seen so far. Segments are offered newest first, and
       * the objects of a segment in the order they were written.
       *
       * A newer sequence wins: the address was freed and allocated again. Copies of
       * ONE sequence are the same object at different times (a writer's copy-on-write,
       * the compactor's move), and the one written last wins: the one in the newer
       * segment, or further on in the same segment.
       *
       * Except when it is not whole. A copy's header is written before its content,
       * and a process that died in between left, where the allocation position had
       * already been advanced over it (the compactor and copy_on_write did that; they
       * no longer do, see segment::reserve), a header with the object's address and
       * sequence in front of bytes that are not the object. Such a store still exists
       * wherever an older build was killed. So where two copies of one sequence
       * compete, the later one is taken only if `whole(location)` accepts it, and the
       * earlier one is taken instead when it does not. A copy with no rival is not
       * asked about: there is nothing to fall back to, and the verification of the
       * walk says what it has to say about it.
       */
      template <typename Whole>
      bool should_store(ptr_address addr, uint64_t sequence, location new_loc,
                        Whole&& whole) noexcept
      {
         if (!_any_sequence || sequence_newer(sequence, _newest_sequence))
         {
            _any_sequence    = true;
            _newest_sequence = sequence;
         }
         uint64_t index = *addr;
         uint64_t word  = index >> 6;
         if (word >= _seen.size())
            return false;

         uint64_t mask = uint64_t(1) << (index & 63);
         if ((_seen[word] & mask) == 0)
         {
            _seen[word] |= mask;
            _sequence[index] = sequence;
            _location[index] = new_loc;
            return true;
         }

         uint64_t current_sequence = _sequence[index];
         if (sequence_newer(sequence, current_sequence))
         {
            _sequence[index] = sequence;
            _location[index] = new_loc;
            _whole[word] &= ~mask;  // (what was known was about another copy)
            return true;
         }

         if (sequence != current_sequence)
            return false;

         const auto current_loc = _location[index];
         if (new_loc.segment() == current_loc.segment())
         {
            // Written after the one held, in the same segment: it replaces it if it is
            // whole.
            if (new_loc.segment_offset() <= current_loc.segment_offset())
               return false;
            if (!whole(new_loc))
            {
               ++_passed_over;
               return false;
            }
            _location[index] = new_loc;
            _whole[word] |= mask;
            return true;
         }

         // An older segment's copy: the one held was written after it, and stays unless
         // it is not whole and this one is.
         if (_whole[word] & mask)
            return false;
         if (whole(current_loc))
         {
            _whole[word] |= mask;
            return false;
         }
         if (!whole(new_loc))
            return false;
         _location[index] = new_loc;
         _whole[word] |= mask;
         ++_passed_over;
         return true;
      }

      /// Copies that were written last of their sequence and were not whole: the copy
      /// before them was taken instead.
      uint64_t passed_over() const noexcept { return _passed_over; }

      /// The sequence the allocator must continue from: one past the newest on disk, so
      /// that an object allocated after this recovery is newer than every copy a later
      /// recovery can find. (Restarting at 0 made the next recovery prefer a dead object
      /// over the live one that had reused its address.)
      ///
      /// The sequence is 32 bits compared in a signed window, so this ordering holds only
      /// between copies fewer than 2^31 allocations apart: a dead copy of an address that
      /// has sat uncompacted and unreused for 2^31 allocations would be taken for the newer
      /// one. Widening the field changes the object header.
      uint32_t next_sequence() const noexcept
      {
         return _any_sequence ? uint32_t(_newest_sequence) + 1 : 0;
      }

     private:
      static bool sequence_newer(uint64_t candidate, uint64_t current) noexcept
      {
         // The field holds the 32-bit allocation seq today (wraps at 2^32); compare with a
         // 32-bit signed-difference window. (When this becomes a monotonic 48-bit MVCC
         // version it won't wrap and this can drop to a plain >.)
         return candidate != current &&
                static_cast<int32_t>(uint32_t(candidate) - uint32_t(current)) > 0;
      }

      std::vector<uint64_t> _seen;
      std::vector<uint64_t> _whole;  ///< the copy held was asked about and is whole
      uint64_t              _passed_over = 0;
      std::vector<uint64_t> _sequence;
      std::vector<location> _location;
      uint64_t              _newest_sequence = 0;
      bool                  _any_sequence    = false;
   };

   static constexpr std::size_t passive_relocation_release_capacity = 1024;

   static void release_pending_relocation_refs(
       allocator_session& ses, const pending_release_list& pending_releases) noexcept
   {
      for (auto adr : pending_releases)
         ses.release(adr);
   }

   // MVCC removed: recovered_custom_cb_latest_version (used only by the old version-CB
   // reconstruction) is gone.

   /// Set to true to enable compactor timing and unpinned-segment diagnostics.
   /// When false, all instrumentation is compiled out by the optimizer.
#if PSITRI_DEEP_INVARIANTS
   static constexpr bool debug_compactor = true;
#else
   static constexpr bool debug_compactor = false;
#endif

   /**
       * These methods assign a unique number to each instance of allocator so
       * that the thread-local allocator_session can be associated with a specific
       * allocator instance.
       *  
       * @group allocator_index Allocator Index Methods
       */
   ///@{
   static std::atomic<uint64_t>& get_allocator_index()
   {
      static std::atomic<uint64_t> ai = 0;
      return ai;
   }
   static uint32_t alloc_allocator_index()
   {
      uint64_t prev = get_allocator_index().load();
      while (prev != ~0ull)
      {
         uint64_t idx = __builtin_ctzll(~prev);
         if (get_allocator_index().compare_exchange_weak(prev, prev | (1ull << idx)))
            return idx;
      }
      SAL_ERROR("too many sal::allocator instances, limit is 64");
      abort();
      return 64;
   }
   static void free_allocator_index(uint32_t idx)
   {
      uint64_t prev = get_allocator_index().load();
      assert(prev & (1ull << idx));
      (void)prev;  // release warning suppression
      get_allocator_index().fetch_sub(1ull << idx);
   }

   ///@}
   /** 
    * Insert a new element into a sorted array of pairs, maintaining sort order.
    * Uses binary search to find insertion point and rotation for efficient insertion.
    * 
    * @tparam N Size of the array
    * @tparam T Type of the first element in pair (what is listed)
    * @param arr The array to insert into
    * @param current_size Current number of elements in the array
    * @param new_value Pair to be inserted
    * @return true if the value was inserted, false if it is not among the N largest
    *         (of two with one value the one given first is kept)
    */
   template <size_t N, typename T>
   bool insert_sorted_pair(std::array<std::pair<T, int64_t>, N>& arr,
                           size_t&                               current_size,
                           std::pair<T, int64_t>                 new_value)
   {
      // Check if this value should be included
      if (current_size < N ||
          new_value.second > arr[std::min<size_t>(N - 1, current_size - 1)].second)
      {
         // Determine the range to search within
         auto begin = arr.begin();
         auto end   = arr.begin() + std::min(N, static_cast<size_t>(current_size));

         // Find insertion position using binary search (for descending order of the
         // pairs' second: an age, or a count of freed bytes)
         auto insertion_point =
             std::upper_bound(begin, end, new_value,
                              [](const auto& a, const auto& b) { return a.second > b.second; });

         // If we're at capacity, rotate out the lowest element
         if (current_size >= N)
         {
            std::rotate(insertion_point, arr.end() - 1, arr.end());
         }
         else
         {
            // We're still adding new elements
            std::rotate(insertion_point, arr.begin() + current_size,
                        arr.begin() + current_size + 1);
            current_size++;
         }

         // Set the value at the insertion point
         *insertion_point = new_value;
         return true;
      }
      return false;
   }

   namespace
   {
      /// A segment in a list of a threshold pass: its number and its freed space as the
      /// scan read it.
      struct qualifying_segment
      {
         segment_number seg;
         uint32_t       freed = 0;
      };

      /// The two lists of a threshold pass (compact_pinned_segment, N = 16;
      /// compact_unpinned_segment, N = 8) over the segments of one kind that qualify, and
      /// which of the two is moved (gofractally/psitri#66):
      ///
      ///  - the N youngest (by virtual age), when those give back at least one whole
      ///    segment between them. A segment that a younger one pushed out of the list
      ///    during the scan is not moved, and its freed space does not count;
      ///  - when they do not, the N deadest (by freed space), if those do. With N or
      ///    fewer qualifying the two lists are the same segments. With more, the
      ///    youngest are the ones that have only just crossed the threshold: at a
      ///    threshold under a segment / N (4 MiB not pinned, 2 MiB pinned) they need
      ///    not hold a segment between them, and whatever is older would wait behind
      ///    them, however dead, while the store grows;
      ///  - none, when no N of them give a segment back.
      ///
      /// Of two segments of one age, or equally dead, the one scanned first is kept.
      /// The sums are 64 bits: no number of segments makes them wrap.
      template <size_t N>
      class threshold_lists
      {
        public:
         using list = std::array<std::pair<qualifying_segment, int64_t>, N>;
         struct choice
         {
            const list* segments = nullptr;  ///< null: nothing is moved
            size_t      count    = 0;
            uint64_t    holds    = 0;  ///< the freed space of the list looked at last
         };

         void add(segment_number seg, uint32_t freed, int64_t vage)
         {
            insert_sorted_pair(_youngest, _youngest_count, {{seg, freed}, vage});
            insert_sorted_pair(_deadest, _deadest_count, {{seg, freed}, int64_t(freed)});
         }
         /// (the deadest N hold at least what the youngest N hold: nothing is moved
         /// exactly when no N qualifying segments give a segment back)
         choice moved() const
         {
            const uint64_t young = held(_youngest, _youngest_count);
            if (young >= gives_a_segment_back)
               return {&_youngest, _youngest_count, young};
            const uint64_t dead = held(_deadest, _deadest_count);
            if (dead >= gives_a_segment_back)
               return {&_deadest, _deadest_count, dead};
            return {nullptr, 0, dead};
         }
         /// How many are in the list of the youngest: N when at least N qualify.
         size_t listed() const { return _youngest_count; }

        private:
         static uint64_t held(const list& l, size_t count)
         {
            uint64_t sum = 0;
            for (size_t i = 0; i < count; ++i)
               sum += l[i].first.freed;
            return sum;
         }
         list   _youngest;
         list   _deadest;
         size_t _youngest_count = 0;
         size_t _deadest_count  = 0;
      };
   }  // namespace

   namespace mapped_memory
   {
      // Forward declarations
      class segment_header;

   }  // namespace mapped_memory
   static_assert(__cplusplus >= 202002L, "C++20 or later required");

   /**
    * How much address space to reserve for the segment file. It is fixed for the life of
    * the open and bounds how far max_database_size can be raised without reopening.
    *
    *  - No limit configured (max_database_size at sal::max_database_size): what the
    *    filesystem could ever hold, at most what the format addresses.
    *  - A limit configured: four times the limit, at least 64 GiB (so that the limit can
    *    be raised on an open store), at most what the format addresses.
    *  - Never less than the file already is.
    *
    * Reserved address space costs no memory, but the reservation is not free to set up
    * and take down, and a process has a finite amount: a store with a limit does not
    * take the terabytes one without a limit does.
    */
   static int64_t address_space_for(const std::filesystem::path& dir, const runtime_config& cfg)
   {
      const int64_t most = static_cast<int64_t>(sal::max_database_size);
      int64_t       want = most;
      if (cfg.max_database_size > 0 && cfg.max_database_size < most)
         want = std::min<int64_t>(
             most, std::max<int64_t>(cfg.max_database_size > most / 4 ? most
                                                                      : cfg.max_database_size * 4,
                                     int64_t(64) << 30));
      else
      {
         std::error_code ec;
         auto            si = std::filesystem::space(dir, ec);
         if (!ec && si.capacity != static_cast<std::uintmax_t>(-1) && si.capacity != 0)
            want = static_cast<int64_t>(
                std::min<std::uintmax_t>(si.capacity, static_cast<std::uintmax_t>(most)));
      }
      std::error_code ec;
      const auto      existing = std::filesystem::file_size(dir / "segs", ec);
      if (!ec)
         want = std::max<int64_t>(want, std::min<int64_t>(most, int64_t(existing)));
      // whole segments, and never nothing
      return std::max<int64_t>((want / segment_size) * segment_size, 8 * segment_size);
   }

   /**
    * Before any file of the store is mapped: is its `header` one this build can use?
    * A header of another layout is not looked at further. An absent or empty header is
    * a store still to be created, and so is one whose stamp was never written (an owner
    * died while creating it: the stamp is the last thing a creation stores).
    */
   static mapped_memory::allocator_state* check_store_format(const std::filesystem::path& dir)
   {
      using state = mapped_memory::allocator_state;
      const auto      file = dir / "header";
      std::error_code ec;
      const auto      size = std::filesystem::file_size(file, ec);
      if (ec || size == 0)
         return nullptr;
      uint64_t stamp[2] = {0, 0};
      {
         std::ifstream in(file, std::ios::binary);
         in.read(reinterpret_cast<char*>(stamp), sizeof(stamp));
         if (!in.good())
            stamp[0] = ~uint64_t(0);  // too short to be a header of this format
      }
      const uint64_t expect = state::layout_stamp(sizeof(state));
      if (stamp[0] == state::header_magic && stamp[1] == expect && size >= sizeof(state))
         return nullptr;
      if (stamp[0] == 0 && stamp[1] == expect)
         return nullptr;  // this build was creating it and died before the last store
      if (stamp[0] == 0 && stamp[1] == 0)
      {
         // Never stamped. An interrupted creation left a header that is zero as far as
         // the configuration reaches; a header of an older format has its
         // configuration (which is never all zero) there.
         char          head[256] = {};
         std::ifstream in(file, std::ios::binary);
         in.read(head, sizeof(head));
         if (std::all_of(std::begin(head) + 16, std::end(head), [](char c) { return c == 0; }))
            return nullptr;
      }
      throw incompatible_store(
          "sal: the store at " + dir.generic_string() +
          " was written by an incompatible version of the storage format (its `header` file "
          "does not carry this version's layout stamp " +
          std::to_string(expect) + "; found " + std::to_string(stamp[1]) +
          "). It cannot be opened by this build and must be recreated; nothing in it was "
          "read or changed.");
   }

   allocator::allocator(std::filesystem::path dir, runtime_config cfg, bool start_threads_now)
       : _mapped_state(check_store_format(dir)),
         _ptr_alloc(dir / "ptrs",
                    cfg.read_only ? access_mode::read_only : access_mode::read_write),
         _iref(dir / "iref",
               cfg.read_only ? access_mode::read_only : access_mode::read_write),
         _block_alloc(dir / "segs", segment_size,
                      static_cast<uint32_t>(address_space_for(dir, cfg) / segment_size),
                      cfg.read_only ? access_mode::read_only : access_mode::read_write),
         _seg_alloc_state_file(dir / "header",
                               cfg.read_only ? access_mode::copy_on_write
                                             : access_mode::read_write,
                               true),
         _root_object_file(dir / "roots",
                           cfg.read_only ? access_mode::copy_on_write
                                         : access_mode::read_write,
                           true),
         _session_op_stats_file(dir / "session_ops.bin",
                                cfg.read_only ? access_mode::copy_on_write
                                              : access_mode::read_write,
                                false)
   {
      _read_only = cfg.read_only;
      _dir       = dir;
      // "No space" is to be reported when the segment file grows, not at the first
      // write to a page the filesystem cannot back.
      _block_alloc.reserve_blocks_on_growth(true);
      _max_database_size.store(cfg.max_database_size, std::memory_order_relaxed);
      _min_free_disk_space.store(cfg.min_free_disk_space, std::memory_order_relaxed);
      _type_ops.fill(&default_object_type_ops<alloc_header>());

      _allocator_index = alloc_allocator_index();
      _types_file      = dir / "types.bin";
      if (_read_only && (_seg_alloc_state_file.size() == 0 || _root_object_file.size() == 0))
         throw std::runtime_error("sal: cannot open an empty/uninitialized database read-only");
      bool new_header = _seg_alloc_state_file.size() == 0;
      if (!new_header)
      {
         // (check_store_format let it through: stamped for this layout, or never stamped)
         auto* found =
             reinterpret_cast<mapped_memory::allocator_state*>(_seg_alloc_state_file.data());
         new_header = found->magic != mapped_memory::allocator_state::header_magic;
         if (new_header && _read_only)
            throw std::runtime_error("sal: cannot open an empty/uninitialized database read-only");
      }
      if (new_header)
      {
         const auto size = system_config::round_to_page(sizeof(mapped_memory::allocator_state));
         if (_seg_alloc_state_file.size() < size)
            _seg_alloc_state_file.resize(size);
         auto* fresh  = new (_seg_alloc_state_file.data()) mapped_memory::allocator_state();
         fresh->layout =
             mapped_memory::allocator_state::layout_stamp(sizeof(mapped_memory::allocator_state));
         SAL_CRASH_POINT("open:header_built");
         fresh->magic = mapped_memory::allocator_state::header_magic;  // last
      }
      if (_root_object_file.size() == 0)
      {
         _root_object_file.resize(system_config::round_to_page(sizeof(root_object_array)));
         auto arr = new (_root_object_file.data()) root_object_array();
         (void)arr;
      }
      else if (_root_object_file.size() < sizeof(root_object_array))
      {
         throw std::runtime_error("sal: the roots file is " +
                                  std::to_string(_root_object_file.size()) +
                                  " bytes, smaller than the root table (" +
                                  std::to_string(sizeof(root_object_array)) +
                                  "); it is not a roots file of this format");
      }
      else if (!_read_only && _root_object_file.size() <
                                  system_config::round_to_page(sizeof(root_object_array)))
      {
         // Written on a machine with smaller pages: the table is whole, the file just
         // ends before this machine's page boundary.
         _root_object_file.resize(system_config::round_to_page(sizeof(root_object_array)));
      }
      _mapped_state =
          reinterpret_cast<mapped_memory::allocator_state*>(_seg_alloc_state_file.data());
      _root_objects = reinterpret_cast<root_object_array*>(_root_object_file.data());
      if (_session_op_stats_file.size() < sizeof(mapped_memory::session_operation_stats))
      {
         _session_op_stats_file.resize(
             system_config::round_to_page(sizeof(mapped_memory::session_operation_stats)));
         _session_op_stats =
             new (_session_op_stats_file.data()) mapped_memory::session_operation_stats();
      }
      else
      {
         _session_op_stats = reinterpret_cast<mapped_memory::session_operation_stats*>(
             _session_op_stats_file.data());
      }
      if (!_session_op_stats->compatible())
         SAL_WARN("resetting incompatible session_ops.bin");
      _session_op_stats->reset();
      assert(_root_objects);
      // Bind global free-range tracker base to the contiguous-block mmap
      // base. Available before any segment is allocated; the address-space
      // reservation happens in block_allocator's ctor.
      SAL_TRACK_SET_BASE(_block_alloc.mapped_base());

#if PSITRI_DEEP_INVARIANTS
      // Install verifier callback. Called by the tracker after every
      // mark_alloc/mark_free; checks the per-segment invariant
      //     alloc_pos == freed_space + live_in_seg
      // The first divergence aborts with the offending op's tag.
      sal::debug::free_range_tracker::instance().set_verifier(
          [this](const char* when, const char* op_tag,
                 const void* obj, uint32_t /*size*/) {
              auto seg_num = get_segment_for_object(obj);
              auto* seg    = get_segment(seg_num);
              _mapped_state->_segment_data.verify_invariant(
                  seg, seg->get_alloc_pos(), *seg_num, when, op_tag);
          });
#endif
      // Cap pinned cache budget to what RLIMIT_MEMLOCK will allow, using the value
      // already cached by block_allocator (no extra syscall needed).
      // With memory locking off (sal/memory_locking.hpp) nothing is locked, so
      // the limit bounds nothing and the budget is left as configured.
      if (memory_locking())
      {
         uint64_t mlock_limit = _block_alloc.mlock_limit_bytes();
         if (mlock_limit != RLIM_INFINITY)
         {
            uint64_t limit_mb = mlock_limit / (1024ULL * 1024ULL);
            if (cfg.max_pinned_cache_size_mb > limit_mb)
            {
#ifdef __linux__
               SAL_WARN(
                   "RLIMIT_MEMLOCK is {} MB — capping pinned cache from {} MB to {} MB. "
                   "To allow more pinned RAM: `ulimit -l unlimited` (current shell) or add "
                   "`* hard memlock unlimited` to /etc/security/limits.conf (persistent).",
                   limit_mb, cfg.max_pinned_cache_size_mb, limit_mb);
#else
               SAL_WARN(
                   "RLIMIT_MEMLOCK is {} MB — capping pinned cache from {} MB to {} MB. "
                   "To allow more pinned RAM: `ulimit -l unlimited` (current shell).",
                   limit_mb, cfg.max_pinned_cache_size_mb, limit_mb);
#endif
               cfg.max_pinned_cache_size_mb = limit_mb;
            }
         }
      }

      _mapped_state->_config = cfg;
      _mapped_state->_cache_difficulty_state.configure_cache(
          cfg.max_pinned_cache_size_mb * 1024ULL * 1024ULL, cfg.read_cache_window_sec);

      // Reset process-local session state — no sessions are active at construction
      // time. Stale slots/queues from a previous crash must never make a fresh
      // opener believe dead sessions are still alive.
      _mapped_state->_session_data.reset_process_state();
      // (zeroed at open like the sessions' bytes written; and what this open asked for
      // and was granted of address space, for health(). A read-only open leaves the
      // three words as the last read-write owner stored them: its own reservation is
      // not the store's, and its copy of the header is private.)
      if (!_read_only)
      {
         _mapped_state->compactor_bytes_copied.store(0, std::memory_order_relaxed);
         _mapped_state->address_space_asked.store(_block_alloc.address_space_asked(),
                                                  std::memory_order_relaxed);
         _mapped_state->address_space_granted.store(_block_alloc.address_space_granted(),
                                                    std::memory_order_relaxed);
      }

      // Reset all session read locks. Stale locks from a previous crash would
      // otherwise block the segment provider from draining the recycled-segments
      // queue, eventually causing a circular_buffer overflow in the compactor.
      _mapped_state->_read_lock_queue.reset_all_session_locks();
      SAL_CRASH_POINT("open:process_state_reset");

      // Before anything reads the provider's maps or queues: the owner before this one
      // may have died in the middle of updating one of them.
#ifdef SAL_CRASH_POINTS
      if (!testing::skip_provider_repair.load(std::memory_order_relaxed))
#endif
         repair_provider_state();
      reset_pool_accounting();

      mlock_pinned_segments();

      if (!_read_only)
      {  // the segment-provider pipeline feeds ALLOCATION — meaningless (and
         // growth-attempting) on a read-only mapping. A store at its limit gets
         // nothing here and opens all the same: it can be read and made smaller.
         provider_populate_pinned_segments();
         provider_populate_unpinned_segments();
      }
      SAL_CRASH_POINT("open:provider_populated");
      if (start_threads_now && !_read_only)
         start_background_threads();
   }

   /**
    *  On startup, mlock all segments that are marked as pinned at last shutdown.
    */
   void allocator::mlock_pinned_segments()
   {
      // Segments stay marked pinned; their pages are not locked.
      if (!memory_locking())
         return;
      auto& provider_state = _mapped_state->_segment_provider;
      for (auto seg : _mapped_state->_segment_provider.mlock_segments)
      {
         segment_number seg_num(seg);
         auto*          segment_ptr = get_segment(seg_num);
         if (mlock(segment_ptr, segment_size) != 0)
         {
            provider_state.failed_mlock_regions.fetch_add(1, std::memory_order_relaxed);
            SAL_WARN("mlock failed for segment {}: {}", seg, strerror(errno));

            // Clear both the bitmap and the meta bit using the helper
            update_segment_pinned_state(seg_num, false);
            return;
         }
         provider_state.successful_mlock_regions.fetch_add(1, std::memory_order_relaxed);
         _mapped_state->_segment_data.set_pinned(seg_num, true);
      }
   }

   allocator::~allocator()
   {
      SAL_CRASH_POINT("close:begin");
      stop_background_threads();
      SAL_CRASH_POINT("close:threads_stopped");
      if (!_read_only)
         drain_releases_stopped();
      SAL_CRASH_POINT("close:releases_drained");
      // The utility session releases its session slot through mapped state.
      // Destroy it before member teardown unmaps that state.
      _utility_ses = allocator_session_ptr(nullptr);
      // Every session must be gone by now. One that is not belongs to a
      // session, tree or cursor that outlived its database; it would go on to
      // use this allocator after it is destroyed and later release a session
      // number that may by then belong to someone else.
      assert(_mapped_state->_session_data.active_session_count() == 0 &&
             "a session, tree or cursor outlived its database");
      truncate_free_tail_stopped();
      SAL_CRASH_POINT("close:tail_truncated");
      sync_control_state(_close_sync);
      SAL_CRASH_POINT("close:control_synced");
      free_allocator_index(_allocator_index);
   }

   void allocator::truncate_free_tail_stopped()
   {
      // Unclean shutdown can leave unused tail segments. Read-only inspection
      // must not trim them, including during allocator destruction.
      if (_read_only)
         return;
      auto& provider_state = _mapped_state->_segment_provider;

      // Drain the provider's ready queues back into free_segments bitmap.
      // These segments were popped from free_segments (or freshly allocated)
      // and prepared for reuse but never claimed by a session.
      // Their state words say `queued`: they say `free` again, like the map. (A word
      // left `queued` outlived the truncation below and was found, by the next owner,
      // on the block the file grew by at that place.)
      while (auto seg = provider_state.ready_pinned_segments.try_pop())
      {
         _mapped_state->_segment_data.returned_to_free(*seg);
         provider_state.free_segments.set(*(*seg));
      }
      while (auto seg = provider_state.ready_unpinned_segments.try_pop())
      {
         _mapped_state->_segment_data.returned_to_free(*seg);
         provider_state.free_segments.set(*(*seg));
      }
      SAL_CRASH_POINT("close:ready_queues_returned");

      uint32_t num_segs  = _block_alloc.num_blocks();
      uint32_t new_count = num_segs;

      // Scan from the end to find the highest non-free segment
      while (new_count > 0 && provider_state.free_segments.test(new_count - 1))
         --new_count;

      if (new_count >= num_segs)
      {
         reset_pool_accounting();
         return;  // nothing to truncate
      }

      // munlock and clean up state for segments we're about to truncate
      for (uint32_t i = new_count; i < num_segs; ++i)
      {
         if (provider_state.mlock_segments.test(i))
         {
            auto* seg_ptr = get_segment(segment_number(i));
            if (memory_locking())
               ::munlock(seg_ptr, segment_size);
            update_segment_pinned_state(segment_number(i), false);
         }
         provider_state.free_segments.reset(i);
         // The block goes; its word says so (free, nothing freed), for whatever the
         // file later grows by at this place.
         _mapped_state->_segment_data.recovered_free(segment_number(i));
      }
      SAL_INFO("truncate_free_tail: {} -> {} segments (freeing {} MB)",
               num_segs, new_count,
               (num_segs - new_count) * (segment_size / (1024 * 1024)));

      SAL_CRASH_POINT("close:before_truncate");
      _block_alloc.truncate(new_count);
      SAL_CRASH_POINT("close:truncated");
      reset_pool_accounting();
   }

   void allocator::truncate_free_tail()
   {
      if (_read_only)
         return;
      // Stop all background threads to get exclusive access to provider queues,
      // free_segments bitmap, and mlock_segments bitmap.
      stop_background_threads();

      truncate_free_tail_stopped();

      // Re-populate provider queues from remaining free segments and restart threads
      provider_populate_pinned_segments();
      provider_populate_unpinned_segments();
      start_background_threads();
   }

   void allocator::truncate_free_tail_final()
   {
      if (_read_only)
         return;
      stop_background_threads();
      truncate_free_tail_stopped();
      // Intentionally do NOT restart threads or repopulate provider queues.
   }

   void allocator::copy_live_objects_to(allocator& dest)
   {
      uint64_t objects_copied = 0;
      uint64_t bytes_copied   = 0;

      {  // Scope the dest session so it's released before truncation
         auto  dst_ses  = dest.create_session();
         auto& dst_sesr = *dst_ses;

         uint32_t num_segs = _block_alloc.num_blocks();

         for (uint32_t seg_idx = 0; seg_idx < num_segs; ++seg_idx)
         {
            auto* seg = get_segment(segment_number(seg_idx));
            if (seg->get_alloc_pos() == 0)
               continue;

            auto* obj = reinterpret_cast<const alloc_header*>(seg->data);
            auto* end = reinterpret_cast<const alloc_header*>(
                seg->data +
                std::min<uint32_t>(segment_size - mapped_memory::segment_footer_size,
                                   seg->get_alloc_pos()));

            while (obj < end && obj->address() != null_ptr_address)
            {
               if (obj->size() == 0)
                  break;

               // Skip sync headers
               if (obj->type() == header_type::sync_head)
               {
                  obj = obj->next();
                  continue;
               }

               // Check if this object is live: control block points here with ref > 0
               auto* cb = _ptr_alloc.try_get(obj->address());
               if (cb)
               {
                  auto cb_data = cb->load(std::memory_order_relaxed);
                  if (cb_data.ref > 0)
                  {
                     // Verify the control block's location matches this object
                     uint64_t obj_abs =
                         uint64_t(seg_idx) * segment_size +
                         (reinterpret_cast<const char*>(obj) - seg->data);
                     auto obj_loc = location::from_absolute_address(obj_abs);

                     if (cb_data.loc() == obj_loc)
                     {
                        // Live object — allocate in dest and copy
                        auto [new_loc, new_ptr] = dst_sesr.alloc_data<alloc_header>(
                            obj->size(), obj->type(), obj->address_seq());
                        memcpy(new_ptr, obj, obj->size());

                        // Set up control block in dest
                        auto& dst_cb = dest._ptr_alloc.get_or_alloc(obj->address());
                        dst_cb.reset(new_loc, cb_data.ref);

                        ++objects_copied;
                        bytes_copied += obj->size();
                     }
                  }
               }

               obj = obj->next();
            }
         }

         // Copy root slots (packed tree_ids) and their custom CBs
         for (uint32_t i = 0; i < _root_objects->size(); ++i)
         {
            auto& src_root = (*_root_objects)[i];
            auto& dst_root = (*dest._root_objects)[i];
            dst_root.copy_from(src_root);
            // MVCC removed: root slots carry no version CB to copy.
         }
      }  // dest session released here, active segment finalized

      SAL_WARN("defrag: copied {} objects ({} bytes) to new database",
               objects_copied, bytes_copied);
   }

   void allocator::recursive_retain_all(ptr_address addr, void* visited_ptr)
   {
      if (addr == null_ptr_address)
         return;

      auto* cb = _ptr_alloc.try_get(addr);
      if (!cb || cb->ref() == 0)
      {
         ++_recovery_unresolved;
         return;
      }

      auto prev = cb->retain();
      SAL_CRASH_POINT("recover:reference_counted");
      auto& visited = *static_cast<recovery_visit_set*>(visited_ptr);
      if (!visited.first_visit(addr))
         return;

      // Custom control blocks: retained but not dereferenced (no segment data)
      if (allocator_session::is_custom_cb(prev))
         return;

      auto  loc    = cb->loc();
      auto  seg    = loc.segment();
      auto* segptr = get_segment(seg);
      auto* obj    = reinterpret_cast<const alloc_header*>(segptr->data + loc.segment_offset());

      if (obj->address() != addr)
      {
         ++_recovery_unresolved;
         return;
      }

      if (_recovery_verify_checksums)
      {
         const auto& ops = type_ops(obj);
         if (!ops.has_checksum(obj))
            ++_recovery_unchecked;
         else if (ops.verify_checksum(obj))
            ++_recovery_verified;
         else
         {
            // Its bytes are not the ones that were written: the references it
            // holds are not followed.
            SAL_ERROR("corruption detected: obj {} size: {} checksum: {:x} expected: {:x}",
                      obj->address(), obj->size(), obj->checksum(), obj->calculate_checksum());
            ++_recovery_corrupt;
            return;
         }
      }

      const std::function<void(ptr_address)> retain = [this, visited_ptr](ptr_address child)
      { recursive_retain_all(child, visited_ptr); };
      if (!_recovery.walk || !_recovery.walk(obj, retain))
         type_ops(obj).visit_children(obj, retain);
   }

   void allocator::finish_recovery_walk()
   {
      if (_recovery_corrupt != 0)
         throw recovery_error("sal: recovery found " + std::to_string(_recovery_corrupt) +
                              " reachable object(s) whose bytes do not match their checksum; "
                              "nothing was freed");
      if (_recovery.fail_on_unresolved && _recovery_unresolved != 0)
         throw recovery_error("sal: recovery found " + std::to_string(_recovery_unresolved) +
                              " reachable reference(s) with no object behind them; nothing was "
                              "freed");
   }

   void allocator::begin_recovery_walk()
   {
      _recovery_unresolved = 0;
      _recovery_corrupt    = 0;
      _recovery_verified   = 0;
      _recovery_unchecked  = 0;
      if (_recovery.walk)
      {
         _iref.clear_all();
         SAL_CRASH_POINT("recover:range_counters_cleared");
      }
      else if (_iref.used() != 0)
         throw std::runtime_error(
             "sal: this store has shared branch-set counters; its engine must install a "
             "recovery walk before recovery can rebuild reference counts");
   }

   void allocator::rebuild_segment_metadata()
   {
      auto& provider = _mapped_state->_segment_provider;
      auto& seg_data = _mapped_state->_segment_data;

      if (memory_locking())
         for (auto seg : provider.mlock_segments)
            ::munlock(get_segment(segment_number(seg)), segment_size);
      provider.mlock_segments.reset();
      provider.free_segments.reset();
      provider.ready_pinned_segments.clear();
      provider.ready_unpinned_segments.clear();
      _mapped_state->_read_lock_queue.reset_recycled_segments();
      _mapped_state->_read_lock_queue.reset_all_session_locks();
      SAL_CRASH_POINT("recover:provider_state_cleared");

      const uint32_t num_segs  = _block_alloc.num_blocks();
      uint32_t       with_data = 0;
      for (uint32_t i = 0; i < num_segs; ++i)
      {
         const segment_number num(i);
         auto*                seg = get_segment(num);
         const uint32_t end = std::min<uint32_t>(seg->end_pos(), seg->get_alloc_pos());
         const auto*    obj = reinterpret_cast<const alloc_header*>(seg->data);
         const auto*    stop = reinterpret_cast<const alloc_header*>(seg->data + end);
         uint64_t       live = 0;
         while (obj < stop && obj->size() != 0)
         {
            if (obj->type() != header_type::sync_head)
            {
               auto* cb = _ptr_alloc.try_get(obj->address());
               if (cb && cb->ref() != 0)
               {
                  const auto data = cb->load(std::memory_order_relaxed);
                  if (!allocator_session::is_custom_cb(data) &&
                      reinterpret_cast<const alloc_header*>(
                          get_segment(data.loc().segment())->data +
                          data.loc().segment_offset()) == obj)
                     live += obj->size();
               }
            }
            obj = obj->next();
         }

         if (live == 0)
         {
            // Nothing references this segment. Return its blocks where the
            // platform can, and leave a header later scans read as unused.
            _block_alloc.punch_hole(block_allocator::block_number(i));
            SAL_CRASH_POINT("recover:segment_emptied");
            if (seg->get_alloc_pos() != 0)
               seg->set_alloc_pos(0);
            if (seg->_first_write_pos.load(std::memory_order_relaxed) != 0)
               seg->_first_write_pos.store(0, std::memory_order_relaxed);
            if (seg->_provider_sequence != 0)
               seg->_provider_sequence = 0;
            if (seg->_last_aheader_pos != 0)
               seg->_last_aheader_pos = 0;
            provider.free_segments.set(i);
            seg_data.recovered_free(num);
            SAL_CRASH_POINT("recover:segment_freed");
            continue;
         }

         // A dead session may have left this segment open. Freeze it so the
         // compactor may walk it, and count its unused tail as reclaimable.
         if (!seg->is_finalized())
            seg->finalize();
         // A segment that is already wholly read-only has its footer
         // write-protected along with its data (segment::sync); it needs no
         // store, and one would fault.
         if (seg->_first_write_pos.load(std::memory_order_relaxed) != segment_size)
            seg->_first_write_pos.store(uint32_t(segment_size), std::memory_order_relaxed);
         seg_data.recovered_with_data(num, seg->age_accumulator.average(),
                                      static_cast<uint32_t>(seg->end_pos() - live));
         SAL_CRASH_POINT("recover:segment_kept");
         ++with_data;
      }
      SAL_WARN("rebuild_segment_metadata: {} segments hold live data, {} are free", with_data,
               num_segs - with_data);
      reset_pool_accounting();
   }

   /**
    * Make the segment provider's state whole again after an owner that died at any
    * instruction.
    *
    * The free-segment map and the map of pinned segments are bitmaps with summary levels
    * above the bits; setting or clearing a bit stores the bit first and the summaries
    * after. A death in between leaves a summary that promises a set bit in a word that
    * has none, and the search for the first free segment then follows the promise into
    * the wrong word: it returns a segment that is not free, or one past the end of the
    * store. The queues of prepared segments count their entries in one word and mark the
    * occupied slots in another; a death between the two leaves a slot marked that no
    * count covers, and the next push to that slot waits for it forever.
    *
    * Both are consumed by the constructor (it prepares the first segments) before any
    * recovery the engine decides on, and by an open that runs no recovery at all. So they
    * are rebuilt on every open from facts that one store each keeps true:
    *
    *  - a bit of the free map's lowest level: the segment was recycled, or drained from a
    *    queue at a clean close, or found empty by a recovery;
    *  - a segment whose state word says free, queued, or nothing at all (a block the file
    *    grew by and nothing has used) AND whose own footer says nothing is allocated in
    *    it. The state word alone is not enough: a recovery that does not rebuild the
    *    segment states (allocators opened without that hook) can leave `free` on a
    *    segment whose bytes it went on to use.
    *
    * Each such segment gets an empty footer and the state `free` first; these are the
    * record a repair interrupted here is resumed from. Then the queues are emptied and
    * the maps rebuilt. A read-only open does the same on its private copy of the state
    * and writes no segment.
    */
   void allocator::repair_provider_state()
   {
      auto&          provider = _mapped_state->_segment_provider;
      auto&          seg_data = _mapped_state->_segment_data;
      const uint32_t num_segs = _block_alloc.num_blocks();

      std::vector<uint32_t> free_segs, pinned_segs;
      for (uint32_t i = 0; i < num_segs; ++i)
      {
         const segment_number num(i);
         if (provider.free_segments.test(i) ||
             (seg_data.is_unclaimed(num) && get_segment(num)->get_alloc_pos() == 0))
            free_segs.push_back(i);
         if (provider.mlock_segments.test(i))
            pinned_segs.push_back(i);
      }
      for (uint32_t i : free_segs)
      {
         const segment_number num(i);
         if (!_read_only && get_segment(num)->get_alloc_pos() != 0)
            get_segment(num)->set_alloc_pos(0);  // recycled where no hole could be punched
         seg_data.returned_to_free(num);
      }
      SAL_CRASH_POINT("repair:states_stored");
      provider.ready_pinned_segments.clear();
      provider.ready_unpinned_segments.clear();
      SAL_CRASH_POINT("repair:queues_emptied");
      provider.free_segments.reset();
      SAL_CRASH_POINT("repair:free_map_cleared");
      for (uint32_t i : free_segs)
         provider.free_segments.set(i);
      SAL_CRASH_POINT("repair:free_map_rebuilt");
      provider.mlock_segments.reset();
      for (uint32_t i : pinned_segs)
         provider.mlock_segments.set(i);
   }

   void allocator::sync_control_state(sync_type st) noexcept
   {
      // Only a store that targets power-loss durability pays for this.
      if (_read_only || st < sync_type::fsync)
         return;
      _ptr_alloc.sync(st);
      _iref.sync(st);
      _seg_alloc_state_file.sync(st);
      _block_alloc.sync(st);
      _root_object_file.sync(st);
   }

   void allocator::recursive_sum_size(ptr_address addr, uint64_t& total, void* visited_ptr)
   {
      if (addr == null_ptr_address)
         return;

      auto& visited = *static_cast<std::unordered_set<uint64_t>*>(visited_ptr);
      if (!visited.insert(*addr).second)
         return;  // already counted

      auto* cb = _ptr_alloc.try_get(addr);
      if (!cb || cb->ref() == 0)
         return;

      // Custom control blocks: no segment data to measure
      auto cbd = cb->load(std::memory_order_relaxed);
      if (allocator_session::is_custom_cb(cbd))
         return;

      auto  loc    = cb->loc();
      auto  seg    = loc.segment();
      auto* segptr = get_segment(seg);
      auto* obj    = reinterpret_cast<const alloc_header*>(segptr->data + loc.segment_offset());

      if (obj->address() != addr)
         return;

      total += obj->size();

      type_ops(obj).visit_children(
          obj, [this, &total, visited_ptr](ptr_address child) {
             recursive_sum_size(child, total, visited_ptr);
          });
   }

   uint64_t allocator::reachable_size()
   {
      uint64_t                      total = 0;
      std::unordered_set<uint64_t>  visited;
      visited.reserve(1 << 20);  // pre-allocate for ~1M objects

      for (uint32_t i = 0; i < _root_objects->size(); ++i)
      {
         auto tid = _root_objects->at(i).load(std::memory_order_relaxed);
         if (tid.root != null_ptr_address)
            recursive_sum_size(tid.root, total, &visited);
      }
      return total;
   }

	   allocator::custom_control_block_audit
	   allocator::audit_custom_control_blocks(uint64_t max_live_value) const noexcept
   {
      custom_control_block_audit result;
      _ptr_alloc.for_each_allocated_control_block(
          [&](ptr_address, control_block_data data) noexcept
          {
             if (!allocator_session::is_custom_cb(data))
                return;

             ++result.custom_blocks;
             if (data.ref == 0)
             {
                ++result.zero_ref_blocks;
                return;
             }

	             auto value = uint64_t(data.cacheline_offset);
	             if (value > max_live_value)
	             {
	                ++result.out_of_range_live_blocks;
	                return;
	             }
	             if (result.live_blocks == 0)
             {
                result.min_value = value;
                result.max_value = value;
             }
             else
             {
                result.min_value = std::min(result.min_value, value);
                result.max_value = std::max(result.max_value, value);
             }
             ++result.live_blocks;
          });
      return result;
   }

   std::pair<const alloc_header*, location> allocator::resolve(ptr_address addr)
   {
      if (addr == null_ptr_address)
         return {nullptr, {}};

      auto* cb = _ptr_alloc.try_get(addr);
      if (!cb || cb->ref() == 0)
         return {nullptr, {}};

      // Custom control blocks have no segment data
      auto cbd = cb->load(std::memory_order_relaxed);
      if (allocator_session::is_custom_cb(cbd))
         return {nullptr, {}};

      auto  loc    = cb->loc();
      auto  seg    = loc.segment();
      auto* segptr = get_segment(seg);
      auto* obj    = reinterpret_cast<const alloc_header*>(segptr->data + loc.segment_offset());

      if (obj->address() != addr)
         return {nullptr, {}};

      return {obj, loc};
   }

   void allocator::verify_segments(verify_result& result)
   {
      uint32_t num_segs = _block_alloc.num_blocks();

      for (uint32_t seg_idx = 0; seg_idx < num_segs; ++seg_idx)
      {
         auto* seg = get_segment(segment_number(seg_idx));
         if (seg->get_alloc_pos() == 0)
            continue;

         // Walk the sync_header chain from the last sync header backward
         uint32_t pos = seg->_last_aheader_pos;
         while (pos > 0)
         {
            auto* ah = reinterpret_cast<const alloc_header*>(seg->data + pos);
            if (ah->type() != header_type::sync_head)
               break;

            auto* sh = reinterpret_cast<const sync_header*>(ah);

            if (sh->sync_checksum() != 0)
            {
               auto checksum_size =
                   pos + sh->checksum_offset() - sh->start_checksum_pos();
               auto computed =
                   XXH3_64bits(seg->data + sh->start_checksum_pos(), checksum_size);

               if (computed == sh->sync_checksum())
               {
                  ++result.segment_checksums.passed;
               }
               else
               {
                  ++result.segment_checksums.failed;
                  result.segment_failures.push_back(
                      {seg_idx, pos, sh->start_checksum_pos(),
                       pos + static_cast<uint32_t>(sh->checksum_offset())});
               }
            }
            else
            {
               ++result.segment_checksums.unknown;
            }

            if (pos == sh->prev_aheader_pos())
               break;  // prevent infinite loop
            pos = sh->prev_aheader_pos();
         }
      }
   }

   std::vector<allocator::segment_freed_audit> allocator::audit_freed_space()
   {
      std::vector<segment_freed_audit> results;
      auto                             total_segs = _block_alloc.num_blocks();
      const auto&                      seg_data   = _mapped_state->_segment_data;

      for (segment_number i{0}; i < total_segs; ++i)
      {
         const auto* s = get_segment(i);
         // Only audit read-only segments that have data
         if (!s->is_read_only())
            continue;

         segment_freed_audit audit;
         audit.seg             = i;
         audit.estimated_freed = seg_data.get_freed_space(i);

         const auto* shead = (const mapped_memory::segment*)s;
         const auto* send  = reinterpret_cast<const alloc_header*>(
             shead->data +
             std::min<uint32_t>(shead->end_pos(), shead->get_alloc_pos()));
         const alloc_header* obj = (const alloc_header*)(shead);

         while (obj < send)
         {
            if (obj->type() == header_type::sync_head)
            {
               audit.sync_headers += obj->size();
            }
            else
            {
               audit.total_objects++;
               auto* cb = _ptr_alloc.try_get(obj->address());
               if (!cb || cb->ref() == 0)
               {
                  audit.actual_dead += obj->size();
               }
               else
               {
                  auto  cdata = cb->load(std::memory_order_relaxed);
                  auto  loc   = cdata.loc();
                  auto* live_ptr =
                      reinterpret_cast<const alloc_header*>(get_segment(loc.segment())->data +
                                                            loc.segment_offset());
                  if (live_ptr != obj)
                     audit.actual_dead += obj->size();
                  else
                     audit.actual_live += obj->size();
               }
            }
            assert(obj != obj->next());
            obj = obj->next();
         }
         if (audit.total_objects > 0)
            results.push_back(audit);
      }
      return results;
   }

   /**
    * Recovery's question about one of two copies of a sequence (see
    * recovery_location_index::should_store): can the bytes at `loc` be the object?
    * Not when the header's size does not fit the segment, and not when the type says so
    * (object_type_ops::could_be_whole: a checksum that does not match, or a header with
    * nothing but zeros behind it).
    */
   bool allocator::recovery_copy_is_whole(location loc) const noexcept
   {
      const auto* seg = get_segment(loc.segment());
      const auto* obj = reinterpret_cast<const alloc_header*>(seg->data + loc.segment_offset());
      const uint64_t end = std::min<uint64_t>(seg->end_pos(), seg->get_alloc_pos());
      if (obj->size() < sizeof(alloc_header) ||
          uint64_t(loc.segment_offset()) + obj->size() > end)
         return false;
      return _type_ops[uint8_t(obj->type())]->could_be_whole(obj);
   }

   void allocator::recover()
   {
      SAL_WARN("Recovering... rebuilding control blocks from segments!");

      stop_background_threads();

      // Phase 1: Clear all control blocks
      _ptr_alloc.clear_all();

      // Phase 2: Sort segments newest-to-oldest by _provider_sequence
      auto                  num_segs = _block_alloc.num_blocks();
      std::vector<uint32_t> age_index(num_segs);
      for (uint32_t i = 0; i < num_segs; ++i)
         age_index[i] = i;

      std::sort(age_index.begin(), age_index.end(),
                [this](uint32_t a, uint32_t b)
                {
                   return get_segment(segment_number(a))->_provider_sequence >
                          get_segment(segment_number(b))->_provider_sequence;
                });

      // Reset segment provider state
      _mapped_state->_segment_provider.free_segments.reset();
      _mapped_state->_segment_provider.mlock_segments.reset();

      for (uint32_t i = 0; i < num_segs; ++i)
         _mapped_state->_segment_data.set_pinned(segment_number(i), false);

      _mapped_state->_segment_provider.ready_pinned_segments.clear();
      _mapped_state->_segment_provider.ready_unpinned_segments.clear();

      // Phase 3: Scan each segment, rebuilding object ID -> location mapping
      uint32_t                max_provider_seq = 0;
      recovery_location_index location_index(_ptr_alloc.current_max_address_count());
      const auto copy_is_whole = [this](location loc) { return recovery_copy_is_whole(loc); };
      for (auto seg_idx : age_index)
      {
         auto* seg = get_segment(segment_number(seg_idx));

         if (seg->_provider_sequence == 0 && seg->get_alloc_pos() == 0)
         {
            _mapped_state->_segment_provider.free_segments.set(seg_idx);
            continue;
         }

         if (seg->_provider_sequence > max_provider_seq)
            max_provider_seq = seg->_provider_sequence;

         auto* obj_ptr = reinterpret_cast<const alloc_header*>(seg->data);
         auto* seg_end = reinterpret_cast<const alloc_header*>(
             seg->data +
             std::min<uint32_t>(segment_size - mapped_memory::segment_footer_size,
                                seg->get_alloc_pos()));

         while (obj_ptr < seg_end && obj_ptr->address() != null_ptr_address)
         {
            if (obj_ptr->size() == 0)
               break;

            if (obj_ptr->type() == header_type::sync_head)
            {
               obj_ptr = obj_ptr->next();
               continue;
            }

            auto  addr = obj_ptr->address();
            auto& cb   = _ptr_alloc.get_or_alloc(addr);

            uint64_t abs_addr =
                uint64_t(seg_idx) * segment_size +
                (reinterpret_cast<const char*>(obj_ptr) - seg->data);
            auto new_loc = location::from_absolute_address(abs_addr);

            if (location_index.should_store(addr, obj_ptr->sequence(), new_loc, copy_is_whole))
            {
               cb.store(control_block_data().set_loc(new_loc).set_ref(1),
                        std::memory_order_relaxed);
            }

            obj_ptr = obj_ptr->next();
         }
      }

      _ptr_alloc.set_next_alloc_sequence(location_index.next_sequence());
      _recovery_passed_over = location_index.passed_over();
      if (_recovery_passed_over != 0)
         SAL_WARN("Recovery passed over {} cop{} that the death of a process left without "
                  "content; the copy before it was taken.",
                  _recovery_passed_over, _recovery_passed_over == 1 ? "y" : "ies");


      // Phase 4: Walk all root objects, recursively retain reachable nodes.
      // This is the full verification: each object the walk reaches is
      // checked against its checksum, and one that fails ends the recovery
      // (finish_recovery_walk throws) before anything is freed.
      struct verify_scope
      {
         bool& on;
         explicit verify_scope(bool& b) : on(b) { on = true; }
         ~verify_scope() { on = false; }
      } verifying(_recovery_verify_checksums);
      begin_recovery_walk();
      recovery_visit_set visited(_ptr_alloc.current_max_address_count());
      for (uint32_t i = 0; i < _root_objects->size(); ++i)
      {
         auto tid = _root_objects->at(i).load(std::memory_order_relaxed);
         if (tid.root != null_ptr_address)
            recursive_retain_all(tid.root, &visited);
      }

      finish_recovery_walk();
      if (_recovery_unchecked != 0)
         SAL_WARN("Recovery verified {} object(s); {} carry no checksum and were not checked.",
                  _recovery_verified, _recovery_unchecked);
      // Phase 5: Free leaked objects
      _ptr_alloc.release_unreachable();
      if (_recovery.rebuild_segment_metadata)
         rebuild_segment_metadata();

      // Reset segment provider sequence counter
      _mapped_state->_segment_provider._next_alloc_seq.store(max_provider_seq + 1,
                                                              std::memory_order_relaxed);
      _mapped_state->clean_exit_flag.store(false);
      _mapped_state->_read_lock_queue.reset_all_session_locks();

      reset_pool_accounting();
      provider_populate_pinned_segments();
      provider_populate_unpinned_segments();
      if (_recovery.restart_threads)
         start_background_threads();

      SAL_WARN("Recovery complete.");
   }

   void allocator::reset_reference_counts()
   {
      SAL_WARN("Resetting reference counts...");

      stop_background_threads();
      SAL_CRASH_POINT("recover:begin");

      _ptr_alloc.reset_all_refs();
      SAL_CRASH_POINT("recover:counts_reset");

      begin_recovery_walk();
      recovery_visit_set visited(_ptr_alloc.current_max_address_count());
      for (uint32_t i = 0; i < _root_objects->size(); ++i)
      {
         auto tid = _root_objects->at(i).load(std::memory_order_relaxed);
         if (tid.root != null_ptr_address)
         {
            SAL_CRASH_POINT("recover:walk_root");
            recursive_retain_all(tid.root, &visited);
         }
      }

      finish_recovery_walk();
      SAL_CRASH_POINT("recover:walk_finished");
      _ptr_alloc.release_unreachable();
      SAL_CRASH_POINT("recover:unreachable_released");

      if (_recovery.rebuild_segment_metadata)
      {
         rebuild_segment_metadata();
         SAL_CRASH_POINT("recover:segments_rebuilt");
         provider_populate_pinned_segments();
         provider_populate_unpinned_segments();
         SAL_CRASH_POINT("recover:provider_populated");
      }
      if (_recovery.restart_threads)
         start_background_threads();
   }

   /**
    * The flushed prefix of a segment, found by walking forward from its start
    * without trusting the footer (alloc_pos and the last-header position live in
    * the segment's final page, which a commit does not msync).
    *
    * A sync header is accepted only if it continues the chain: it names the
    * previous accepted header, is not older than it, and its checksum (when one
    * was written) matches. A header left over from the segment's previous use,
    * or from an unflushed page, breaks one of those and ends the prefix.
    */
   struct durable_prefix
   {
      uint32_t end           = 0;  ///< first byte after the last accepted sync header
      uint32_t last_sync_pos = 0;
   };
   template <typename OnSync>
   static durable_prefix scan_durable_prefix(const mapped_memory::segment* seg, OnSync&& on_sync)
   {
      durable_prefix result;
      const uint32_t limit     = seg->end_pos();
      uint32_t       pos       = 0;
      uint64_t       last_time = 0;
      while (pos + sizeof(sync_header) <= limit)
      {
         const auto* ah   = reinterpret_cast<const alloc_header*>(seg->data + pos);
         const auto  size = ah->size();
         // Every object is a whole number of grains, except the sync header that closes a
         // finalized segment: it runs to the end of the usable space, which is one footer
         // (64 bytes) short of a grain boundary.
         const bool whole_grains = size % cacheline_size == 0 || size == limit - pos;
         if (size == 0 || !whole_grains || size > limit - pos)
            break;
         if (ah->type() == header_type::sync_head)
         {
            const auto* sh = reinterpret_cast<const sync_header*>(ah);
            if (sh->prev_aheader_pos() != result.last_sync_pos || *sh->timestamp() < last_time ||
                sh->start_checksum_pos() > pos)
               break;
            if (sh->sync_checksum() != 0 &&
                XXH3_64bits(seg->data + sh->start_checksum_pos(),
                            pos + sh->checksum_offset() - sh->start_checksum_pos()) !=
                    sh->sync_checksum())
               break;
            on_sync(pos, sh);
            result.end           = pos + size;
            result.last_sync_pos = pos;
            last_time            = *sh->timestamp();
         }
         pos += size;
      }
      return result;
   }

   /**
    * Find the last valid sync header in a segment by walking the chain backward
    * and verifying checksums. Returns the position of the last valid sync header,
    * or 0 if none found.
    */
   static uint32_t find_last_valid_sync(const mapped_memory::segment* seg)
   {
      uint32_t pos = seg->_last_aheader_pos;
      while (pos > 0)
      {
         auto* ah = reinterpret_cast<const alloc_header*>(seg->data + pos);
         if (ah->type() != header_type::sync_head)
            break;

         auto* sh = reinterpret_cast<const sync_header*>(ah);

         // Verify the sync checksum if present
         if (sh->sync_checksum() != 0)
         {
            auto checksum_size = pos + sh->checksum_offset() - sh->start_checksum_pos();
            auto computed = XXH3_64bits(seg->data + sh->start_checksum_pos(), checksum_size);
            if (computed == sh->sync_checksum())
               return pos;  // valid!

            SAL_WARN("sync checksum mismatch at pos {} in segment, walking backward", pos);
         }
         else
         {
            // No checksum — trust it (checksums were disabled when this was written)
            return pos;
         }

         // Walk backward
         pos = sh->prev_aheader_pos();
      }
      return 0;  // no valid sync header found
   }

   void allocator::recover_from_power_loss()
   {
      SAL_WARN("Power-loss recovery: validating segments and rebuilding state");

      stop_background_threads();

      // Phase 1: Clear all control blocks
      _ptr_alloc.clear_all();

      // Phase 2: Sort segments newest-to-oldest by _provider_sequence
      auto                  num_segs = _block_alloc.num_blocks();
      std::vector<uint32_t> age_index(num_segs);
      for (uint32_t i = 0; i < num_segs; ++i)
         age_index[i] = i;

      std::sort(age_index.begin(), age_index.end(),
                [this](uint32_t a, uint32_t b)
                {
                   return get_segment(segment_number(a))->_provider_sequence >
                          get_segment(segment_number(b))->_provider_sequence;
                });

      // Reset segment provider state
      _mapped_state->_segment_provider.free_segments.reset();
      _mapped_state->_segment_provider.mlock_segments.reset();

      for (uint32_t i = 0; i < num_segs; ++i)
         _mapped_state->_segment_data.set_pinned(segment_number(i), false);

      _mapped_state->_segment_provider.ready_pinned_segments.clear();
      _mapped_state->_segment_provider.ready_unpinned_segments.clear();

      // Phase 3: Validate sync headers, truncate torn tails, collect root info
      // We collect (timestamp, root_index, root_address) from valid sync headers
      struct root_recovery_entry
      {
         usec_timestamp timestamp;
         uint32_t       root_index;
         uint32_t       root_address;
         uint32_t       version_address;
         uint64_t       root_version;
      };
      std::vector<root_recovery_entry> recovered_roots;

      uint32_t                max_provider_seq = 0;
      recovery_location_index location_index(_ptr_alloc.current_max_address_count());
      const auto copy_is_whole = [this](location loc) { return recovery_copy_is_whole(loc); };
      for (auto seg_idx : age_index)
      {
         auto* seg = get_segment(segment_number(seg_idx));

         const bool flushed_only = _recovery.truncate_unsynced_tails;
         if (flushed_only)
         {
            const auto prefix = scan_durable_prefix(
                seg, [&](uint32_t pos, const sync_header* sh)
                {
                   if (auto info = sh->get_root_info())
                   {
                      SAL_WARN("  found root_info in sync header at pos {}: root[{}] = {} ts={}",
                               pos, info->root_index, info->root_address, *sh->timestamp());
                      recovered_roots.push_back({sh->timestamp(), info->root_index,
                                                 info->root_address, info->version_address,
                                                 info->root_version});
                   }
                });
            if (seg->get_alloc_pos() != prefix.end)
            {
               SAL_WARN("segment {}: alloc_pos {} -> {} (flushed prefix)", seg_idx,
                        seg->get_alloc_pos(), prefix.end);
               seg->set_alloc_pos(prefix.end);
            }
            if (seg->_last_aheader_pos != prefix.last_sync_pos)
               seg->_last_aheader_pos = prefix.last_sync_pos;
         }

         if (seg->_provider_sequence == 0 && seg->get_alloc_pos() == 0)
         {
            _mapped_state->_segment_provider.free_segments.set(seg_idx);
            continue;
         }

         if (seg->_provider_sequence > max_provider_seq)
            max_provider_seq = seg->_provider_sequence;

         // Find last valid sync boundary
         uint32_t valid_sync_pos = flushed_only ? 0 : find_last_valid_sync(seg);

         // Determine valid data end.
         // For segments with valid sync headers, we know data up to the sync
         // boundary is consistent. For segments without sync headers (e.g. the
         // active segment that was never synced), we scan up to alloc_pos and
         // rely on individual object checksums to detect corruption.
         uint32_t valid_end = seg->get_alloc_pos();

         // Collect root info from all valid sync headers in this segment
         if (valid_sync_pos > 0)
         {
            uint32_t scan_pos = valid_sync_pos;
            while (scan_pos > 0)
            {
               auto* ah = reinterpret_cast<const alloc_header*>(seg->data + scan_pos);
               if (ah->type() != header_type::sync_head)
                  break;
               auto* scan_sh = reinterpret_cast<const sync_header*>(ah);
               auto  info    = scan_sh->get_root_info();
               if (info)
               {
                  SAL_WARN("  found root_info in sync header at pos {}: root[{}] = {} ver_addr={} ver={} ts={}",
                           scan_pos, info->root_index, info->root_address,
                           info->version_address, info->root_version, *scan_sh->timestamp());
                  recovered_roots.push_back(
                      {scan_sh->timestamp(), info->root_index, info->root_address,
                       info->version_address, info->root_version});
               }
               if (scan_pos == scan_sh->prev_aheader_pos())
                  break;  // prevent infinite loop
               scan_pos = scan_sh->prev_aheader_pos();
            }
         }

         SAL_WARN("segment {}: alloc_pos={} valid_end={} valid_sync_pos={} first_write_pos={}",
                  seg_idx, seg->get_alloc_pos(), valid_end, valid_sync_pos,
                  seg->get_first_write_pos());

         // Truncate: zero data beyond valid_end, update alloc_pos
         if (valid_end < seg->get_alloc_pos())
         {
            SAL_WARN("segment {}: truncating from {} to {} (torn tail)",
                     seg_idx, seg->get_alloc_pos(), valid_end);
            memset(seg->data + valid_end, 0,
                   seg->get_alloc_pos() - valid_end);
            seg->set_alloc_pos(valid_end);
         }

         // Phase 4: Scan validated segment data, rebuild object ID -> location
         auto* obj_ptr = reinterpret_cast<const alloc_header*>(seg->data);
         auto* seg_end = reinterpret_cast<const alloc_header*>(
             seg->data + std::min<uint32_t>(segment_size - mapped_memory::segment_footer_size,
                                            valid_end));

         while (obj_ptr < seg_end && obj_ptr->address() != null_ptr_address)
         {
            if (obj_ptr->size() == 0)
               break;

            if (obj_ptr->type() == header_type::sync_head)
            {
               obj_ptr = obj_ptr->next();
               continue;
            }

            auto  addr = obj_ptr->address();
            auto& cb   = _ptr_alloc.get_or_alloc(addr);

            uint64_t abs_addr =
                uint64_t(seg_idx) * segment_size +
                (reinterpret_cast<const char*>(obj_ptr) - seg->data);
            auto new_loc = location::from_absolute_address(abs_addr);

            if (location_index.should_store(addr, obj_ptr->sequence(), new_loc, copy_is_whole))
            {
               cb.store(control_block_data().set_loc(new_loc).set_ref(1),
                        std::memory_order_relaxed);
            }

            obj_ptr = obj_ptr->next();
         }
      }

      _ptr_alloc.set_next_alloc_sequence(location_index.next_sequence());
      _recovery_passed_over = location_index.passed_over();
      if (_recovery_passed_over != 0)
         SAL_WARN("Recovery passed over {} cop{} that the death of a process left without "
                  "content; the copy before it was taken.",
                  _recovery_passed_over, _recovery_passed_over == 1 ? "y" : "ies");

      // Phase 5: Rebuild roots. The commits of a root are numbered; a commit writes its
      // number both to the root's record in the roots file and into its sync headers. For
      // each root the newest commit known wins: the roots file's, or a sync header's when
      // the file's record is older (the commit's data was flushed and the file was not) or
      // does not check out. The roots file cannot simply be overridden by headers: a header
      // disappears when its segment is compacted and recycled, so the newest header that
      // survives may belong to an older commit than the file records.
      std::sort(recovered_roots.begin(), recovered_roots.end(),
                [](const auto& a, const auto& b) { return a.root_version > b.root_version; });
      std::vector<uint64_t> file_commit(_root_objects->size(), 0);
      for (uint32_t i = 0; i < _root_objects->size(); ++i)
      {
         auto& record  = _root_objects->at(i);
         file_commit[i] = record.version_for(record.load(std::memory_order_relaxed));
      }

      // Track which roots we've already set (first occurrence = newest)
      std::vector<bool> root_set(_root_objects->size(), false);
      uint32_t          roots_recovered = 0;
      for (auto& entry : recovered_roots)
      {
         if (entry.root_index < _root_objects->size() && !root_set[entry.root_index] &&
             entry.root_version > file_commit[entry.root_index])
         {
            // Verify the ptr_address resolves to a real segment object. Offset
            // zero is a valid location, so do not treat loc().cacheline() as a
            // boolean validity check.
            // The newest commit of this root may have cleared it. That is its value: an
            // older commit must not bring the root back.
            if (ptr_address(entry.root_address) == null_ptr_address)
            {
               _root_objects->at(entry.root_index)
                   .store(null_tree_id, entry.root_version, std::memory_order_relaxed);
               root_set[entry.root_index] = true;
               continue;
            }
            auto resolved = resolve(ptr_address(entry.root_address));
            if (resolved.first)
            {
               // MVCC removed: recover root only (version_address is ignored / always null).
               auto recovered_tid = tree_id(ptr_address(entry.root_address));
               _root_objects->at(entry.root_index)
                   .store(recovered_tid, entry.root_version, std::memory_order_relaxed);
               root_set[entry.root_index] = true;
               ++roots_recovered;
               SAL_WARN("recovered root[{}] = {} from a sync header (commit {}, roots file had "
                        "{})",
                        entry.root_index, entry.root_address, entry.root_version,
                        file_commit[entry.root_index]);
            }
         }
      }

      // Roots that no surviving sync header names keep what the roots file says, if that
      // still names an object the segment scan found.
      uint32_t roots_from_file = 0;
      for (uint32_t i = 0; i < _root_objects->size(); ++i)
      {
         if (!root_set[i])
         {
            auto tid = _root_objects->at(i).load(std::memory_order_relaxed);
            if (tid.root != null_ptr_address)
            {
               // Verify the existing root's control block was rebuilt by the segment scan
               auto resolved = resolve(tid.root);
               if (!resolved.first && _recovery.fail_on_unresolved)
                  throw recovery_error("sal: root " + std::to_string(i) +
                                       " names an object that is not in any segment; nothing "
                                       "was freed");
               if (!resolved.first)
               {
                  SAL_WARN("root[{}] = {} from roots file is invalid (no control block), clearing", i, *tid.root);
                  _root_objects->at(i).store(null_tree_id, 0,
                                             std::memory_order_relaxed);
               }
               else
               {
                  root_set[i] = true;  // existing root is valid, keep it
                  ++roots_from_file;
               }
            }
         }
      }


      // Phase 6: Walk all valid roots, recursively retain reachable nodes
      begin_recovery_walk();
      recovery_visit_set visited(_ptr_alloc.current_max_address_count());
      for (uint32_t i = 0; i < _root_objects->size(); ++i)
      {
         auto tid = _root_objects->at(i).load(std::memory_order_relaxed);
         if (tid.root != null_ptr_address)
            recursive_retain_all(tid.root, &visited);
      }

      finish_recovery_walk();
      // Phase 7: Free leaked objects
      _ptr_alloc.release_unreachable();
      if (_recovery.rebuild_segment_metadata)
         rebuild_segment_metadata();

      // Reset segment provider sequence counter
      _mapped_state->_segment_provider._next_alloc_seq.store(max_provider_seq + 1,
                                                              std::memory_order_relaxed);
      _mapped_state->clean_exit_flag.store(false);
      _mapped_state->_read_lock_queue.reset_all_session_locks();

      reset_pool_accounting();
      provider_populate_pinned_segments();
      provider_populate_unpinned_segments();
      if (_recovery.restart_threads)
         start_background_threads();

      SAL_WARN("Power-loss recovery complete. {} roots from sync headers, {} validated from roots file.",
               roots_recovered, roots_from_file);
   }

   allocator_session_number allocator::alloc_session_num()
   {
      return _mapped_state->_session_data.alloc_session_num();
   }

   /**
    * Decays the read bits over time to enable effective
    * estimation of the frequency of reads on nodes, processing
    * regions at a rate that ensures all regions are processed within
    * the cache frequency window.
    *
    * @param thread Reference to the segment_thread running this function
    */
   void allocator::clear_read_bits_loop(segment_thread& thread)
   {
      // Set thread name for sal debug system
      sal::set_current_thread_name("read_bit_decay");

      using namespace std::chrono;
      using namespace std::chrono_literals;

      time_point start_time = high_resolution_clock::now();

      uint64_t last_index =
          _mapped_state->next_clear_read_bit_position.load(std::memory_order_relaxed);

      // Loop until thread should exit (yield returns false)
      while (true)
      {
         // With the read cache off no read sets a bit, so there is nothing to
         // clear: the thread waits and looks again a few times a second (the
         // cache can be turned on while the store is open).
         const bool cache_on =
             __atomic_load_n(&_mapped_state->_config.enable_read_cache, __ATOMIC_RELAXED);
         if (!thread.yield(milliseconds(cache_on ? 10 : 250)))
            break;
         if (!cache_on)
            continue;
         time_point current_time      = high_resolution_clock::now();
         uint32_t   max_address_count = _ptr_alloc.current_max_address_count();
         if (max_address_count == 0)
            continue;
         // (never 0: the divisions below are by the window. set_read_cache_settings
         // refuses 0; a configuration given at open may hold it.)
         uint64_t window_time_sec = std::max<uint64_t>(
             1, __atomic_load_n(&_mapped_state->_config.read_cache_window_sec, __ATOMIC_RELAXED));
         double elapsed_seconds = std::chrono::duration<double>(current_time - start_time).count();

         double elapsed_round     = uint64_t(elapsed_seconds / window_time_sec);
         auto   left_over         = elapsed_seconds - (elapsed_round * window_time_sec);
         auto   left_over_percent = left_over / window_time_sec;

         // tells me where we should be in the address space.
         uint64_t index_percent = left_over_percent * max_address_count;

         // if we should be before the last index percent, then time wrapped around.
         // process to the end of the address space first.
         if (index_percent < last_index)
         {
            for (uint64_t i = last_index; i < max_address_count; ++i)
               _ptr_alloc.get(ptr_address(i % max_address_count)).clear_pending_cache();
            last_index = 0;
         }
         for (uint64_t i = last_index; i < index_percent; ++i)
            _ptr_alloc.get(ptr_address(i % max_address_count)).clear_pending_cache();

         last_index = index_percent;
         _mapped_state->next_clear_read_bit_position.store(last_index, std::memory_order_relaxed);
      }
   }
   /**
    * Responsible for promotingread data to hot cache and
    * reclaiming space from segments with a priority on reclaiming space
    * in the hot cache.
    * 
    * The virtual age of pages in the spmc_buffer needs to be based upon
    * the position of the segment in the buffer so that it loses mlock status
    * in the right order (low priority segments lose mlock first).
    * 
    * - we only munlock if mlocking increased beyond user limit; therefore,
    *   a mlocked segment in the queue will never lose its mlock status. We only
    *   mlock when processing an ack() from the consumer and only for segments that
    *   are not already mlocked... I suppose a consumer could grab an unlocked segment
    * before the provider pushes a locked segment, then when acking we would want to
    *   unlock the segment in the queue and there could be multiple, so giving them
    * a virtual age based upon the buffer position would work well. 
    */
   void allocator::compactor_loop(segment_thread& thread)
   {
      // Set thread name for sal debug system
      sal::set_current_thread_name("compactor");

      // made by start_background_threads
      allocator_session_ptr ses(_compactor_session.exchange(nullptr));
      auto& sesr = *ses;

      /**
       *  The compactor always prioritizes cache, then ram, then
       *  all other segments each loop. It needs to keep data of similar
       *  age together to minimize movement of virtual age of objects.
       */
      if constexpr (debug_compactor)
      {
         using clock = std::chrono::steady_clock;
         uint64_t total_promote_ns = 0, total_pinned_ns = 0, total_unpinned_ns = 0;
         auto     last_report = clock::now();
         uint64_t iterations  = 0;

         while (thread.yield())
         {
            auto t0 = clock::now();
            auto t1 = t0, t2 = t0;
            try
            {
               compactor_promote_rcache_data(sesr);
               t1 = clock::now();
               compact_pinned_segment(sesr, &thread);
               t2 = clock::now();
               compactor_promote_rcache_data(sesr);
               compact_unpinned_segment(sesr, &thread);
               compact_deadest_segments(sesr, &thread);
            }
            catch (const storage_full&)
            {
               usleep(1000);  // no room to copy into; the compactor waits, it does not stop
            }
            catch (const std::system_error&)
            {
               // (the segment file could not be extended, for a reason that is not a
               // full store: allocator::throw_cannot_give. The writers are told; the
               // compactor waits like above.)
               usleep(1000);
            }
            auto t3 = clock::now();

            total_promote_ns += (t1 - t0).count() + (t3 - t2).count();
            total_pinned_ns += (t2 - t1).count();
            total_unpinned_ns += (t3 - t2).count();
            ++iterations;

            auto elapsed = clock::now() - last_report;
            if (elapsed >= std::chrono::seconds(5))
            {
               auto to_ms = [](uint64_t ns) { return ns / 1'000'000; };
               SAL_WARN("compactor: iters={} promote={}ms pinned={}ms unpinned={}ms", iterations,
                        to_ms(total_promote_ns), to_ms(total_pinned_ns), to_ms(total_unpinned_ns));
               total_promote_ns = total_pinned_ns = total_unpinned_ns = 0;
               iterations                                              = 0;
               last_report                                             = clock::now();
            }
         }
      }
      else
      {
         while (thread.yield())
         {
            try
            {
               // The read cache off: nothing of it is done (no queue is looked at,
               // the controller does not tick, no room is asked for).
               const bool cache_on = __atomic_load_n(&_mapped_state->_config.enable_read_cache,
                                                     __ATOMIC_RELAXED);
               if (cache_on)
                  compactor_promote_rcache_data(sesr);
               compact_pinned_segment(sesr, &thread);
               if (cache_on)
                  compactor_promote_rcache_data(sesr);
               compact_unpinned_segment(sesr, &thread);
               compact_deadest_segments(sesr, &thread);
            }
            catch (const storage_full&)
            {
               usleep(1000);  // no room to copy into; the compactor waits, it does not stop
            }
            catch (const std::system_error&)
            {
               // (the segment file could not be extended, for a reason that is not a
               // full store: allocator::throw_cannot_give. The writers are told; the
               // compactor waits like above.)
               usleep(1000);
            }
         }
      }
   }

   /**
    * On a store that cannot grow, space is what is short, not write volume: the
    * configured thresholds (how dead a segment must be to be worth moving) do not apply.
    * Take the deadest segments, whatever they are, as long as moving them gives back at
    * least one whole segment: the 64 deadest must hold a segment's worth of dead space
    * between them (gives_a_segment_back: what one segment holds, so one with nothing
    * live in it is enough). Their live parts go into the compactor's own segments one after
    * another, and each emptied source comes back before the next destination is needed,
    * so two segments of working room are enough for any number of sources.
    *
    * Where the dead space is spread thinner than that (half a MiB a segment), nothing is
    * moved: giving back one segment would mean rewriting more than 2 GiB.
    */
   bool allocator::compact_deadest_segments(allocator_session& ses, const segment_thread* thread)
   {
      if (!_grow_refused.load(std::memory_order_relaxed))
         return false;
      const size_t most       = _deadest_window.load(std::memory_order_relaxed);
      const auto   total_segs = _block_alloc.num_blocks();
      const auto&      seg_data   = _mapped_state->_segment_data;
      std::vector<std::pair<uint32_t, segment_number>> dead;  // (freed bytes, segment)
      try
      {
         dead.reserve(total_segs);
      }
      catch (...)
      {
         return false;
      }
      // (sal::qualifies decides here too: the clause for a store that cannot grow)
      const compact_thresholds thresholds = compact_thresholds::for_deadest_pass();
      const uint64_t           now_ms     = *get_current_time_msec();
      for (segment_number i{0}; i < total_segs; ++i)
      {
         const auto freed = seg_data.get_freed_space(i);
         if (qualifies(i, freed, seg_data.get_flags_acquire(i), now_ms, thresholds))
            dead.emplace_back(uint32_t(freed), i);
      }
      const size_t n = std::min(most, dead.size());
      std::partial_sort(dead.begin(), dead.begin() + n, dead.end(),
                        [](const auto& a, const auto& b) { return a.first > b.first; });
      uint64_t sum = 0;
      for (size_t i = 0; i < n; ++i)
         sum += dead[i].first;
      if (sum < gives_a_segment_back)
         return false;
      for (size_t i = 0; i < n; ++i)
      {
         if (thread && thread->get_stop_flag().load(std::memory_order_relaxed))
            return false;
         compact_segment(ses, dead[i].second, thread);
      }
      return true;
   }
   /**
    * Dedicated release thread loop — processes deferred object releases from all
    * session release queues.  Uses fine-grained read locks so the compactor can
    * continue recycling segments between individual releases.
    *
    * For each object: lock → dereference → type_ops.destroy (cascades children
    * back to queue or processes inline if full) → unlock → record_freed_space
    * → free control block.
    */
   bool allocator::apply_posted_releases(allocator_session& ses)
   {
      std::vector<ptr_address> q;
      {
         std::lock_guard g(_post_release_mx);
         q.swap(_post_release_q);
      }
      for (ptr_address adr : q)
      {
         ses.release(adr);
         SAL_CRASH_POINT("release_thread:posted_applied");
         _release_steps.fetch_add(1, std::memory_order_release);
         _post_release_pending.fetch_sub(1, std::memory_order_release);
      }
      return !q.empty();
   }

   // Releases still queued when the release thread stops would otherwise be forgotten: the
   // queues are process state, reset by the next open, and a clean close runs no recovery.
   // Finish them here so a clean close leaves nothing leaked.
   void allocator::drain_releases_stopped()
   {
      auto        ses = create_session();
      auto&       sesr = *ses;
      ptr_address read_ids[1024];
      for (bool work = true; work;)
      {
         work = apply_posted_releases(sesr);
         for (uint32_t snum = 0; snum < _mapped_state->_session_data.session_capacity(); ++snum)
         {
            auto& rqueue =
                _mapped_state->_session_data.release_queue(allocator_session_number(snum));
            while (auto num_loaded = rqueue.pop(read_ids, 1024))
            {
               work = true;
               for (uint32_t i = 0; i < num_loaded; ++i)
               {
                  sesr.retain_read_lock();
                  sesr.final_release(read_ids[i]);
                  sesr.release_read_lock();
                  SAL_CRASH_POINT("close:queued_release_done");
               }
            }
         }
      }
   }

   void allocator::release_loop(segment_thread& thread)
   {
      sal::set_current_thread_name("release");

      // made by start_background_threads
      allocator_session_ptr ses(_release_session.exchange(nullptr));
      auto& sesr = *ses;

      ptr_address read_ids[1024];
      while (thread.yield())
      {
         apply_posted_releases(sesr);  // sessionless cross-thread releases (Dan's release queue)
         for (uint32_t snum = 0; snum < _mapped_state->_session_data.session_capacity(); ++snum)
         {
            auto& rqueue =
                _mapped_state->_session_data.release_queue(allocator_session_number(snum));
            // Popped entries leave the queue's usage() immediately, but they are NOT done:
            // publish them as in-flight so total_pending_releases() (the drain predicate)
            // stays non-zero until each entry's destroy cascade has actually completed.
            // Claim BEFORE the pop (a poller must never observe usage already decremented
            // while in-flight still reads 0), then correct to the real batch size.
            _release_in_flight.store(1, std::memory_order_release);
            _release_steps.fetch_add(1, std::memory_order_release);
            auto num_loaded = rqueue.pop(read_ids, 1024);
            _release_in_flight.store(num_loaded, std::memory_order_release);
            if (num_loaded)
               SAL_CRASH_POINT("release_thread:popped");
            for (uint32_t i = 0; i < num_loaded; ++i)
            {
               // Fine-grained read lock prevents the compactor from recycling
               // the segment we're reading from during dereference + destroy.
               // The lock is nested, so recursive final_release calls through
               // type_ops.destroy (when the queue is full) stay protected.
               sesr.retain_read_lock();
               sesr.final_release(read_ids[i]);
               sesr.release_read_lock();
               SAL_CRASH_POINT("release_thread:released_one");
               // (the step first: a reader that sees the lower count sees the step too)
               _release_steps.fetch_add(1, std::memory_order_release);
               _release_in_flight.store(num_loaded - i - 1, std::memory_order_release);
            }
         }
      }
   }

   /**
    * For each session, pop up to 1024 objects from the read cache 
    * and promote them to the active segment
    * 
    * All queues are empty when this method returns false.
    * 
    * @return true if there may be more work to do, false otherwise
    */
   bool allocator::compactor_promote_rcache_data(allocator_session& ses)
   {
      bool        more_work = false;
      // the settings changed: nothing measured under the old ones counts
      if (_cache_restart.exchange(false, std::memory_order_relaxed))
         _mapped_state->_cache_difficulty_state.compactor_restart();
      ptr_address read_ids[1024];
      uint64_t    oldest_hot_vage = uint64_t(-1);
      uint64_t    newest_hot_vage = 0;
      std::vector<ptr_address> pending_storage;
      try
      {
         pending_storage.reserve(passive_relocation_release_capacity);
      }
      catch (...)
      {
         return false;
      }

      {
         // Guarded snapshot-read: the provider thread mutates mlock_segments concurrently
         // (update_segment_pinned_state); iterating it unlocked torn the bitmap.
         std::lock_guard<std::mutex> g(_mlock_segments_mx);
         for (auto seg : _mapped_state->_segment_provider.mlock_segments)
         {
            const auto vage = _mapped_state->_segment_data.get_vage(segment_number(seg));
            if (vage == 0)
               continue;
            oldest_hot_vage = std::min(oldest_hot_vage, vage);
            newest_hot_vage = std::max(newest_hot_vage, vage);
         }
      }

      auto demote_pressure_ppm = [&](segment_number seg) -> uint32_t {
         if (oldest_hot_vage == uint64_t(-1) || newest_hot_vage <= oldest_hot_vage)
            return 0;
         const auto source_vage = _mapped_state->_segment_data.get_vage(seg);
         if (source_vage <= oldest_hot_vage)
            return 1'000'000;
         if (source_vage >= newest_hot_vage)
            return 0;
         return uint32_t((__uint128_t(newest_hot_vage - source_vage) * 1'000'000ull) /
                         (newest_hot_vage - oldest_hot_vage));
      };

      auto accept_hot_refresh = [](uint64_t random, uint32_t pressure_ppm) -> bool {
         if (pressure_ppm >= 1'000'000)
            return true;
         if (pressure_ppm == 0)
            return false;
         const auto sample = uint32_t((__uint128_t(random) * 1'000'000ull) >> 64);
         return sample < pressure_ppm;
      };

      // iterate over all sessions and not just the allocated ones
      // to avoid the race condition where a session is deallocated
      // before the queue is processed. The queue belongs to the
      // allocator, not the session.
      for (uint32_t snum = 0; snum < _mapped_state->_session_data.session_capacity(); ++snum)
      {
         auto& rcache = _mapped_state->_session_data.rcache_queue(allocator_session_number(snum));
         // A batch copies at most 1024 objects of max_cacheable_object_size. On a store
         // that has no room for that, promotion waits: the entries stay queued.
         if (!ses.try_ensure_background_space(1024ull * max_cacheable_object_size * 2))
         {
            if (rcache.usage() > 0)
               _background_deferrals.fetch_add(1, std::memory_order_relaxed);
            return more_work;
         }
         // only process up to 1024 objects so that we can yield to
         // other tasks the compactor is doing without too much delay
         auto num_loaded = rcache.pop(read_ids, 1024);

         more_work |= rcache.usage() > 0;

         for (uint32_t i = 0; i < num_loaded; ++i)
         {
            auto state   = ses.lock();  // read only lock
            auto addr    = read_ids[i];
            auto obj_ref = ses.get_ref<alloc_header>(addr);
            // reads the relaxed cached load of the location
            auto start_loc = obj_ref.loc();
            const bool source_was_pinned =
                _mapped_state->_segment_data.is_pinned(start_loc.segment());

            // when the object is freed and reallocated, the pending cache
            // bit is cleared, so we need to make sure the bit is set before
            // we assume we are still referencing the same object.
            if (not obj_ref.control().try_end_pending_cache())
               continue;

            // before we even consider reading this pointer, we need to make
            // sure that the location is read-only....
            if (not is_read_only(start_loc))
               continue;

            assert(obj_ref->address() == addr);
            const uint32_t source_demote_pressure =
                source_was_pinned ? demote_pressure_ppm(start_loc.segment()) : 0;
            if (source_was_pinned &&
                not accept_hot_refresh(ses.get_random() ^ uint64_t(*addr),
                                       source_demote_pressure))
            {
               _mapped_state->_cache_difficulty_state.compactor_skip_young_hot_bytes(
                   obj_ref->size(), source_demote_pressure);
               continue;
            }

            const auto& ops = type_ops(obj_ref.obj());
            auto        compact_size = ops.compact_size(obj_ref.obj());

            // The copy is made behind the allocation position and published when it is
            // whole (see compact_segment's try_copy_node for why).
            auto [new_loc, new_header] = ses.reserve_copy<alloc_header>(
                compact_size, get_current_time_msec(), obj_ref->type(), obj_ref->address_seq());

            pending_release_list pending_releases(pending_storage);
            ops.passive_compact_to(obj_ref.obj(), new_header, pending_releases);

            if (config_update_checksum_on_compact())
               if (not type_ops(new_header).has_checksum(new_header))
                  type_ops(new_header).update_checksum(new_header);

            if (pending_releases.failed())
               continue;  // never published: the next allocation overwrites it

            ses.publish_copy(new_header, compact_size);

            /// if the location hasn't changed then we are good to go
            ///     - and the objeect is still valid ref count
            if (obj_ref.control().cas_move(start_loc, new_loc))
            {
               const bool destination_is_pinned =
                   _mapped_state->_segment_data.is_pinned(new_loc.segment());
               _mapped_state->_cache_difficulty_state.compactor_promote_bytes(
                   obj_ref->size(), source_was_pinned, destination_is_pinned,
                   source_demote_pressure);
               ses.record_freed_space(obj_ref.obj(), "compactor_promote_move");
               add_compactor_bytes_copied(new_header->size());
               release_pending_relocation_refs(ses, pending_releases);
            }
            else
            {
               if (not ses.unalloc(compact_size))
                  ses.record_freed_space(new_header, "compactor_promote_unalloc_failed");
            }
         }
      }
      _mapped_state->_cache_difficulty_state.compactor_promote_bytes(0);
      return more_work;
   }

   /**
    * We want to compact pinned segments that have enough free space that
    * it is worth the cost of copying the non-empty data to a new segment. 
    * 
    * This data is in RAM and therefore not causing wear on the SSD. The
    * copy will cause contention on the node_meta objects as they move, and
    * will consume some memory bandwidth. 
    * 
    * Overall performance is based upon the % of data in memory and limiting
    * the number of SSD IO operations.  
    */
   bool allocator::compact_pinned_segment(allocator_session& ses, const segment_thread* thread)
   {
      auto total_segs = _block_alloc.num_blocks();

      // The most segments a pass moves; which ones: threshold_lists
      constexpr int      N = 16;
      threshold_lists<N> lists;

      const auto& seg_data = _mapped_state->_segment_data;
      // The thresholds as they are now: loaded at each pass, never kept between passes
      // (set_compact_thresholds). sal::qualifies decides, as it does for health().
      const compact_thresholds thresholds = compact_thresholds_now().for_threshold_pass();
      const uint64_t           now_ms     = *get_current_time_msec();
      for (segment_number i{0}; i < total_segs; ++i)
      {
         const uint32_t flags = seg_data.get_flags_acquire(i);  // (acquire: see may_compact)
         if (not(flags & mapped_memory::segment_meta::pinned))
            continue;
         const auto freed_space = seg_data.get_freed_space(i);
         if (not qualifies(i, freed_space, flags, now_ms, thresholds))
            continue;

         int64_t vage = seg_data.get_vage(i);
         lists.add(i, freed_space, vage);
      }
      // (the gate: the segments that are moved give back a whole segment between them)
      const auto moved = lists.moved();
      if (not moved.segments)
      {
         usleep(1000);
         return false;
      }

      for (size_t i = 0; i < moved.count; ++i)
      {
         if (thread && thread->get_stop_flag().load(std::memory_order_relaxed))
            return false;
         compact_segment(ses, (*moved.segments)[i].first.seg, thread);
      }
      return lists.listed() != N;
   }

   bool allocator::compact_unpinned_segment(allocator_session& ses, const segment_thread* thread)
   {
      auto total_segs = _block_alloc.num_blocks();

      // The most segments a pass moves; which ones: threshold_lists
      constexpr int      N = 8;
      threshold_lists<N> lists;

      const auto& seg_data = _mapped_state->_segment_data;

      // Debug counters — compiled out unless debug_compactor is set
      uint32_t not_compactable = 0, pinned_count = 0, below_threshold = 0;
      uint32_t nc_active = 0, nc_pending = 0, nc_free = 0, nc_queued = 0, nc_zero = 0;

      // The thresholds as they are now: loaded at each pass, never kept between passes
      // (set_compact_thresholds). sal::qualifies decides, as it does for health().
      const compact_thresholds thresholds = compact_thresholds_now().for_threshold_pass();
      const uint64_t           now_ms     = *get_current_time_msec();
      for (segment_number i{0}; i < total_segs; ++i)
      {
         const auto     freed_space = seg_data.get_freed_space(i);
         const uint32_t f           = seg_data.get_flags_acquire(i);  // (see may_compact)
         const bool     is_pinned   = f & mapped_memory::segment_meta::pinned;
         if (is_pinned or not qualifies(i, freed_space, f, now_ms, thresholds))
         {
            if constexpr (debug_compactor)
            {
               if (not mapped_memory::segment_meta::may_compact(f))
               {
                  ++not_compactable;
                  if (f & 0x04) ++nc_active;
                  else if (f & 0x08) ++nc_pending;
                  else if (f & 0x10) ++nc_free;
                  else if (f & 0x20) ++nc_queued;
                  else if (f == 0) ++nc_zero;
               }
               else if (is_pinned)
                  ++pinned_count;
               else
                  ++below_threshold;
            }
            continue;
         }

         int64_t vage = seg_data.get_vage(i);
         lists.add(i, freed_space, vage);
      }
      // (the gate: the segments that are moved give back a whole segment between them)
      const auto moved = lists.moved();
      if (not moved.segments)
      {
         if constexpr (debug_compactor)
         {
            static auto last_log = std::chrono::steady_clock::now();
            auto        now      = std::chrono::steady_clock::now();
            if (now - last_log >= std::chrono::seconds(5))
            {
               SAL_WARN(
                   "compact_unpinned: no work — segs={} nc={} (active={} pending={} free={} queued={} zero={}) pinned={} below_thresh={} qualifying={} potential_free={}KB",
                   total_segs, not_compactable, nc_active, nc_pending, nc_free, nc_queued, nc_zero,
                   pinned_count, below_threshold, lists.listed(), moved.holds / 1024);
               last_log = now;
            }
         }
         usleep(1000);
         return false;
      }

      // configure the session to not allocate from the pinned segments
      for (size_t i = 0; i < moved.count; ++i)
      {
         if (thread && thread->get_stop_flag().load(std::memory_order_relaxed))
            return false;
         compact_segment(ses, (*moved.segments)[i].first.seg, thread);
      }

      return lists.listed() != N;
   }

   void allocator::compact_segment(allocator_session& ses,
                                   segment_number     seg_num,
                                   const segment_thread* thread)
   {
      //      SAL_ERROR("compact_segment: {:L}", seg_num);
      auto        state = ses.lock();
      const auto* s     = get_segment(seg_num);
      const auto* shead = (const mapped_memory::segment*)s;
      SAL_CRASH_POINT("compact:begin");

      // Runtime guard (not just assert, which is gone in release): only ever
      // walk a segment the writer has frozen. A non-read-only segment may still
      // be receiving the writer's set_alloc_pos, and walking it with a stale or
      // torn alloc_pos runs the alloc_header chain past the live region into
      // uninitialized bytes — manufacturing a garbage ptr_address that faults
      // (SIGBUS) in get_ref. Observed on Silkworm startup.
      if (not shead->is_read_only())
      {
         SAL_ERROR("compact_segment: segment {} not read-only; skipping", seg_num);
         return;
      }

      // collect the range we will be iterating over. get_alloc_pos_acquire()
      // pairs with set_alloc_pos's release store: it observes the writer's final,
      // complete alloc_pos (establishing happens-before — no torn/stale read).
      const auto* send = reinterpret_cast<const alloc_header*>(
          shead->data +
          std::min<uint32_t>(shead->end_pos(), shead->get_alloc_pos_acquire()));

      // cast the start to first object_header
      const alloc_header* foo = (const alloc_header*)(shead);

      std::vector<ptr_address> pending_storage;
      try
      {
         pending_storage.reserve(passive_relocation_release_capacity);
      }
      catch (...)
      {
         return;
      }

      // Compaction needs room to make room: the copies of what this segment still holds
      // go into the compactor's own segment, and into one more when that fills. The
      // compactor is promised that one before it starts (the last
      // compactor_reserve_segments of a store that cannot grow are kept for it alone);
      // without it the segment is left for a later pass. Nothing has been touched.
      {
         const uint64_t live =
             segment_size - std::min<uint64_t>(segment_size,
                                               _mapped_state->_segment_data.get_freed_space(seg_num));
         // (A segment with nothing live in it needs no room at all: it must come back
         // even when the store has not one segment to promise. Should the count be off
         // and an object turn up, its copy is refused below and the segment is left.)
         const bool nothing_live = live <= mapped_memory::segment_footer_size;
         if (!nothing_live &&
             !ses.try_ensure_background_space(std::min<uint64_t>(
                 allocator_session::fresh_allocation_capacity, live + 1024 * 1024)))
         {
            _background_deferrals.fetch_add(1, std::memory_order_relaxed);
            usleep(1000);
            return;
         }
      }

      // Set when a live object could not be moved out (it failed its checksum, or the
      // references its move gives up did not fit): the segment still holds it and must not
      // be handed out again.
      bool left_behind = false;

      // define a lambda to help copy nodes and facilitate early exit
      auto try_copy_node = [&](const alloc_header* nh, msec_timestamp vage)
      {
         // skip anything that has been freed
         auto obj_ref = ses.get_ref<alloc_header>(nh->address());
         if (obj_ref.ref() == 0)
            return;  // object was freed
         if (obj_ref.obj() != nh)
            return;  // object was moved;
         // Verify checksum — on failure, halt writes rather than crashing
         if (config_validate_checksum_on_compact())
         {
            if (type_ops(nh).has_checksum(nh) and not type_ops(nh).verify_checksum(nh))
            {
               SAL_ERROR("corruption detected: obj {} size: {} checksum: {:x} expected: {:x}",
                         nh->address(), nh->size(), nh->checksum(), nh->calculate_checksum());
               signal_corruption();
               left_behind = true;
               return;  // don't touch corrupt data
            }
         }

         const auto& ops = type_ops(nh);

         /// acquires the modify lock on the segment, we must release it
         auto compact_size = ops.compact_size(nh);
         // The copy's header carries the live object's address and sequence. A rebuild
         // of the control blocks from the segments (recover(), and a power-loss recovery
         // that keeps unsynced tails) takes, of two copies of one sequence, the one in
         // the newer segment: this one. So the copy is made BEHIND the destination's
         // allocation position, which is as far as recovery scans, and the position is
         // advanced over it only when header, content and checksum are all there. (It
         // was advanced first: a process that died before the content was written left a
         // header in front of zeros, and a later recover() read those for the object.)
         // The same bytes are written in the same order; only the store of the position
         // moved. The control block is repointed after that, as before.
         auto [loc, head] = ses.reserve_copy<alloc_header>(compact_size, vage, nh->type(),
                                                           nh->address_seq());
         SAL_CRASH_POINT("compact:destination_allocated");
         pending_release_list pending_releases(pending_storage);
         ops.passive_compact_to(nh, head, pending_releases);
         SAL_CRASH_POINT("compact:copied");
         // update checksum if needed, because the user may
         // have used config::update_checksum_on_upsert = false
         // to get better user performance and offload the checksum
         // work to the compaction thread.
         if (config_update_checksum_on_compact())
            if (not type_ops(head).has_checksum(head))
               type_ops(head).update_checksum(head);

         if (pending_releases.failed())
         {
            // (never published: there is nothing to give back; the next allocation
            // overwrites it)
            left_behind = true;
            return;
         }

         ses.publish_copy(head, compact_size);
         SAL_CRASH_POINT("compact:before_redirect");
         if (obj_ref.control().cas_move(obj_ref.loc(), loc))
         {
            SAL_CRASH_POINT("compact:redirected");
#if PSITRI_DEEP_INVARIANTS
            // Diagnostic: the cas succeeded against the LIVE control, but every
            // guard above ran on the smart_ref's CACHED snapshot. If the source
            // bytes are no longer a live allocation, dump the full state before
            // the tracker's fatal verify fires inside record_freed_space.
            if (!sal::debug::free_range_tracker::instance().is_live_start(obj_ref.obj()))
            {
               const auto cur = obj_ref.control().load(std::memory_order_relaxed);
               SAL_ERROR(
                   "MOVE-OF-DEAD: nh={} nh->address={} nh->size={} nh->type={} "
                   "snapshot(ref={} loc_cl={}) current(ref={} loc_cl={}) dest_cl={}",
                   (const void*)nh, *nh->address(), nh->size(), (int)nh->type(),
                   obj_ref.ref(), obj_ref.loc().cacheline(), (uint32_t)cur.ref,
                   cur.loc().cacheline(), loc.cacheline());
            }
#endif
            ses.record_freed_space(obj_ref.obj(), "compactor_segment_move");
            add_compactor_bytes_copied(head->size());
            SAL_CRASH_POINT("compact:source_space_freed");
            release_pending_relocation_refs(ses, pending_releases);
         }
         else
         {
            if (not ses.unalloc(head->size()))
               ses.record_freed_space(head, "compactor_segment_unalloc_failed");
         }
      };  /// end try_copy_node lambda

      msec_timestamp src_vage(s->age_accumulator.average());
      // A stop is obeyed before a segment is begun, not inside it. Begun, the segment
      // is walked to its end: the segment this session took for its copies is then
      // paid for by the one that comes back. Left in the middle, the copies made so
      // far held a segment and nothing had come back for it: one free segment fewer
      // for every stop that came just then, until a later pass ran to its end, and on
      // a store with one free segment and no room there was no later pass
      // (gofractally/psitri#69). So a stop waits for what is left of one segment's
      // copy, and for its sync. (Nothing has been taken for this segment here: at most
      // the promise of one, which the end of the session gives back. An error in the
      // middle still leaves the segment partly copied, as it did.)
      if (thread && thread->get_stop_flag().load(std::memory_order_relaxed))
         return;
      try
      {
         while (foo < send)
         {
            if (foo->size() < sizeof(alloc_header)) [[unlikely]]
            {
               // Not a chain of objects (a damaged segment): nothing behind this point
               // can be found. With a size of 0 the walk stood at this header for ever;
               // a stop ended it while the flag was read in this loop, and a close
               // would now wait without end. What lies behind stays where it is, and
               // the segment is set aside until a recovery rebuilds the segment
               // states: as for an object that could not be moved, and as the Rust
               // engine does at such a header.
               SAL_ERROR("compact_segment: segment {}: a header of size {} at offset {}; "
                         "the walk ends there",
                         seg_num, foo->size(),
                         uint64_t(reinterpret_cast<const char*>(foo) -
                                  reinterpret_cast<const char*>(shead)));
               left_behind = true;
               break;
            }
            if (foo->type() == header_type::sync_head)
               src_vage = msec_timestamp(
                   *reinterpret_cast<const sync_header*>(foo)->timestamp() / 1000);
            else  // foo is a node_header
               try_copy_node(foo, src_vage);
            assert(foo != foo->next());
            foo = foo->next();
         }
      }
      catch (const storage_full&)
      {
         // The promised segment did not materialise (the disk filled after the promise).
         // It was refused before the object's copy was allocated, so nothing is half
         // moved: what was moved is moved, the rest stays in this segment, which is
         // left as it is (compactable, not recycled) for a later pass.
         usleep(1000);
         return;
      }
      catch (const std::system_error&)
      {
         // The same when the file could not be extended for another reason (an I/O
         // error): refused at the same place, nothing half moved.
         usleep(1000);
         return;
      }

      // TODO: now we need to mark everything thus far in the compacted segment as read only,
      // to prevent any accidential modifications. The source was read only, so the
      // destination should be as well.

      // Sync the compacted segment. Use checksum_on_compact to control whether
      // the segment-level checksum is written — independent of checksum_on_commit
      // which only applies to user write paths.
      {
         auto compact_cfg = _mapped_state->_config;
         compact_cfg.checksum_on_commit = compact_cfg.checksum_on_compact;
         SAL_CRASH_POINT("compact:all_moved");
         ses.sync(_mapped_state->_config.sync_mode, compact_cfg);
         SAL_CRASH_POINT("compact:destination_synced");
      }

      // ensures that the segment will not get selected for compaction again until
      // after it is reused by the provider thread.
      _mapped_state->_segment_data.added_to_read_lock_queue(seg_num);
      SAL_CRASH_POINT("compact:source_pending");

      if (left_behind)
      {
         // The state just set keeps the compactor from choosing the segment again; not
         // queueing it keeps the provider from reusing it. It stays as it is, with the
         // object nothing could move, until recovery rebuilds the segment states.
         SAL_ERROR("segment {} keeps an object the compactor could not move; it will not be "
                   "recycled",
                   seg_num);
         return;
      }

      // only one thread can move the end_ptr or this will break
      // std::cerr<<"done freeing end_ptr: " << _mapped_state->end_ptr.load() <<" <== " << seg_num <<"\n";

      //   ARBTRIE_DEBUG("pushing recycled segment: ", seg_num);
      _mapped_state->_read_lock_queue.push_recycled_segment(seg_num);
      SAL_CRASH_POINT("compact:source_queued");
   }

   // called when a segment is being prepared for use by the provider thread
   void allocator::disable_segment_write_protection(segment_number seg_num)
   {
      auto seg = get_segment(seg_num);
      // Make the segment read-write accessible
      if (mprotect(seg, segment_size, PROT_READ | PROT_WRITE) != 0) [[unlikely]]
         SAL_WARN("mprotect error({}) {}", errno, strerror(errno));

      // reset the first writable page to 0, so everyone knows it is safe
      seg->_first_write_pos = 0;
   }

   seg_alloc_dump allocator::dump() const
   {
      seg_alloc_dump result;

      auto total_segs       = _block_alloc.num_blocks();
      result.total_segments = total_segs;

      // Get count of segments in the mlock_segments bitmap
      result.mlocked_segments_count = _mapped_state->_segment_provider.mlock_segments.count();
      result.successful_mlock_regions =
          _mapped_state->_segment_provider.successful_mlock_regions.load(
              std::memory_order_relaxed);
      result.failed_mlock_regions =
          _mapped_state->_segment_provider.failed_mlock_regions.load(
              std::memory_order_relaxed);
      result.successful_munlock_regions =
          _mapped_state->_segment_provider.successful_munlock_regions.load(
              std::memory_order_relaxed);
      result.failed_munlock_regions =
          _mapped_state->_segment_provider.failed_munlock_regions.load(
              std::memory_order_relaxed);

      // Get cache difficulty and total promoted bytes
      result.cache_difficulty = _mapped_state->_cache_difficulty_state.get_cache_difficulty();
      result.cache_policy_satisfied_bytes =
          _mapped_state->_cache_difficulty_state.total_cache_policy_satisfied_bytes.load(
              std::memory_order_relaxed);
      result.total_promoted_bytes =
          _mapped_state->_cache_difficulty_state.total_promoted_bytes.load(
              std::memory_order_relaxed);
      result.cache_hot_to_hot_promotions =
          _mapped_state->_cache_difficulty_state.total_hot_to_hot_promotions.load(
              std::memory_order_relaxed);
      result.cache_hot_to_hot_promoted_bytes =
          _mapped_state->_cache_difficulty_state.total_hot_to_hot_promoted_bytes.load(
              std::memory_order_relaxed);
      result.cache_hot_to_hot_demote_pressure_ppm =
          _mapped_state->_cache_difficulty_state.total_hot_to_hot_demote_pressure_ppm.load(
              std::memory_order_relaxed);
      result.cache_hot_to_hot_byte_demote_pressure_ppm =
          _mapped_state->_cache_difficulty_state.total_hot_to_hot_byte_demote_pressure_ppm.load(
              std::memory_order_relaxed);
      result.cache_young_hot_skips =
          _mapped_state->_cache_difficulty_state.total_young_hot_skips.load(
              std::memory_order_relaxed);
      result.cache_young_hot_skipped_bytes =
          _mapped_state->_cache_difficulty_state.total_young_hot_skipped_bytes.load(
              std::memory_order_relaxed);
      result.cache_young_hot_skip_demote_pressure_ppm =
          _mapped_state->_cache_difficulty_state.total_young_hot_skip_demote_pressure_ppm.load(
              std::memory_order_relaxed);
      result.cache_young_hot_skip_byte_demote_pressure_ppm =
          _mapped_state->_cache_difficulty_state
              .total_young_hot_skip_byte_demote_pressure_ppm.load(std::memory_order_relaxed);
      result.cache_cold_to_hot_promotions =
          _mapped_state->_cache_difficulty_state.total_cold_to_hot_promotions.load(
              std::memory_order_relaxed);
      result.cache_cold_to_hot_promoted_bytes =
          _mapped_state->_cache_difficulty_state.total_cold_to_hot_promoted_bytes.load(
              std::memory_order_relaxed);
      result.cache_promoted_to_cold_promotions =
          _mapped_state->_cache_difficulty_state.total_promoted_to_cold_promotions.load(
              std::memory_order_relaxed);
      result.cache_promoted_to_cold_bytes =
          _mapped_state->_cache_difficulty_state.total_promoted_to_cold_bytes.load(
              std::memory_order_relaxed);
      result.cache_target_promoted_bytes_per_s =
          _mapped_state->_cache_difficulty_state.target_promoted_bytes_per_sec();

      // Initialize total non-value nodes counter
      result.total_non_value_nodes = 0;

      // Gather segment information. Only walk segments whose file backing is
      // committed: alloc() bumps num_blocks() before reserve() ftruncate+mmaps
      // the new segment, so num_blocks() can transiently count a segment whose
      // footer page is still beyond EOF — dereferencing it faults (SIGBUS).
      const uint64_t mapped_segs = _block_alloc.mapped_blocks();
      const uint64_t safe_segs   = total_segs < mapped_segs ? total_segs : mapped_segs;
      for (segment_number i{0}; i < safe_segs; ++i)
      {
         auto seg = get_segment(i);

         const auto&                  seg_data    = _mapped_state->_segment_data;
         const auto                   freed_space = seg_data.get_freed_space(i);
         seg_alloc_dump::segment_info seg_info;
         seg_info.segment_num   = i;
         seg_info.freed_percent = int(100 * double(freed_space) / segment_size);
         seg_info.freed_bytes   = freed_space;
         seg_info.freed_objects = 0;
         seg_info.alloc_pos     = seg->get_alloc_pos();
         seg_info.is_pinned     = seg_data.is_pinned(i);
         seg_info.is_read_only  = seg_data.is_read_only(i);
         seg_info.hdr_read_only = seg->is_read_only();
         seg_info.is_finalized  = seg->is_finalized();
         seg_info.is_free       = _mapped_state->_segment_provider.free_segments.test(*i);
         seg_info.bitmap_pinned = _mapped_state->_segment_provider.mlock_segments.test(*i);
         seg_info.age =
             seg->_provider_sequence;  // TODO: rename seg_info.age to seg_info.provider_sequence
                                       /*
         seg_info.read_nodes    = stats.nodes_with_read_bit;
         seg_info.read_bytes    = stats.total_bytes;
         seg_info.vage          = seg_data.get_vage(i);
         seg_info.total_objects = stats.total_objects;
         */

         result.segments.push_back(seg_info);
         result.total_free_space += freed_space;
         //result.total_read_nodes += stats.nodes_with_read_bit;
         //result.total_read_bytes += stats.total_bytes;
      }

      // Gather session information
      result.active_sessions = _mapped_state->_session_data.active_session_count();

      //auto fs = _mapped_state->_session_data.free_session_bitmap();
      for (allocator_session_number i{0}; i < _mapped_state->_session_data.session_capacity(); ++i)
      {
         // Check if this bit is not free (0 bit means in use)
         //if ((fs & (1ull << i)) == 0)
         {
            seg_alloc_dump::session_info session;
            session.session_num   = i;
            auto&    session_lock = _mapped_state->_read_lock_queue.get_session_lock(i);
            uint64_t lock_value   = session_lock.load();
            session.is_locked     = (uint32_t(lock_value) != uint32_t(-1));
            session.read_ptr      = uint32_t(lock_value);

            // Get the total bytes written by this session
            session.total_bytes_written = _mapped_state->_session_data.total_bytes_written(i);

            // Only add sessions with more than 0 bytes written
            if (session.total_bytes_written > 0)
               result.sessions.push_back(session);
         }
      }

      /*
      // Gather pending segments information
      for (auto x = _mapped_state->alloc_ptr.load(); x < _mapped_state->end_ptr.load(); ++x)
      {
         seg_alloc_dump::pending_segment pending;
         pending.index       = x;
         pending.segment_num = _mapped_state->free_seg_buffer[x & (max_segment_count - 1)];
         result.pending_segments.push_back(pending);
      }

      result.alloc_ptr          = _mapped_state->alloc_ptr.load();
      result.end_ptr            = _mapped_state->end_ptr.load();
      result.free_release_count = _id_alloc.free_release_count();
      */

      // Control block stats
      result.control_block_zones    = _ptr_alloc.num_allocated_zones();
      result.control_block_capacity = _ptr_alloc.current_max_address_count();
      {
         auto cb_mlock = _ptr_alloc.get_mlock_stats();
         result.control_block_header_pinned = cb_mlock.header_pinned;
         result.control_block_zone_mlock_success_regions = cb_mlock.zones.successful_regions;
         result.control_block_zone_mlock_failed_regions  = cb_mlock.zones.failed_regions;
         result.control_block_zone_mlock_skipped_regions = cb_mlock.zones.skipped_regions;
         result.control_block_zone_mlock_success_bytes   = cb_mlock.zones.successful_bytes;
         result.control_block_zone_mlock_failed_bytes    = cb_mlock.zones.failed_bytes;
         result.control_block_zone_mlock_skipped_bytes   = cb_mlock.zones.skipped_bytes;
         result.control_block_freelist_mlock_success_regions =
             cb_mlock.free_list.successful_regions;
         result.control_block_freelist_mlock_failed_regions =
             cb_mlock.free_list.failed_regions;
         result.control_block_freelist_mlock_skipped_regions =
             cb_mlock.free_list.skipped_regions;
         result.control_block_freelist_mlock_success_bytes = cb_mlock.free_list.successful_bytes;
         result.control_block_freelist_mlock_failed_bytes  = cb_mlock.free_list.failed_bytes;
         result.control_block_freelist_mlock_skipped_bytes = cb_mlock.free_list.skipped_bytes;
      }

      result.storage = storage();

      // Recycled-segments queue state
      result.recycled_queue_depth    = _mapped_state->_read_lock_queue.recycled_queue_depth();
      result.recycled_queue_capacity = _mapped_state->_read_lock_queue.recycled_queue_capacity();

      return result;
   }

   //-----------------------------------------------------------------------------
   // Segment Provider Thread Methods
   //-----------------------------------------------------------------------------

   /**
    * Process segments that have been recycled and are available to be reused
    * This is called before allocating a new segment in the provider loop
    */
   void allocator::provider_process_recycled_segments()
   {
      auto& provider_state = _mapped_state->_segment_provider;

      // Process all available recycled segments
      segment_number segs[256];
      while (auto available = _mapped_state->_read_lock_queue.available_to_pop())
      {
         int popped = _mapped_state->_read_lock_queue.pop_recycled_segments(
             segs, int(std::min<uint32_t>(available, std::size(segs))));
         // Set the recycled segment in the free_segments bitset and punch
         // holes to release disk space and commit charge immediately.
         for (int i = 0; i < popped; ++i)
         {
            SAL_CRASH_POINT("provider:recycled_taken");
            // While the store cannot grow, a segment that comes back keeps its
            // blocks: giving them to the filesystem would mean asking for them
            // again, from a disk that may have none, before the segment can be
            // written.
            // Nor while the store holds fewer spare segments than it keeps
            // (spare_segment_level): this one is the next of them.
            const bool punched =
                !_grow_refused.load(std::memory_order_relaxed) &&
                _seg_avail.load(std::memory_order_acquire) >= int64_t(spare_segment_level()) &&
                _block_alloc.punch_hole(block_allocator::block_number(*segs[i]));
            SAL_CRASH_POINT("provider:recycled_emptied");
            provider_state.free_segments.set(*segs[i]);
            SAL_CRASH_POINT("provider:recycled_bit_set");
            _mapped_state->_segment_data.added_to_free_segments(segs[i]);
            provider_set_backing(segs[i], punched ? backing_no : backing_yes);
            if (punched)
               ++_free_unbacked;
            else
            {
               ++_free_backed;
               _seg_avail.fetch_add(1, std::memory_order_release);
            }
            SAL_CRASH_POINT("provider:recycled_freed");
         }
      }
   }

   std::optional<segment_number> allocator::find_first_free_and_pinned_segment()
   {
      auto& provider_state = _mapped_state->_segment_provider;
      for (auto seg : provider_state.free_segments)
      {
         if (provider_state.mlock_segments.test(seg) &&
             (seg >= _backing.size() || _backing[seg] == backing_yes))
            return segment_number(seg);
      }
      return std::nullopt;
   }

   void allocator::provider_set_backing(segment_number seg, uint8_t state)
   {
      if (*seg >= _backing.size())
         _backing.resize(std::max<size_t>(*seg + 1, _backing.size() * 2), backing_yes);
      _backing[*seg] = state;
   }

   // The free map is as the open (or a recovery, or a truncation) left it and nothing is
   // being prepared: start the count of what can be handed out from it. Where the
   // platform gives a recycled segment's storage back to the filesystem, a free segment
   // found here may or may not have its blocks (a store that could not grow kept them,
   // so that it can use them after a restart on a disk that is still full): the
   // filesystem is asked, segment by segment, which it is.
   void allocator::reset_pool_accounting()
   {
      auto& provider_state = _mapped_state->_segment_provider;
      _backing.assign(_block_alloc.num_blocks(), backing_yes);
      _free_backed   = 0;
      _free_unbacked = 0;
      for (auto seg : provider_state.free_segments)
      {
         const bool has = !_block_alloc.reserves_blocks() ||
                          _block_alloc.has_storage(block_allocator::block_number(seg));
         provider_set_backing(segment_number(seg), has ? backing_yes : backing_no);
         (has ? _free_backed : _free_unbacked) += 1;
      }
      const int64_t pool = _free_backed +
                           int64_t(provider_state.ready_pinned_segments.usage()) +
                           int64_t(provider_state.ready_unpinned_segments.usage());
      _seg_avail.store(pool - _seg_promised.load(std::memory_order_relaxed),
                       std::memory_order_release);
      provider_publish_room(evaluate_limits());
   }

   // How many more segments the store could still be given, by anyone: what
   // max_database_size leaves above the file (plus free segments that only need their
   // blocks back), as far as the disk goes when all but the last part of the margin that
   // the reserve may use is left alone. Writers are admitted against this and what
   // exists (claim_segments).
   void allocator::provider_publish_room(const storage_usage& now)
   {
      const uint64_t reserve_bytes = uint64_t(reserve_segments) * segment_size;
      const uint64_t configured    = std::min(now.max_database_size, now.address_space_bytes);
      int64_t room = configured > now.size_bytes
                         ? int64_t((configured - now.size_bytes) / segment_size)
                         : 0;
      room += _free_unbacked;
      if (now.disk_free_known)
      {
         const uint64_t keep =
             now.min_free_disk_space > reserve_bytes ? now.min_free_disk_space - reserve_bytes : 0;
         room = std::min<int64_t>(
             room, now.disk_free_bytes > keep
                       ? int64_t((now.disk_free_bytes - keep) / segment_size)
                       : 0);
      }
      // A filesystem that has just refused a reservation has no room, whatever it
      // reports as free (a quota, a file size limit, blocks held back for root).
      if (_last_reservation_error.load(std::memory_order_relaxed) ||
          _growth_io_error.load(std::memory_order_relaxed))
         room = 0;
      _seg_room.store(room, std::memory_order_release);
      _last_limit_evaluation = std::chrono::steady_clock::now();
      // for health(), which does not ask the filesystem itself
      _health_limit_bytes.store(now.limit_bytes, std::memory_order_relaxed);
      _health_limit_kind.store(
          uint8_t(now.bound == storage_full::bound::disk_space
                      ? health_limit_kind::disk_space
                      : now.max_database_size < sal::max_database_size
                            ? health_limit_kind::configured_size
                            : health_limit_kind::none),
          std::memory_order_relaxed);
   }

   store_health allocator::health() const noexcept
   {
      using meta = mapped_memory::segment_meta;
      store_health h;
      const auto&  state = *_mapped_state;

      h.store_bytes    = _block_alloc.file_size();
      h.limit_bytes    = _health_limit_bytes.load(std::memory_order_relaxed);
      h.limit_kind     = health_limit_kind(_health_limit_kind.load(std::memory_order_relaxed));
      h.cannot_grow    = _grow_refused.load(std::memory_order_relaxed);
      h.prior_shutdown =
          health_prior_shutdown(_health_prior_shutdown.load(std::memory_order_relaxed));

      // The segments' state words. The count is the file's size as this object knows
      // it: metas beyond it are not looked at.
      const uint64_t segs =
          std::min<uint64_t>(h.store_bytes / segment_size, max_segment_count);
      h.segment_count = uint32_t(segs);
      // The compactor's thresholds and its decision (compact_pinned_segment,
      // compact_unpinned_segment): the same loads, the same function.
      const compact_thresholds thresholds = compact_thresholds_now();
      const uint64_t           now_ms     = *get_current_time_msec();
      h.segment_bytes                     = segment_size;
      h.compact_unpinned_threshold_bytes  = thresholds.unpinned_bytes;
      h.compact_pinned_threshold_bytes    = thresholds.pinned_bytes;
      h.address_space_asked_bytes   = state.address_space_asked.load(std::memory_order_relaxed);
      h.address_space_granted_bytes = state.address_space_granted.load(std::memory_order_relaxed);
      h.compactor_bytes_copied      = state.compactor_bytes_copied.load(std::memory_order_relaxed);
      h.max_database_size_bytes     = uint64_t(
          std::max<int64_t>(0, _max_database_size.load(std::memory_order_relaxed)));
      const auto& seg_data = state._segment_data;
      for (uint64_t i = 0; i < segs; ++i)
      {
         const uint32_t flags = seg_data.get_flags(segment_number(uint32_t(i)));
         const uint32_t freed = seg_data.get_freed_space(segment_number(uint32_t(i)));
         h.segments_free      += (flags & meta::free) != 0;
         h.segments_active    += (flags & meta::active) != 0;
         // (a pending segment keeps read_only beside pending: it is counted as pending)
         h.segments_read_only += (flags & (meta::read_only | meta::pending)) == meta::read_only;
         h.segments_pending   += (flags & meta::pending) != 0;
         h.segments_queued    += (flags & meta::queued) != 0;
         h.segments_pinned    += (flags & meta::pinned) != 0;
         if (!(flags & meta::free))
            h.reclaimable_bytes += freed;
         if (qualifies(segment_number(uint32_t(i)), freed, flags, now_ms, thresholds))
            ++h.segments_compactable;
      }

      h.oldest_reader_lag    = state._read_lock_queue.oldest_reader_lag();
      h.recycled_queue_depth = uint32_t(state._read_lock_queue.recycled_queue_depth());
      h.sessions             = state._session_data.active_session_count();
      h.control_block_zones  = _ptr_alloc.num_allocated_zones();

      h.compactor_running = state.compact_thread_state.running.load(std::memory_order_relaxed);
      h.compactor_last_alive_ms =
          state.compact_thread_state.last_alive_time_ms.load(std::memory_order_relaxed);
      if (h.compactor_last_alive_ms != 0)
      {
         const int64_t now = std::chrono::duration_cast<std::chrono::milliseconds>(
                                 std::chrono::system_clock::now().time_since_epoch())
                                 .count();
         h.compactor_heartbeat_age_ms =
             now > h.compactor_last_alive_ms ? uint64_t(now - h.compactor_last_alive_ms) : 0;
      }

      h.bytes_written  = state._session_data.total_bytes_written();
      h.mlock_failures =
          state._segment_provider.failed_mlock_regions.load(std::memory_order_relaxed);
      h.cache_difficulty = state._cache_difficulty_state.get_cache_difficulty();
      if (_session_op_stats)
      {
         _session_op_stats->totals(h.operations);
         _session_op_stats->sync_totals(h.syncs, h.sync_padding_bytes);
      }
      return h;
   }

   uint32_t allocator::health_segments(segment_health* out, uint32_t capacity) const noexcept
   {
      const uint64_t segs = std::min<uint64_t>(
          {_block_alloc.file_size() / segment_size, max_segment_count, uint64_t(capacity)});
      const auto& seg_data = _mapped_state->_segment_data;
      for (uint64_t i = 0; i < segs; ++i)
      {
         out[i].vage  = seg_data.get_vage(segment_number(uint32_t(i)));
         out[i].freed = seg_data.get_freed_space(segment_number(uint32_t(i)));
         out[i].flags = seg_data.get_flags(segment_number(uint32_t(i)));
      }
      return uint32_t(segs);
   }

   void allocator::provider_notify() noexcept
   {
      _provider_events.fetch_add(1, std::memory_order_release);
      _provider_events.notify_all();
   }

   storage_usage allocator::evaluate_limits() const
   {
      storage_usage u;
      u.segment_bytes       = segment_size;
      u.size_bytes          = _block_alloc.file_size();
      u.max_database_size   = uint64_t(
          std::max<int64_t>(0, _max_database_size.load(std::memory_order_relaxed)));
      u.min_free_disk_space = uint64_t(
          std::max<int64_t>(0, _min_free_disk_space.load(std::memory_order_relaxed)));
      u.reserve_segments    = uint32_t(reserve_segments);
      u.blocks_reserved     = _block_alloc.reserves_blocks();
      u.address_space_bytes = address_space_bytes();

      // the configured bound, itself bounded by the address space reserved at open
      const uint64_t configured = std::min(u.max_database_size, u.address_space_bytes);

      // the disk bound
      bool&   disk_known = u.disk_free_known;
      int64_t fake       = _testing_free_disk.load(std::memory_order_acquire);
      if (fake >= 0)
      {
         // [testing] the pretended free space goes down as the file grows from the size
         // it had when the pretence began, as a real filesystem's would
         const uint64_t then  = _testing_free_disk_at_size.load(std::memory_order_relaxed);
         const uint64_t taken = u.size_bytes > then ? u.size_bytes - then : 0;
         u.disk_free_bytes    = uint64_t(fake) > taken ? uint64_t(fake) - taken : 0;
         disk_known           = true;
      }
      else
      {
         struct statvfs vfs;
         int            r;
         do
            r = ::statvfs(_dir.c_str(), &vfs);
         while (r != 0 && errno == EINTR);
         if (r == 0)
         {
            u.disk_free_bytes = uint64_t(vfs.f_bavail) * uint64_t(vfs.f_frsize);
            disk_known        = true;
         }
      }
      uint64_t disk = uint64_t(-1);
      if (disk_known)
         disk = u.size_bytes + (u.disk_free_bytes > u.min_free_disk_space
                                    ? u.disk_free_bytes - u.min_free_disk_space
                                    : 0);
      u.limit_bytes = std::min(configured, disk);
      u.bound       = disk < configured ? storage_full::bound::disk_space
                                        : storage_full::bound::configured_size;
      u.growable_segments =
          u.limit_bytes > u.size_bytes ? (u.limit_bytes - u.size_bytes) / segment_size : 0;
      return u;
   }

   storage_usage allocator::storage() const
   {
      auto u                   = evaluate_limits();
      u.cannot_grow            = _grow_refused.load(std::memory_order_relaxed);
      u.last_reservation_error = _last_reservation_error.load(std::memory_order_relaxed);
      u.available_segments     = _seg_avail.load(std::memory_order_relaxed);
      u.promised_segments      = _seg_promised.load(std::memory_order_relaxed);
      {
         // what claim_segments admits an ordinary write against
         const int64_t avail = std::max<int64_t>(0, u.available_segments);
         const int64_t room  = std::max<int64_t>(0, _seg_room.load(std::memory_order_relaxed));
         u.ordinary_segments_left =
             uint64_t(std::max<int64_t>(0, avail + room - reserve_segments));
         u.ordinary_bytes_left = u.ordinary_segments_left * segment_size;
         u.reserve_bytes_held  = uint64_t(std::min<int64_t>(avail, reserve_segments)) * segment_size;
      }
      {
         // every file of the store (a dozen: one stat each)
         std::error_code ec;
         for (std::filesystem::recursive_directory_iterator it(_dir, ec), end; !ec && it != end;
              it.increment(ec))
         {
            struct stat st;
            if (::stat(it->path().c_str(), &st) != 0 || !S_ISREG(st.st_mode))
               continue;
            u.store_bytes      += uint64_t(st.st_size);
            u.store_disk_bytes += uint64_t(st.st_blocks) * 512;
         }
      }
      u.refusals_inside_writes = _refusals_inside_writes.load(std::memory_order_relaxed);
      u.background_deferrals   = _background_deferrals.load(std::memory_order_relaxed);
      return u;
   }

   // The two threshold bytes of the mapped configuration are loaded and stored as
   // atomics (one byte each, relaxed): the compactor and health() read them while
   // another thread sets them.
   void allocator::set_compact_thresholds(uint32_t unpinned_mb, uint32_t pinned_mb)
   {
      if (unpinned_mb > max_compact_threshold_mb || pinned_mb > max_compact_threshold_mb)
         throw std::invalid_argument(
             "sal: a compaction threshold is 0 to " + std::to_string(max_compact_threshold_mb) +
             " MiB (the segment size); given " + std::to_string(unpinned_mb) + " (unpinned) and " +
             std::to_string(pinned_mb) + " (pinned)");
      if (_read_only)
         throw std::logic_error(
             "sal: the store is open read-only: its configuration cannot be changed");
      auto& cfg = _mapped_state->_config;
      __atomic_store_n(&cfg.compact_unpinned_unused_threshold_mb, uint8_t(unpinned_mb),
                       __ATOMIC_RELAXED);
      __atomic_store_n(&cfg.compact_pinned_unused_threshold_mb, uint8_t(pinned_mb),
                       __ATOMIC_RELAXED);
   }
   void allocator::set_read_cache_settings(const read_cache_settings& settings)
   {
      if (settings.window_sec == 0)
         throw std::invalid_argument("sal: the read cache's window is 0 seconds");
      if (_read_only)
         throw std::logic_error(
             "sal: the store is open read-only: its configuration cannot be changed");
      std::lock_guard<std::mutex> one(_cache_settings_mx);
      if (get_read_cache_settings() == settings)
         return;
      auto& cfg = _mapped_state->_config;
      __atomic_store_n(&cfg.max_pinned_cache_size_mb, settings.pinned_cache_mb, __ATOMIC_RELAXED);
      __atomic_store_n(&cfg.read_cache_window_sec, settings.window_sec, __ATOMIC_RELAXED);
      _mapped_state->_cache_difficulty_state.configure_cache(
          settings.pinned_cache_mb * 1024ULL * 1024ULL, settings.window_sec);
      _cache_restart.store(true, std::memory_order_relaxed);
      __atomic_store_n(&cfg.enable_read_cache, settings.enabled, __ATOMIC_RELAXED);
   }
   allocator::read_cache_settings allocator::get_read_cache_settings() const noexcept
   {
      const auto& cfg = _mapped_state->_config;
      return {__atomic_load_n(&cfg.enable_read_cache, __ATOMIC_RELAXED),
              __atomic_load_n(&cfg.read_cache_window_sec, __ATOMIC_RELAXED),
              __atomic_load_n(&cfg.max_pinned_cache_size_mb, __ATOMIC_RELAXED)};
   }
   allocator::compact_thresholds_mb allocator::get_compact_thresholds() const noexcept
   {
      const auto& cfg = _mapped_state->_config;
      return {__atomic_load_n(&cfg.compact_unpinned_unused_threshold_mb, __ATOMIC_RELAXED),
              __atomic_load_n(&cfg.compact_pinned_unused_threshold_mb, __ATOMIC_RELAXED)};
   }

   uint32_t allocator::prepared_segment_target(bool pinned_queue) const noexcept
   {
      auto level = [this](int queue) {
         return std::max<int32_t>({0, _segment_holders[queue].load(std::memory_order_relaxed),
                                   _queue_waiters[queue].load(std::memory_order_relaxed)});
      };
      int32_t want = level(pinned_queue ? 1 : 0);
      if (pinned_queue && want == 0 && level(0) == 0)
         want = 1;  // the floor: one prepared segment when no session writes
      return uint32_t(std::min<int32_t>(
          want, int32_t(mapped_memory::session_data::session_cap)));
   }

   uint32_t allocator::spare_segment_level() const noexcept
   {
      return uint32_t(reserve_segments) + prepared_segment_target(true) +
             prepared_segment_target(false);
   }

   void allocator::set_storage_limits(int64_t max_database_size,
                                      int64_t min_free_disk_space) noexcept
   {
      // Two independent words, each read whole by the provider when it next looks: no
      // pass sees a limit that was never set. The copy in the mapped configuration is
      // for inspection only.
      _max_database_size.store(max_database_size, std::memory_order_release);
      _min_free_disk_space.store(min_free_disk_space, std::memory_order_release);
      _mapped_state->_config.max_database_size   = max_database_size;
      _mapped_state->_config.min_free_disk_space = min_free_disk_space;
   }

   [[noreturn]] void allocator::throw_storage_full(const char* what_needed) const
   {
      const auto u   = evaluate_limits();
      const int  err = _last_reservation_error.load(std::memory_order_relaxed);
      auto       mib = [](uint64_t b) { return std::to_string(b >> 20) + " MiB"; };
      // A refused reservation is the disk's doing whatever the arithmetic says.
      const auto which = err ? storage_full::bound::disk_space : u.bound;
      std::string msg  = "store full: " + _dir.generic_string() + " cannot give " + what_needed +
                         ": ";
      if (which == storage_full::bound::configured_size)
      {
         if (u.max_database_size <= u.address_space_bytes)
            msg += "the store is " + mib(u.size_bytes) + " and its configured limit " +
                   "(max_database_size) is " + mib(u.max_database_size);
         else
            msg += "the store is " + mib(u.size_bytes) + " and the address space reserved " +
                   "for it when it was opened is " + mib(u.address_space_bytes) +
                   " (max_database_size is " + mib(u.max_database_size) +
                   ": close and reopen the store to use it)";
      }
      else
      {
         msg += "the filesystem has " + mib(u.disk_free_bytes) + " free and " +
                mib(u.min_free_disk_space) + " (min_free_disk_space) are kept free; the store is " +
                mib(u.size_bytes);
         if (err)
            msg += std::string("; reserving blocks for a segment failed: ") + strerror(err);
      }
      msg += "; " + std::to_string(std::max<int64_t>(0, _seg_avail.load())) +
             " segments are free, of which " + std::to_string(reserve_segments) +
             " are kept for removes and compaction";
      throw storage_full(msg, which, u.limit_bytes, u.size_bytes, u.disk_free_bytes,
                         u.min_free_disk_space, err);
   }

   // The store has no segment for a session. Why decides what the session is told: a
   // store that is full says storage_full; a segment file that could not be extended
   // for any other reason (an I/O error, a read-only filesystem, no address space) is
   // not "full", and is reported as the system error it is.
   [[noreturn]] void allocator::throw_cannot_give(const char* what_needed) const
   {
      if (const int io = _growth_io_error.load(std::memory_order_acquire))
         throw std::system_error(io > 0 ? io : EIO, std::generic_category(),
                                 "sal: the segment file of " + _dir.generic_string() +
                                     " could not be extended (this is not a full store)");
      throw_storage_full(what_needed);
   }

   void allocator::provider_record_refusal(const storage_usage& at, int os_error)
   {
      if (os_error)
         _last_reservation_error.store(os_error, std::memory_order_relaxed);
      const bool first = !_grow_refused.exchange(true, std::memory_order_release);
      SAL_CRASH_POINT("provider:growth_refused");
      if (first)
         SAL_WARN("the store cannot grow: size {} MiB, limit {} MiB ({}), filesystem free {} MiB, "
                  "margin {} MiB{}{}",
                  at.size_bytes >> 20, at.limit_bytes >> 20,
                  at.bound == storage_full::bound::disk_space && !os_error ? "disk"
                  : os_error                                               ? "reservation refused"
                                                                           : "max_database_size",
                  at.disk_free_bytes >> 20, at.min_free_disk_space >> 20,
                  os_error ? ": " : "", os_error ? strerror(os_error) : "");
   }

   void allocator::provider_record_io_failure(int os_error, const char* what)
   {
      if (_growth_io_error.exchange(os_error ? os_error : -1, std::memory_order_release) == 0)
         SAL_ERROR("the segment file of {} could not be extended: {}", _dir.generic_string(),
                   what);
   }

   /**
    * One more segment with its storage, from the filesystem: a free segment that needs
    * its blocks back, or a new one at the end of the file. Nothing when the limits do
    * not allow it or the filesystem refuses; why is recorded for the writers. The
    * limits are evaluated here, every time: other programs fill the disk while the
    * store is open.
    *
    * The file never grows past max_database_size. On the disk, growth that only keeps
    * the queues stocked (`for_demand` false) leaves min_free_disk_space alone; growth a
    * writer was admitted for, and growth that keeps the reserve (fewer than
    * reserve_segments segments are nobody's), may take the last reserve_segments' worth
    * of that margin. The admission arithmetic (claim_segments) is what keeps ordinary
    * writes out of the reserve; this only says what the filesystem may be asked for.
    *
    * The segment returned is not in the free map and is counted in _seg_avail.
    */
   std::optional<segment_number> allocator::provider_obtain_storage(bool for_demand)
   {
      auto&      provider_state = _mapped_state->_segment_provider;
      const auto now            = evaluate_limits();
      provider_publish_room(now);

      const uint64_t reserve_bytes = uint64_t(reserve_segments) * segment_size;
      const uint64_t configured    = std::min(now.max_database_size, now.address_space_bytes);
      const int64_t  pool = _free_backed + int64_t(provider_state.ready_pinned_segments.usage()) +
                            int64_t(provider_state.ready_unpinned_segments.usage());
      const bool disk_ordinary = !now.disk_free_known ||
                                 now.disk_free_bytes >= now.min_free_disk_space + segment_size;
      const bool disk_reserve  = now.disk_free_bytes + reserve_bytes >=
                                     now.min_free_disk_space + segment_size &&
                                 now.disk_free_bytes >= segment_size;
      const bool into_margin   = for_demand || pool < reserve_segments;
      const bool disk_ok       = disk_ordinary || (into_margin && disk_reserve);

      auto refuse = [&](storage_full::bound which, int err) {
         auto at  = now;
         at.bound = which;
         if (for_demand)
            _demand_refused.store(true, std::memory_order_release);
         provider_record_refusal(at, err);
         provider_publish_room(now);
         return std::nullopt;
      };
      // What the filesystem's answer to a reservation means: only "no space", "over
      // quota" and "file too large" are a full store.
      auto failed = [&](int err) -> std::optional<segment_number> {
         if (zone_growth_gate::is_full(err))
            return refuse(storage_full::bound::disk_space, err);
         if (for_demand)
            _demand_refused.store(true, std::memory_order_release);
         provider_record_io_failure(err, strerror(err));
         provider_publish_room(now);
         return std::nullopt;
      };
      auto succeeded = [&](segment_number seg) {
         _last_reservation_error.store(0, std::memory_order_relaxed);
         _growth_io_error.store(0, std::memory_order_release);
         _demand_refused.store(false, std::memory_order_release);
         if (disk_ordinary)
            _grow_refused.store(false, std::memory_order_release);
         provider_set_backing(seg, backing_yes);
         _seg_avail.fetch_add(1, std::memory_order_release);
         return seg;
      };

      // 1. A free segment whose storage was given back. It does not make the file
      //    longer: only the disk matters.
      for (auto idx : provider_state.free_segments)
      {
         if (idx >= _backing.size() || _backing[idx] == backing_yes)
            continue;
         if (!disk_ok)
            return refuse(storage_full::bound::disk_space, 0);
         if (int err = _block_alloc.back_blocks(block_allocator::block_number(idx)))
            return failed(err);
         provider_state.free_segments.reset(idx);
         --_free_unbacked;
         return succeeded(segment_number(idx));
      }

      // 2. A new segment at the end of the file.
      if (now.size_bytes + segment_size > configured)
         return refuse(storage_full::bound::configured_size, 0);
      if (!disk_ok)
         return refuse(storage_full::bound::disk_space, 0);
      SAL_CRASH_POINT("provider:growing");
      segment_number seg;
      try
      {
         seg = segment_number(*_block_alloc.alloc().first);
      }
      catch (const std::system_error& e)
      {
         return failed(e.code().value() ? e.code().value() : EIO);
      }
      catch (const std::exception& e)
      {
         // (the new part of the file could not be mapped)
         if (for_demand)
            _demand_refused.store(true, std::memory_order_release);
         provider_record_io_failure(-1, e.what());
         return std::nullopt;
      }
      SAL_CRASH_POINT("provider:file_grown");
      return succeeded(seg);
   }

   /**
    * A segment for one of the ready queues, or nothing when the store has none and may
    * not grow. In order: a free segment that has its storage; (for the pinned queue) one
    * from the other queue; one from the filesystem.
    */
   std::optional<segment_number> allocator::provider_take_segment(bool for_pinned)
   {
      auto& provider_state = _mapped_state->_segment_provider;
      if (for_pinned)
         SAL_CRASH_POINT("provider:take_free");
      else
         SAL_CRASH_POINT("provider:spare_take_free");

      if (_free_backed > 0)
      {
         if (for_pinned)
            if (auto seg = find_first_free_and_pinned_segment())
            {
               provider_state.free_segments.reset(**seg);
               --_free_backed;
               return seg;
            }
         for (auto seg : provider_state.free_segments)
            if (seg >= _backing.size() || _backing[seg] == backing_yes)
            {
               provider_state.free_segments.reset(seg);
               --_free_backed;
               return segment_number(seg);
            }
         _free_backed = 0;  // (the count was ahead of the map)
      }
      if (for_pinned)
         if (auto seg = provider_state.ready_unpinned_segments.try_pop())
            return *seg;
      return provider_obtain_storage(false);
   }

   // Sessions are waiting to be promised more segments than exist (a value of many
   // segments; several writers at once): add them, as free segments with their storage,
   // up to the level asked for or as far as the limits go.
   void allocator::provider_grow_on_demand()
   {
      auto&         provider_state = _mapped_state->_segment_provider;
      const int64_t wanted         = _seg_wanted.exchange(0, std::memory_order_acq_rel);
      for (int added = 0;
           added < 64 && _seg_avail.load(std::memory_order_acquire) < wanted; ++added)
      {
         auto seg = provider_obtain_storage(true);
         if (!seg)
            break;
         SAL_CRASH_POINT("provider:demand_grown");
         provider_state.free_segments.set(**seg);
         _mapped_state->_segment_data.added_unused_to_free_segments(*seg);
         ++_free_backed;
      }
   }

   void allocator::provider_loop(segment_thread& thread)
   {
      // Set thread name for sal debug system
      sal::set_current_thread_name("segment_provider");

      while (thread.yield(std::chrono::milliseconds(1)))
      {
         const bool waited_for = _space_waiters.load(std::memory_order_acquire) != 0;

         // Handle excess mlocked segments
         provider_munlock_excess_segments();

         // Process segments that have been recycled and are available to be reused
         provider_process_recycled_segments();

         provider_populate_pinned_segments();
         provider_populate_unpinned_segments();
         provider_return_surplus_segments();
         provider_keep_spare_segments();
         provider_grow_on_demand();

         // Keep what writers are admitted against no older than a quarter second, or
         // than this pass when one is waiting (the disk fills and empties without the
         // store growing); and a store that could not grow finds out here when it can.
         if (waited_for || std::chrono::steady_clock::now() - _last_limit_evaluation >
                               std::chrono::milliseconds(250))
         {
            // After a refused reservation (or an I/O error) nothing is admitted against
            // growth, so nothing would ask for it again: ask here, so that the store
            // notices when the filesystem gives again.
            if (_last_reservation_error.load(std::memory_order_relaxed) ||
                _growth_io_error.load(std::memory_order_relaxed))
               if (auto seg = provider_obtain_storage(false))
               {
                  _mapped_state->_segment_provider.free_segments.set(**seg);
                  _mapped_state->_segment_data.added_unused_to_free_segments(*seg);
                  ++_free_backed;
               }
            const auto now = evaluate_limits();
            provider_publish_room(now);
            const uint64_t configured = std::min(now.max_database_size, now.address_space_bytes);
            if (_grow_refused.load(std::memory_order_relaxed) &&
                now.size_bytes + segment_size <= configured &&
                (!now.disk_free_known ||
                 now.disk_free_bytes >= now.min_free_disk_space + segment_size) &&
                !_last_reservation_error.load(std::memory_order_relaxed))
               _grow_refused.store(false, std::memory_order_release);
         }
         if (waited_for)
         {
            _provider_passes.fetch_add(1, std::memory_order_release);
            provider_notify();
         }
      }
   }
   // One prepared segment per active write session, at least one
   // (prepared_segment_target; gofractally/psitri#52). Until then both queues were kept
   // at a fixed level, five and three: eight empty segments (256 MiB) in every store.
   void allocator::provider_populate_pinned_segments()
   {
      auto& queue = _mapped_state->_segment_provider.ready_pinned_segments;
      while (queue.usage() < prepared_segment_target(true) && provider_populate_one(true))
      {
      }
   }
   // The other queue: only for sessions that do not allocate to pinned segments
   // (allocator_session::set_alloc_to_pinned(false)); none while no such session holds
   // a segment or waits for one.
   void allocator::provider_populate_unpinned_segments()
   {
      auto& queue = _mapped_state->_segment_provider.ready_unpinned_segments;
      while (queue.usage() < prepared_segment_target(false) && provider_populate_one(false))
      {
      }
   }
   // Prepares one segment and queues it. False when the store has none to give.
   bool allocator::provider_populate_one(bool pinned_queue)
   {
      auto& provider_state = _mapped_state->_segment_provider;
      if (pinned_queue)
      {
         // prioritize segments that are free and pinned
         auto taken = provider_take_segment(true);
         if (!taken)
            return false;
         segment_number seg_num = *taken;

         SAL_CRASH_POINT("provider:taken");
         provider_prepare_segment(seg_num, true /* pin it*/);
         SAL_CRASH_POINT("provider:prepared");
         // Mark it queued BEFORE it can be popped: once it is in the queue a
         // session may take it at once and mark it active, and a later store of
         // `queued` here would overwrite that.
         _mapped_state->_segment_data.added_to_provider_queue(seg_num);
         SAL_CRASH_POINT("provider:marked_queued");
         provider_state.ready_pinned_segments.push(seg_num);
         SAL_CRASH_POINT("provider:pushed");
      }
      else
      {
         auto taken = provider_take_segment(false);
         if (!taken)
            return false;
         segment_number seg_num = *taken;
         SAL_CRASH_POINT("provider:spare_taken");
         provider_prepare_segment(seg_num, false /* don't pin it*/);
         SAL_CRASH_POINT("provider:spare_prepared");
         _mapped_state->_segment_data.added_to_provider_queue(seg_num);
         SAL_CRASH_POINT("provider:spare_marked_queued");
         provider_state.ready_unpinned_segments.push(seg_num);
         SAL_CRASH_POINT("provider:spare_pushed");
      }
      provider_notify();
      return true;
   }
   // Sessions closed (or gave their segments up): more segments are prepared than
   // there are active write sessions. One of the surplus goes back to the free
   // segments per pass, with its storage, as it is; it is prepared again when it is
   // next wanted. Not while a session waits for a segment. (A death between the pop
   // and the bit of the free map leaves a segment whose state word says queued or
   // free and that is in neither place: repair_provider_state takes it for free.)
   void allocator::provider_return_surplus_segments()
   {
      if (_space_waiters.load(std::memory_order_acquire) != 0)
         return;
      auto& provider_state = _mapped_state->_segment_provider;
      for (const bool pinned_queue : {true, false})
      {
         auto& queue = pinned_queue ? provider_state.ready_pinned_segments
                                    : provider_state.ready_unpinned_segments;
         if (queue.usage() <= prepared_segment_target(pinned_queue))
            continue;
         auto seg = queue.try_pop();
         if (!seg)
            continue;  // a session took it meanwhile
         SAL_CRASH_POINT("provider:surplus_popped");
         _mapped_state->_segment_data.returned_to_free(*seg);
         SAL_CRASH_POINT("provider:surplus_word_free");
         provider_state.free_segments.set(**seg);
         SAL_CRASH_POINT("provider:surplus_bit_set");
         provider_set_backing(*seg, backing_yes);
         ++_free_backed;
      }
      // More spare segments than the store keeps (spare_segment_level): one of the
      // free ones gives its storage back to the filesystem, where the platform can,
      // unless the store cannot grow (it would have to ask for the storage again). The
      // segment is first taken out of what sessions can be promised, as a session
      // would take it, so that no promise is left without a segment.
      if (_free_backed <= 0 || _grow_refused.load(std::memory_order_relaxed))
         return;
      for (int64_t avail = _seg_avail.load(std::memory_order_acquire);;)
      {
         if (avail <= int64_t(spare_segment_level()))
            return;
         if (_seg_avail.compare_exchange_weak(avail, avail - 1, std::memory_order_acq_rel))
            break;
      }
      for (auto seg : provider_state.free_segments)
      {
         if (seg < _backing.size() && _backing[seg] != backing_yes)
            continue;
         if (!_block_alloc.punch_hole(block_allocator::block_number(seg)))
            break;  // the platform keeps the storage: the segment stays as it is
         provider_set_backing(segment_number(seg), backing_no);
         --_free_backed;
         ++_free_unbacked;
         return;
      }
      _seg_avail.fetch_add(1, std::memory_order_release);  // nothing was given back
   }

   // The store keeps spare_segment_level() segments that exist with their storage and
   // are nobody's (prepared in a queue, or free): the reserve that removes and the
   // compactor draw on when the store can no longer grow, and beyond it the prepared
   // segments of the write sessions (see spare_segment_level for the count). Until
   // gofractally/psitri#52 the eight segments the two queues were kept at were that
   // reserve; with a queue that follows the sessions it is held here. The storage is
   // asked for as ordinary growth is (into the disk's margin only below the reserve),
   // so a store at its limit finds out here, as it did when a queue could not be filled.
   void allocator::provider_keep_spare_segments()
   {
      auto& provider_state = _mapped_state->_segment_provider;
      for (int added = 0; added < 8; ++added)
      {
         // (what is promised to a session is no longer spare)
         if (_seg_avail.load(std::memory_order_acquire) >= int64_t(spare_segment_level()))
            return;
         auto seg = provider_obtain_storage(false);
         if (!seg)
            return;
         SAL_CRASH_POINT("provider:reserve_obtained");
         provider_state.free_segments.set(**seg);
         SAL_CRASH_POINT("provider:reserve_bit_set");
         _mapped_state->_segment_data.added_unused_to_free_segments(*seg);
         ++_free_backed;
         SAL_CRASH_POINT("provider:reserve_kept");
      }
   }

   /**
    * Promise `count` segments to a session, before it starts an operation that may need
    * them. The promise is a number, not a segment: nothing in the files changes, and a
    * session that dies with promises takes them with it. But it is a promise of segments
    * that EXIST, with their storage: what is promised is taken from _seg_avail, and a
    * session that is short asks the provider to add segments and waits for them here,
    * before its operation has touched anything. So the operation's own allocations do
    * not meet a full store.
    *
    * Two conditions. The arithmetic: after this promise, what exists and is nobody's
    * plus what the store could still be given must not fall below the reserve the role
    * has to leave (reserve_segments for an ordinary write, compactor_reserve_segments
    * for a remove). And the segments promised must exist. A session that fails the
    * first waits for the provider to look twice (it takes back recycled segments and
    * asks the filesystem again), a remove up to a second longer while the compactor may
    * still be returning segments, and is then refused. A session that only fails the
    * second waits for the provider to add the segments, and is refused if it cannot.
    */
   // A session needs a segment that the provider thread would have to add or prepare,
   // and there is none (start_threads_now false, or the threads are stopped). Since the
   // store prepares one segment per active write session, such an allocator has the one
   // segment its open prepared. Said in release builds too; never waited for.
   void allocator::throw_no_provider() const
   {
      throw std::logic_error(
          "sal: a session needs a segment, none is prepared, and the allocator has no "
          "segment_provider thread to prepare one (it was made with start_threads_now "
          "false, or its background threads are stopped): start_background_threads() first");
   }

   bool allocator::claim_segments(uint32_t count, space_role role)
   {
      const int64_t n     = int64_t(count);
      const int64_t floor = role == space_role::ordinary  ? reserve_segments
                            : role == space_role::freeing ? compactor_reserve_segments
                                                          : 0;
      bool admitted  = false;  // the arithmetic allows it; the segments may not exist yet
      auto try_claim = [&] {
         int64_t avail = _seg_avail.load(std::memory_order_acquire);
         for (;;)
         {
            // The compactor is promised only what exists and never waits for more.
            const int64_t room = role == space_role::background
                                     ? 0
                                     : _seg_room.load(std::memory_order_acquire);
            admitted = avail + room - n >= floor;
            // What exists is taken only down to the role's floor. The rest of what
            // the arithmetic admits is segments the store has still to be given: the
            // session waits for the provider to add them (below), it does not take
            // the reserve on the strength of `room`, which is as old as the
            // provider's last look and may no longer be there (a disk that
            // something else has just filled).
            // (An allocator without its provider thread, a test or a tool, has what
            // its open prepared and nothing will add to it: it takes what exists.)
            if (!admitted || avail < n || (avail - n < floor && _segment_provider_thread))
               return false;
            if (_seg_avail.compare_exchange_weak(avail, avail - n, std::memory_order_acq_rel))
            {
               _seg_promised.fetch_add(n, std::memory_order_relaxed);
               return true;
            }
         }
      };
      if (try_claim())
         return true;
      if (role == space_role::background)
         return false;
      if (_segment_provider_thread)
      {
         const auto deadline =
             std::chrono::steady_clock::now() +
             (role == space_role::freeing ? std::chrono::milliseconds(1000)
                                          : std::chrono::milliseconds(0));
         _space_waiters.fetch_add(1, std::memory_order_acq_rel);
         const uint64_t first_pass = _provider_passes.load(std::memory_order_acquire);
         bool           got        = false;
         for (;;)
         {
            const auto ev = _provider_events.load(std::memory_order_acquire);
            if ((got = try_claim()))
               break;
            const bool looked_twice =
                _provider_passes.load(std::memory_order_acquire) >= first_pass + 2;
            if (admitted)
            {
               // tell the provider how many are wanted (the highest of what is asked)
               // (the session's own and the floor it must leave)
               for (int64_t w = _seg_wanted.load(std::memory_order_relaxed);
                    w < n + floor && !_seg_wanted.compare_exchange_weak(w, n + floor);)
               {
               }
               if (looked_twice && _demand_refused.load(std::memory_order_acquire))
                  break;  // the filesystem would not give what the limits allow
            }
            else if (looked_twice && std::chrono::steady_clock::now() >= deadline)
               break;
            _provider_events.wait(ev, std::memory_order_acquire);
         }
         _space_waiters.fetch_sub(1, std::memory_order_acq_rel);
         if (got)
            return true;
      }
      else if (admitted)
      {
         // The limits allow the segments; they have to be added or prepared, and
         // nothing will: that is not a full store.
         throw_no_provider();
      }
      SAL_CRASH_POINT("segment:refused");
      throw_cannot_give(role == space_role::freeing ? "a remove the segment it may need"
                                                    : "a write the segments it may need");
   }

   /**
    * Take a prepared segment. `promised`: the session holds a promise for it
    * (claim_segments), so it exists and only has to reach a queue.
    *
    * Without a promise (a session that announces nothing; a write that outgrew what it
    * announced, which the engine's writes do not and debug builds assert) a writer or a
    * remove is given one here, by the same arithmetic as any other: it leaves the
    * reserve of its role alone, waits for the store to grow when the limits allow it,
    * and gets storage_full when they do not. The compactor takes whatever there is.
    *
    * Past the promise only the compactor can fail: once the provider has looked and
    * found the store unable to grow, with both queues empty.
    */
   segment_number allocator::acquire_segment(bool alloc_to_pinned, bool promised, space_role role)
   {
      auto& provider_state = _mapped_state->_segment_provider;
      auto& own   = alloc_to_pinned ? provider_state.ready_pinned_segments
                                    : provider_state.ready_unpinned_segments;
      auto& other = alloc_to_pinned ? provider_state.ready_unpinned_segments
                                    : provider_state.ready_pinned_segments;
      if (!promised)
      {
         if (role != space_role::background)
         {
            _unannounced_takes.fetch_add(1, std::memory_order_relaxed);
            claim_segments(1, role);  // or storage_full: the reserve is not for this
         }
         else
         {
            _seg_avail.fetch_sub(1, std::memory_order_acq_rel);
            _seg_promised.fetch_add(1, std::memory_order_relaxed);
         }
      }
      auto taken = [&](segment_number seg) {
         _seg_promised.fetch_sub(1, std::memory_order_relaxed);
         return seg;
      };
      if (auto seg = own.try_pop()) [[likely]]
         return taken(*seg);

      // From here the session waits for the provider thread to queue a segment. An
      // allocator made without its threads (start_threads_now false: a unit test, a
      // tool) has the segments its open prepared and no more; once they are used this
      // wait would never end. A hang is the bug: fail loudly instead.
      // (In release builds too: the store prepares one segment per active write session,
      // so an allocator without its threads has the one its open prepared.)
      if (!_segment_provider_thread.has_value())
      {
         // give the promise back
         _seg_promised.fetch_sub(1, std::memory_order_relaxed);
         _seg_avail.fetch_add(1, std::memory_order_release);
         throw_no_provider();
      }
      // (the provider prepares for those who wait as for those who hold a segment:
      // prepared_segment_target)
      _queue_waiters[alloc_to_pinned ? 1 : 0].fetch_add(1, std::memory_order_acq_rel);
      _space_waiters.fetch_add(1, std::memory_order_acq_rel);
      const uint64_t first_pass = _provider_passes.load(std::memory_order_acquire);
      std::optional<std::chrono::steady_clock::time_point> refused_since;
      std::optional<segment_number>                        got;
      for (;;)
      {
         const auto ev = _provider_events.load(std::memory_order_acquire);
         if ((got = own.try_pop()))
            break;
         const bool refused = _grow_refused.load(std::memory_order_acquire) ||
                              _growth_io_error.load(std::memory_order_acquire) != 0;
         // the provider feeds the pinned queue from the other one; nothing feeds the
         // unpinned queue from the pinned one
         if (refused && (got = other.try_pop()))
            break;
         if (refused && _provider_passes.load(std::memory_order_acquire) >= first_pass + 2)
         {
            const auto t = std::chrono::steady_clock::now();
            if (!refused_since)
               refused_since = t;
            // The compactor does not wait: it has nothing to lose by trying again later.
            if (role == space_role::background ||
                t - *refused_since >= std::chrono::milliseconds(1000))
               break;
         }
         else if (!refused)
            refused_since.reset();
         _provider_events.wait(ev, std::memory_order_acquire);
      }
      _space_waiters.fetch_sub(1, std::memory_order_acq_rel);
      _queue_waiters[alloc_to_pinned ? 1 : 0].fetch_sub(1, std::memory_order_acq_rel);
      if (got)
         return taken(*got);
      // give the promise back
      _seg_promised.fetch_sub(1, std::memory_order_relaxed);
      _seg_avail.fetch_add(1, std::memory_order_release);
      SAL_CRASH_POINT("segment:none_left");
      throw_cannot_give("a segment");
   }

   // Control blocks and share counters for one write. Their files grow by zones; a zone
   // that cannot be added is no reason to refuse while the zones there are have room.
   // Refused here, before the write starts, when they have not.
   // `returned`: the size of the grant the session gives back with this call. Returns
   // how many writes the session may start before it asks again (each is assumed to
   // need at most metadata_slots_per_write slots of each pool), at least one.
   uint32_t allocator::grant_metadata(uint32_t returned)
   {
      return_metadata(returned);
      const int64_t per_write = int64_t(metadata_slots_per_write);
      for (;;)
      {
         const auto zones = std::pair(_ptr_alloc.num_allocated_zones(), _iref.num_allocated_zones());
         for (uint32_t writes = 128; writes; writes /= 2)
         {
            const int64_t need = int64_t(writes) * per_write;
            const int64_t free = int64_t(std::min(_ptr_alloc.free_slots(), _iref.free_slots()));
            // Set aside only what is there: adding first and taking it back when it
            // was too much shows the sessions asking at the same moment each other's
            // attempts as slots set aside, and each of them is refused with room for
            // all.
            int64_t taken = _meta_reserved.load(std::memory_order_acquire);
            while (free - taken >= need)
               if (_meta_reserved.compare_exchange_weak(taken, taken + need,
                                                        std::memory_order_acq_rel,
                                                        std::memory_order_acquire))
                  return writes;
         }
         // Not even one write's worth: a zone more, where it is short, and again. Many
         // sessions come here together and the zone one of them adds is granted to
         // the first that ask, so this is given up only when no zone could be added:
         // not by this session, and not by another since it looked.
         const int64_t set_aside = _meta_reserved.load(std::memory_order_acquire) + per_write;
         const bool    ptr_short = int64_t(_ptr_alloc.free_slots()) < set_aside;
         const bool    ref_short = int64_t(_iref.free_slots()) < set_aside;
         bool          refused   = false;
         if (ptr_short && !_ptr_alloc.try_add_zone())
            refused = true;
         if (ref_short && !_iref.try_add_zone())
            refused = true;
         if (refused &&
             zones == std::pair(_ptr_alloc.num_allocated_zones(), _iref.num_allocated_zones()))
            break;
      }
      SAL_CRASH_POINT("segment:metadata_refused");
      const int  err = std::max(_ptr_alloc.growth_refused_error(), _iref.growth_refused_error());
      const auto u   = evaluate_limits();
      throw storage_full("store full: " + _dir.generic_string() +
                             " cannot add a zone of control blocks or share counters (" +
                             std::string(err ? strerror(err) : "the files are at their largest") +
                             ") and fewer than " + std::to_string(metadata_slots_per_write) +
                             " slots are free; the filesystem has " +
                             std::to_string(u.disk_free_bytes >> 20) + " MiB free",
                         storage_full::bound::disk_space, u.limit_bytes, u.size_bytes,
                         u.disk_free_bytes, u.min_free_disk_space, err);
   }

   void allocator::provider_prepare_segment(segment_number seg_num, bool pin)
   {
      auto& provider_state = _mapped_state->_segment_provider;

      // utilized by compactor to propagate the relative age of data in a segment
      // for the purposes of munlock the oldest data first and avoiding promoting data
      // just because we compacted a segment to save space.
      msec_timestamp now_ms = sal::get_current_time_msec();

      // Update the virtual age in segment metadata to match the segment header's initial value
      disable_segment_write_protection(seg_num);

      auto sp = _block_alloc.get<mapped_memory::segment>(block_allocator::block_number(*seg_num));
      // Resolve effective max_count from the (already RLIMIT-capped) config.
      // If 0, mlock would never succeed — skip the attempt entirely.
      const int max_count =
          __atomic_load_n(&_mapped_state->_config.max_pinned_cache_size_mb, __ATOMIC_RELAXED) /
          (segment_size / 1024 / 1024);
      if (pin && max_count > 0)
      {
         // if it is not already mlocked, mlock it
         if (not provider_state.mlock_segments.test(*seg_num))
         {
            if (!memory_locking())
            {
               // Marked pinned (placement and compaction follow the mark);
               // its pages are not locked.
               update_segment_pinned_state(seg_num, true);
               provider_munlock_excess_segments();
            }
            else if (mlock(sp, segment_size) != 0) [[unlikely]]
            {
               provider_state.failed_mlock_regions.fetch_add(1, std::memory_order_relaxed);
               SAL_ERROR("mlock error({}) {}", errno, strerror(errno));
               update_segment_pinned_state(seg_num, false);
            }
            else
            {
               provider_state.successful_mlock_regions.fetch_add(1, std::memory_order_relaxed);
               update_segment_pinned_state(seg_num, true);
               // munlock the oldest mlocked segment(s) if needed
               provider_munlock_excess_segments();
            }
         }
      }
      else
      {
         if (provider_state.mlock_segments.test(*seg_num))
         {
            if (!memory_locking())
            {
               // never locked: only the mark is cleared below
            }
            else if (munlock(sp, segment_size) != 0) [[unlikely]]
            {
               provider_state.failed_munlock_regions.fetch_add(1, std::memory_order_relaxed);
               SAL_ERROR("munlock error({}) {}", errno, strerror(errno));
            }
            else
            {
               provider_state.successful_munlock_regions.fetch_add(1, std::memory_order_relaxed);
            }
            update_segment_pinned_state(seg_num, false);
         }
      }
      auto shp = new (sp) mapped_memory::segment();
      SAL_CRASH_POINT("provider:header_reset");
      shp->set_alloc_pos(0);
      shp->_first_write_pos = 0;
      shp->_session_id          = allocator_session_number(-1);
      shp->_open_time_usec      = msec_timestamp(0);
      shp->_close_time_usec     = msec_timestamp(0);
      shp->age_accumulator.reset(*now_ms);
      // CRITICAL: clear any stale tracker entries for this segment's
      // address range BEFORE it can be re-allocated to a session.
      // Without this, segment::alloc<T> in the new session bumps
      // alloc_pos from 0 and adds a fresh live entry, while stale
      // entries from the segment's prior life still sit in live_, so
      // the verifier sees live > alloc_pos. There are paths where
      // bulk-recycle skips per-object record_freed_space because the
      // whole segment is going free — those entries are only cleared
      // here.
      SAL_TRACK_SEG_RESET(shp, segment_size);

      //ARBTRIE_WARN("segment_provider: Prepared segment ", seg_num,
      //             " freed space: ", meta.get_free_state().free_space);
   }

   /**
    * Unlocks excess segments from memory when we exceed the maximum mlocked limit
    */
   void allocator::provider_munlock_excess_segments()
   {
      auto& provider_state = _mapped_state->_segment_provider;

      int mlocked_count = provider_state.mlock_segments.count();
      int max_count =
          __atomic_load_n(&_mapped_state->_config.max_pinned_cache_size_mb, __ATOMIC_RELAXED) /
          (segment_size / 1024 / 1024);

      if (mlocked_count <= max_count)
         return;

      // most recent are higher numbers, so we want the lowest number
      // as it will be the oldest segment
      uint64_t oldest_age = -1;
      uint32_t oldest_seg = -1;
      for (auto seg : provider_state.mlock_segments)
      {
         uint64_t vage = _mapped_state->_segment_data.get_vage(segment_number(seg));
         if (vage < oldest_age and vage != 0)
         {
            oldest_age = vage;
            oldest_seg = seg;
         }
      }

      if (oldest_age == uint64_t(-1))
         return;

      void* seg_ptr = get_segment(segment_number(oldest_seg));
      if (!memory_locking())
      {
         // never locked: only the mark is cleared
         update_segment_pinned_state(segment_number(oldest_seg), false);
      }
      else if (munlock(seg_ptr, segment_size) != 0) [[unlikely]]
      {
         provider_state.failed_munlock_regions.fetch_add(1, std::memory_order_relaxed);
         SAL_ERROR("munlock error({}) {}", errno, strerror(errno));
      }
      else
      {
         provider_state.successful_munlock_regions.fetch_add(1, std::memory_order_relaxed);
         // Clear both the bitmap and the meta bit using the helper
         update_segment_pinned_state(segment_number(oldest_seg), false);
      }

      // now that is it is no longer pinned, we are unlikely to
      // access it with high degree of locality because we jump from
      // node to node as we traverse the tree and each node fits on
      // a page.
      // TODO: make some effort to prevent nodes from spanning pages
      // as they are allocated. This will waste some space, but will
      // improve disk cache performance.
      if (madvise(seg_ptr, segment_size, MADV_RANDOM) != 0) [[unlikely]]
         SAL_ERROR("madvise error({}) {}", errno, strerror(errno));
   }

   void allocator::start_background_threads()
   {
      if (_read_only)
         return;  // no compactor/releaser/provider — nothing mutates
      // ── type-registry seal + once-per-open version-skew check ─────────────
      // Registration must precede the background threads (the compactor walks
      // existing objects immediately); the persisted bitset makes reopening a
      // database with FEWER registered types than it was written with a hard
      // error — same types or a superset, never less. One check per open.
      if (!_types_sealed)
      {
         _types_sealed = true;
         std::array<uint64_t, 2> stored{};
         bool                    have_stored = false;
         if (std::filesystem::exists(_types_file))
         {
            std::ifstream in(_types_file, std::ios::binary);
            uint64_t      magic = 0;
            in.read(reinterpret_cast<char*>(&magic), sizeof(magic));
            in.read(reinterpret_cast<char*>(stored.data()), sizeof(stored));
            have_stored = in.good() && magic == types_file_magic;
         }
         if (have_stored)
         {
            std::string missing;
            for (int w = 0; w < 2; ++w)
               if (uint64_t miss = stored[w] & ~_registered_type_bits[w])
                  for (int b = 0; b < 64; ++b)
                     if ((miss >> b) & 1)
                        missing += std::to_string(w * 64 + b) + " ";
            if (!missing.empty())
               throw std::runtime_error(
                   "sal: database was created with object types {" + missing +
                   "} that are not registered in this binary — refusing to open "
                   "(register the same types or a superset, never less)");
         }
         std::array<uint64_t, 2> merged{stored[0] | _registered_type_bits[0],
                                        stored[1] | _registered_type_bits[1]};
         std::ofstream out(_types_file, std::ios::binary | std::ios::trunc);
         out.write(reinterpret_cast<const char*>(&types_file_magic),
                   sizeof(types_file_magic));
         out.write(reinterpret_cast<const char*>(merged.data()), sizeof(merged));
      }

      stop_background_threads();

      // The compactor and the release thread each need a session. They are made here, before
      // this function returns, and not by the threads once they run: a caller that takes
      // every remaining session slot right after opening must not be able to leave the
      // database without a compactor or without anything to finish its releases.
      // (neither is an active write session: see active_write_sessions)
      _compactor_session = new allocator_session(*this, alloc_session_num());
      _compactor_session.load()->exclude_from_write_sessions();
      try
      {
         _release_session = new allocator_session(*this, alloc_session_num());
         _release_session.load()->exclude_from_write_sessions();
      }
      catch (...)
      {
         allocator_session_ptr drop(_compactor_session.exchange(nullptr));
         throw;
      }

      // Initialize and start all threads after _mapped_state is set
      _compactor_thread.emplace(&_mapped_state->compact_thread_state, "compactor",
                                [this](segment_thread& thread) { compactor_loop(thread); });

      _release_thread.emplace(&_mapped_state->release_thread_state, "release",
                              [this](segment_thread& thread) { release_loop(thread); });

      _read_bit_decay_thread.emplace(&_mapped_state->read_bit_decay_thread_state, "read_bit_decay",
                                     [this](segment_thread& thread)
                                     { clear_read_bits_loop(thread); });

      _segment_provider_thread.emplace(&_mapped_state->segment_provider_thread_state,
                                       "segment_provider",
                                       [this](segment_thread& thread) { provider_loop(thread); });

      _read_bit_decay_thread->start();
      _release_thread->start();
      _compactor_thread->start();
      _segment_provider_thread->start();
   }

   void allocator::stop_compactor_thread()
   {
      if (_compactor_thread)
      {
         _compactor_thread->stop();
         _compactor_thread.reset();
      }
   }

   void allocator::stop_background_threads()
   {
      // Stop all threads
      if (_read_bit_decay_thread)
      {
         _read_bit_decay_thread->stop();
         _read_bit_decay_thread.reset();
      }

      // Stop release thread before compactor so pending releases drain first
      if (_release_thread)
      {
         _release_thread->stop();
         _release_thread.reset();
      }

      if (_compactor_thread)
      {
         _compactor_thread->stop();
         _compactor_thread.reset();
      }

      if (_segment_provider_thread)
      {
         // Stop the thread
         _segment_provider_thread->stop();
         _segment_provider_thread.reset();
      }

      // A loop that never ran did not take its session.
      if (auto* unused = _compactor_session.exchange(nullptr))
         allocator_session_ptr drop(unused);
      if (auto* unused = _release_session.exchange(nullptr))
         allocator_session_ptr drop(unused);
   }
   void allocator::set_runtime_config(const runtime_config& cfg)
   {
      // The limits take effect at the provider's next pass: a store that could not grow
      // grows again, without being reopened, once they allow it.
      _max_database_size.store(cfg.max_database_size, std::memory_order_release);
      _min_free_disk_space.store(cfg.min_free_disk_space, std::memory_order_release);
      // Everything but the compaction thresholds: those two bytes are set by
      // set_compact_thresholds alone (validated, stored as atomics while the compactor
      // loads them). A caller that passes back the configuration it opened with would
      // otherwise undo a threshold set since, without saying so.
      static_assert(offsetof(runtime_config, compact_unpinned_unused_threshold_mb) ==
                    offsetof(runtime_config, compact_pinned_unused_threshold_mb) + 1);
      const size_t first = offsetof(runtime_config, compact_pinned_unused_threshold_mb);
      auto*        to    = reinterpret_cast<char*>(&_mapped_state->_config);
      const auto*  from  = reinterpret_cast<const char*>(&cfg);
      std::memcpy(to, from, first);
      std::memcpy(to + first + 2, from + first + 2, sizeof(runtime_config) - first - 2);
      _mapped_state->_cache_difficulty_state.configure_cache(
          cfg.max_pinned_cache_size_mb * 1024ULL * 1024ULL, cfg.read_cache_window_sec);
   }

   /**
    * Helper function to update the pinned state of a segment, ensuring both
    * the bitmap and the metadata are synchronized.
    *
    * @param seg_num The segment number to update
    * @param is_pinned Whether to set (true) or clear (false) the pinned state
    */
   void allocator::update_segment_pinned_state(segment_number seg_num, bool is_pinned)
   {
      auto& provider_state = _mapped_state->_segment_provider;

      // Update the bitmap (guarded: the compactor iterates mlock_segments concurrently;
      // hierarchical_bitmap::set/reset is a non-atomic RMW + level cascade).
      {
         std::lock_guard<std::mutex> g(_mlock_segments_mx);
         if (is_pinned)
            provider_state.mlock_segments.set(*seg_num);
         else
            provider_state.mlock_segments.reset(*seg_num);
      }

      // Update the segment metadata
      _mapped_state->_segment_data.set_pinned(seg_num, is_pinned);
   }

   // get_session/TLS REMOVED (Dan): sessions are explicit objects, never
   // thread_local handouts. Cross-thread shared roots travel as atomic shared
   // pointers; sessionless releases post to the thread-safe release queue;
   // shared->local conversion calls create_session(). A session's only
   // concurrency rule: two threads must not be ACTIVE on it simultaneously
   // (strand-style serialized cross-thread use is legal).
   allocator_session_ptr allocator::create_session()
   {
      return allocator_session_ptr(new allocator_session(*this, alloc_session_num()));
   }
   allocator_session_ptr allocator::create_session() const
   {
      return const_cast<allocator*>(this)->create_session();
   }
   void allocator::post_release(ptr_address adr) noexcept
   {
      std::lock_guard g(_post_release_mx);
      _post_release_q.push_back(adr);
      _post_release_pending.fetch_add(1, std::memory_order_release);
   }
   void allocator::release_session_num(allocator_session_number sn) noexcept
   {
      SAL_INFO("release_session_num: {}", sn);
      _mapped_state->_session_data.release_session_num(sn);
   }
}  // namespace sal
