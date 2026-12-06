#pragma once
#include <cassert>
#include <cstdint>
#include <string>
#include <stdexcept>
#include <sal/config.hpp>
#include <sal/control_block_alloc.hpp>
#include <sal/crash_point.hpp>
#include <sal/debug.hpp>
#include <sal/debug/free_range_tracker.hpp>
#include <sal/mapping.hpp>
#include <sal/numbers.hpp>
#include <sal/time.hpp>
#include <ucc/round.hpp>  // round_up_multiple
#include <ucc/typed_int.hpp>
#include <ucc/weighted_average.hpp>

namespace sal
{
   class alloc_header;
   class sync_header;

   namespace mapped_memory
   {
      struct segment;  // forward decl — defined later in this file
      /// meta data about each segment used by the compactor to
      /// quickly determine which segments are eligible for compaction and
      /// to track data about the segments once segments are read-only.
      ///
      /// - stored in an array in allocator_state indexed by segment number
      /// - data is reconstructed on crash recovery and not synced
      class segment_meta
      {
        private:
         /// tracks the virtual age of the segment, impacting its priority for
         /// pinning and compaction, updated only by the session thread that
         /// owns the segment when the segment becomes entirely read only and
         /// therefore eligible for compaction. From this point on it is only
         /// read by the compaction thread.
         std::atomic<uint64_t> vage;

         /// tracks the space that could be reclaimed if compacted
         /// written to by any thread objects are released or moved enabling
         /// the space to be reclaimed if compacted.
         // Renamed from freed_space to surface any direct field access
         // outside add_freed_space — the only path that pairs the
         // freed_space mutation with SAL_TRACK_FREE under SAL_TRACK_LOCK.
         std::atomic<uint32_t> _freed_space_LOCKED;

        public:  // (the names of the bits; the word itself stays private)
         enum segment_flags : uint32_t
         {
            read_only = 1 << 0,  // segment entirely read only (eligable for compaction)
            pinned    = 1 << 1,  // segment pinned in RAM
            active    = 1 << 2,  // used by a session (at least partially writable)
            pending   = 1 << 3,  // segment compacted, waiting on read lock release
            free      = 1 << 4,  // segment free and ready for reuse
            queued    = 1 << 5,  // segment in provider queue waiting for session to claim
         };

        private:

         /// tracks if the segment is read only, set by the session thread when the
         /// sync() method has moved the modify boundary (_first_write_pos) to the end of the segment
         /// cleared by the provider thread when the segment is prepared for reuse.
         std::atomic<uint32_t> flags;

         /// Moves the segment to a state of its life cycle and keeps `pinned`, which
         /// another thread sets and clears (set_pinned) on its own schedule: a load
         /// followed by a store here would undo a change of it made in between.
         ///
         /// The new state is published with release order. The state word is what hands
         /// the segment from one thread to the next along its life cycle (session ->
         /// compactor -> read-lock queue -> provider -> session), and each of them reads
         /// or rewrites the segment itself (its footer, its header): the thread that
         /// takes the segment over must see everything the previous one did to it. The
         /// reader of that hand-off is may_compact(), an acquire load. set_pinned() stays
         /// relaxed: a read-modify-write continues the release sequence it lands in.
         void enter(uint32_t state) noexcept
         {
            uint32_t cur = flags.load(std::memory_order_relaxed);
            while (!flags.compare_exchange_weak(cur, (cur & pinned) | state,
                                                std::memory_order_release,
                                                std::memory_order_relaxed))
            {
            }
         }

        public:
         void added_to_provider_queue()
         {
            assert(not(flags.load(std::memory_order_relaxed) & read_only));
            enter(queued);
         }
         void added_to_read_lock_queue()
         {
            assert(flags.load(std::memory_order_relaxed) & read_only);
            enter(read_only | pending);
         }
         /// A segment that held data comes to the free map from the read-lock queue: it
         /// was compacted, so it is read-only and in nobody's hands.
         void added_to_free_list()
         {
            assert(not(flags.load(std::memory_order_relaxed) & (active | queued)));
            assert(flags.load(std::memory_order_relaxed) & read_only);
            enter(free);
            // Emptied: the count of what was freed in it described its last use.
            // (A free segment that showed the old count, close to the whole
            // segment, read as dead space in the health map until a session
            // took it.)
            _freed_space_LOCKED.store(0, std::memory_order_relaxed);
         }
         /// A segment the provider has just obtained storage for (a new one at the end
         /// of the file, or a free one whose blocks had been given back) comes to the
         /// free map without having held anything in this life: it is not read-only, it
         /// is in no queue and no session has it. Its state word is 0 (never used) or
         /// `free` (it was free before).
         void added_to_free_list_unused()
         {
            assert(not(flags.load(std::memory_order_relaxed) &
                       (active | queued | read_only | pending)));
            enter(free);
         }
         /// transition to active from queued
         void allocated_by_session()
         {
            assert(not(flags.load(std::memory_order_relaxed) & read_only));
            assert(flags.load(std::memory_order_relaxed) & queued);
            enter(active);
            _freed_space_LOCKED.store(0, std::memory_order_relaxed);
         }

         // Record `size` bytes at `obj_byte_range` as freed in this segment.
         // The pointer is required (in addition to size) so the global
         // free_range_tracker can validate transitions in debug builds.
         // Callers MUST pass the actual byte range being freed; passing a
         // dummy pointer defeats the tracker.
         void add_freed_space(const void* obj_byte_range,
                              uint32_t    size,
                              const char* tag)
         {
            (void)obj_byte_range;  // used only when PSITRI_DEEP_INVARIANTS=1
            (void)tag;
            auto cur = _freed_space_LOCKED.load(std::memory_order_relaxed);
            if (size + cur > segment_size) {
#if PSITRI_DEEP_INVARIANTS
                auto& t = ::sal::debug::free_range_tracker::instance();
                SAL_ERROR("add_freed_space OVERFLOW: cur={} adding={} max={} overshoot={} flags=0x{:x} tag={} | tracker: live_count={} live_bytes={} allocs={} frees={}",
                          cur, size, (uint32_t)segment_size,
                          (cur + size) - (uint32_t)segment_size,
                          flags.load(std::memory_order_relaxed), tag,
                          t.live_count(), t.total_live_bytes(),
                          t.alloc_count(), t.free_count());
#else
                SAL_ERROR("add_freed_space OVERFLOW: cur={} adding={} max={} overshoot={} flags=0x{:x} tag={}",
                          cur, size, (uint32_t)segment_size,
                          (cur + size) - (uint32_t)segment_size,
                          flags.load(std::memory_order_relaxed), tag);
#endif
            }
            assert(size + _freed_space_LOCKED.load(std::memory_order_relaxed) <= segment_size);
            _freed_space_LOCKED.fetch_add(size, std::memory_order_relaxed);
            // Tracker FREE fires the verifier callback; do it AFTER
            // freed_space is bumped so the invariant
            //   alloc_pos == freed_space + live_in_seg
            // holds at the verifier-observation point (mark_free has just
            // removed `size` bytes from `live`, and we've just added the
            // same `size` to `freed_space`).
            SAL_TRACK_FREE(obj_byte_range, size, tag);
         }

         /// stores the age and marks it as ready only
         void prepare_for_compaction(uint64_t vage_value)
         {
            vage.store(vage_value, std::memory_order_relaxed);
            enter(read_only);
         }
         /// Recovery: a segment holding live objects becomes read only and
         /// compactable, with its reclaimable space recounted from scratch.
         void recovered_with_data(uint64_t vage_value, uint32_t freed)
         {
            vage.store(vage_value, std::memory_order_relaxed);
            _freed_space_LOCKED.store(freed, std::memory_order_relaxed);
            flags.store(read_only, std::memory_order_release);
         }
         /// Recovery: a segment holding no live object is free for reuse.
         /// The state of a segment no session has claimed: free, prepared and queued, or
         /// never used at all (a block the file grew by). A session stores `active` before
         /// it writes to a segment. On its own this does not prove the segment empty (see
         /// allocator::repair_provider_state).
         bool is_unclaimed() const
         {
            const uint32_t state = flags.load(std::memory_order_relaxed) & ~uint32_t(pinned);
            return state == free || state == queued || state == 0;
         }
         void returned_to_free()
         {
            enter(free);
            // (stored only where it changes something: this runs for every free
            // segment at every open)
            if (_freed_space_LOCKED.load(std::memory_order_relaxed) != 0)
               _freed_space_LOCKED.store(0, std::memory_order_relaxed);
         }
         void recovered_free()
         {
            vage.store(0, std::memory_order_relaxed);
            _freed_space_LOCKED.store(0, std::memory_order_relaxed);
            flags.store(free, std::memory_order_release);
         }
         void set_pinned(bool is_pinned)
         {
            if (is_pinned)
               flags.fetch_or(pinned, std::memory_order_relaxed);
            else
               flags.fetch_and(~pinned, std::memory_order_relaxed);
         }
         // compactor may only consider segments that are read only and not in one of the other states
         // (acquire: pairs with the release in enter(), see there)
         bool may_compact() const { return may_compact(get_flags_acquire()); }
         /// The same on a state word already loaded (sal::qualifies).
         static constexpr bool may_compact(uint32_t state_word) noexcept
         {
            return (state_word & ~uint32_t(pinned)) == read_only;
         }
         /// The state word, with the acquire load that takes the segment over from the
         /// thread that published the state (see enter()).
         uint32_t get_flags_acquire() const { return flags.load(std::memory_order_acquire); }
         bool     is_read_only() const { return flags.load(std::memory_order_relaxed) & read_only; }
         bool     is_pinned() const { return flags.load(std::memory_order_relaxed) & pinned; }
         uint32_t get_freed_space() const { return _freed_space_LOCKED.load(std::memory_order_relaxed); }
         uint32_t get_flags() const { return flags.load(std::memory_order_relaxed); }
         uint64_t get_vage() const { return vage.load(std::memory_order_relaxed); }
      };  // segment_meta

      /**
       * Meta data about every possible segment.
       */
      class segment_data
      {
        public:
         bool may_compact(segment_number segment) const { return meta[*segment].may_compact(); }
         void added_to_free_segments(segment_number segment)
         {
            //            ARBTRIE_INFO("free: ", segment);
            meta[*segment].added_to_free_list();
         }
         void added_unused_to_free_segments(segment_number segment)
         {
            meta[*segment].added_to_free_list_unused();
         }
         void added_to_provider_queue(segment_number segment)
         {
            //           ARBTRIE_INFO("provider q: ", segment);
            meta[*segment].added_to_provider_queue();
         }
         // Declarations only — bodies are defined out-of-line below
         // struct segment, since they need seg->get_alloc_pos().
         template <typename T>
         void add_freed_space(segment_number seg_num, const segment* seg,
                              const T* obj, const char* tag);
         void add_freed_space(segment_number seg_num, const segment* seg,
                              const void* obj_byte_range,
                              uint32_t size, const char* tag);

         // Single invariant: alloc_pos == freed_space + live_in_seg_range.
         void verify_invariant(const void* seg_base, uint32_t alloc_pos,
                               uint32_t seg_idx, const char* when,
                               const char* tag) const
         {
            (void)seg_base; (void)alloc_pos; (void)seg_idx; (void)when; (void)tag;
#if PSITRI_DEEP_INVARIANTS
            const auto* base = (const char*)seg_base;
            uint64_t live = sal::debug::free_range_tracker::instance()
                                .live_bytes_in_range(base, base + segment_size);
            uint64_t freed = meta[seg_idx].get_freed_space();
            if (live + freed != alloc_pos) {
                SAL_ERROR("INVARIANT VIOLATED ({} tag={}): seg={} alloc_pos={} live_in_seg={} freed_space={} sum={} delta={}",
                          when, tag, seg_idx, alloc_pos, live, freed, live + freed,
                          int64_t(alloc_pos) - int64_t(live + freed));
                std::abort();
            }
#endif
         }

         // initial condition of a new segment, given a starting age
         void added_to_read_lock_queue(segment_number segment)
         {
            //          ARBTRIE_INFO("read lock q: ", segment);
            meta[*segment].added_to_read_lock_queue();
         }
         void prepare_for_compaction(segment_number segment, uint64_t vage)
         {
            //         ARBTRIE_INFO("may compact: ", segment);
            meta[*segment].prepare_for_compaction(vage);
            assert(meta[*segment].may_compact());
         }
         void recovered_with_data(segment_number segment, uint64_t vage, uint32_t freed)
         {
            meta[*segment].recovered_with_data(vage, freed);
         }
         void recovered_free(segment_number segment) { meta[*segment].recovered_free(); }
         bool is_unclaimed(segment_number segment) const { return meta[*segment].is_unclaimed(); }
         void returned_to_free(segment_number segment) { meta[*segment].returned_to_free(); }
         void allocated_by_session(segment_number segment)
         {
            //        ARBTRIE_INFO("allocated: ", segment);
            meta[*segment].allocated_by_session();
         }
         uint32_t get_freed_space(segment_number segment) const
         {
            return meta[*segment].get_freed_space();
         }
         uint64_t get_vage(segment_number segment) const { return meta[*segment].get_vage(); }
         bool is_read_only(segment_number segment) const { return meta[*segment].is_read_only(); }
         bool is_pinned(segment_number segment) const { return meta[*segment].is_pinned(); }
         void set_pinned(segment_number segment, bool pinned) { meta[*segment].set_pinned(pinned); }
         uint32_t get_flags(segment_number segment) const { return meta[*segment].get_flags(); }
         uint32_t get_flags_acquire(segment_number segment) const
         {
            return meta[*segment].get_flags_acquire();
         }

        private:
         segment_meta meta[max_segment_count];
      };

      static constexpr size_t segment_footer_size = 64;

      /**
       * The main unit of memory allocation, can be thought of as a "super page" because
       * it is at this resolution that memory is mlocked, madvised, and it determines the
       * largest size that can be allocated. 
       * 
       * Data is written in append only fashion, and once a transaction is committed,
       * everything that has been written becomes mprotected as read only. At this point
       * the user can also call sync() to flush the data to disk.
       * 
       * It is an invariant that _first_write_pos <= _alloc_pos (both byte positions)
       * because we never want to modify data that has already been synced to disk.
       * 
       * The segment is designed to hold a sequence of object_header derived objects where
       * each object is aligned on cpu cache line boundaries. Each object_header contains a
       * type and _nsize field which allows us to navigate the objects in order through the
       * segment. 
       * 
       * # Life Cycle
       * 
       * ```mermaid
       * graph LR
       *   A[new/free_list] --> B[provider_queues]
       *   B --> C[session_alloc]
       *   C --> D[read_only]
       *   D --> E[compacting]
       *   E --> F[pending_recycle]
       *   F --> A
       *   F --> B
       * ```
       */
      struct segment
      {
         // Hot path (owner thread): relaxed == plain ldr on a lock-free u32.
         uint32_t get_alloc_pos() const
         {
            return _alloc_pos_LOCKED.load(std::memory_order_relaxed);
         }
         // Cross-thread reader (compactor) MUST use this: it acquire-loads the
         // value published by the writer's set_alloc_pos (release), establishing
         // happens-before so the read is neither torn nor stale. The design
         // invariant "check _first_write_pos before using _alloc_pos" is the
         // intent; this pairs the exact accesses the verifier flagged.
         uint32_t get_alloc_pos_acquire() const
         {
            return _alloc_pos_LOCKED.load(std::memory_order_acquire);
         }

         /// @brief  the amount of space available for allocation
         uint32_t free_space() const { return end() - alloc_ptr(); }

         char*       alloc_ptr() { return data + get_alloc_pos(); }
         const char* alloc_ptr() const { return data + get_alloc_pos(); }
         uint32_t    end_pos() const { return segment_size - segment_footer_size; }
         const char* end() const { return data + end_pos(); }

         /// @brief  records the time allocation was completed
         void finalize()
         {
            _close_time_usec = sal::get_current_time_msec();
            assert(is_finalized());
         }

         /// @brief  returns true if finalize() has been called setting the _close_time_usec
         bool is_finalized() const { return _close_time_usec != 0; }

         void set_alloc_pos(uint32_t pos)
         {
            assert(pos <= end_pos());
            // Release: publishes this (final/sync) alloc_pos plus every prior
            // owner-thread write to a compactor that get_alloc_pos_acquire()s it.
            _alloc_pos_LOCKED.store(pos, std::memory_order_release);
         }

         /// @brief  helper to convert ptr to pos
         uint32_t set_alloc_ptr(char* ptr)
         {
            auto idx = ptr - data;
            set_alloc_pos(idx);
            return idx;
         }

         segment()
         {
            _alloc_pos_LOCKED    = 0;
            _first_write_pos = 0;
            _session_id          = allocator_session_number(-1);
            _seg_sequence        = -1;
         }
         bool can_alloc(uint32_t size) const
         {
            assert(size == ucc::round_up_multiple<cacheline_size>(size));
            // leave enough room for the ending allocator header (one grain)
            return get_alloc_pos() + size <= sizeof(data) - cacheline_size;
         }
         template <typename T>
         T* alloc(uint32_t size, auto&&... args)
         {
            assert(can_alloc(size));
            // Owner-thread bump: relaxed load + relaxed store (no RMW) == plain
            // ldr/add/str. The release that publishes this to the compactor is
            // the eventual set_alloc_pos at sync/finalize.
            uint32_t pos = _alloc_pos_LOCKED.load(std::memory_order_relaxed);
            auto result  = new (data + pos) T(size, std::forward<decltype(args)>(args)...);
            SAL_CRASH_POINT("segment:object_constructed");
            // Lock the tracker around {alloc_pos bump + mark_alloc} so a
            // concurrent verifier observation cannot land between them.
            SAL_TRACK_LOCK();
            _alloc_pos_LOCKED.store(pos + size, std::memory_order_relaxed);
            SAL_TRACK_ALLOC(result, size, "segment_alloc");
            return result;
         }
         /**
          * Constructs an object at the allocation position WITHOUT advancing it: the
          * destination of a copy of a live object (the compactor's move, a writer's
          * copy-on-write). Its header carries the live object's address and sequence,
          * and a rebuild of the control blocks from the segments (allocator::recover)
          * takes, of two copies of one sequence, the newer one: so a copy must not be
          * inside [0, alloc_pos), which is what recovery scans, until its content is
          * whole. The caller fills it in and then calls publish_reserved(); a process
          * that dies in between leaves bytes that no one looks at and that the next
          * allocation overwrites. Nothing else may be allocated from this segment
          * between the two calls.
          */
         template <typename T>
         T* reserve(uint32_t size, auto&&... args)
         {
            assert(can_alloc(size));
            uint32_t pos = _alloc_pos_LOCKED.load(std::memory_order_relaxed);
            return new (data + pos) T(size, std::forward<decltype(args)>(args)...);
         }
         /// Makes the object reserve() constructed part of the segment: one store of the
         /// allocation position, after which it is found by whoever walks the segment.
         void publish_reserved([[maybe_unused]] const void* obj, uint32_t size)
         {
            assert(size == ucc::round_up_multiple<cacheline_size>(size));
            uint32_t pos = _alloc_pos_LOCKED.load(std::memory_order_relaxed);
            assert(obj == data + pos && "something was allocated between reserve and publish");
            assert(can_alloc(size));
            // Same atomicity requirement as alloc<T> (owner-thread relaxed bump).
            SAL_TRACK_LOCK();
            _alloc_pos_LOCKED.store(pos + size, std::memory_order_relaxed);
            SAL_TRACK_ALLOC(obj, size, "segment_alloc");
         }
         void unalloc(uint32_t size)
         {
            assert(size == ucc::round_up_multiple<cacheline_size>(size));
            uint32_t pos = _alloc_pos_LOCKED.load(std::memory_order_relaxed);
            assert(size <= pos);
            // Same atomicity requirement as alloc<T> (owner-thread relaxed bump).
            SAL_TRACK_LOCK();
            pos -= size;
            _alloc_pos_LOCKED.store(pos, std::memory_order_relaxed);
            SAL_TRACK_FREE(data + pos, size, "segment_unalloc");
         }

         /**
          * We can only modify data in the range [_first_write_pos, _alloc_pos): what a
          * sync has not yet closed. The boundary is a byte position: after a sync that
          * write-protects (runtime_config::write_protect_on_commit, or the level
          * sync_type::mprotect) it is a page boundary (the sync pads to one); after
          * one that does not, flushed or not, it is right behind the sync header,
          * wherever in a page that is. An object lies wholly on one side of it: the boundary is always the
          * end of a sync header, and objects do not span headers.
          */
         bool can_modify(uint32_t pos) const
         {
            if (pos >= get_alloc_pos())
               return false;
            if (pos < _first_write_pos.load(std::memory_order_relaxed))
               return false;
            return pos < (segment_size - segment_footer_size);
         }

         /// Before a sync header of `size` bytes is built at `alloc_pos`: the header
         /// (sizeof(sync_header) bytes, its checksum last) and its whole region lie
         /// before the footer. A real check, in release builds too: a header that ran
         /// into the footer overwrote the allocation position (the footer's first
         /// word), and a store that died then lost the segment at the next recovery.
         void require_header_room(uint32_t alloc_pos, uint32_t size) const
         {
            if (size < 68 /* sizeof(sync_header) */ ||
                uint64_t(alloc_pos) + size > segment_size - segment_footer_size) [[unlikely]]
               throw std::logic_error(
                   "sal: a sync header of " + std::to_string(size) + " bytes at position " +
                   std::to_string(alloc_pos) +
                   " does not fit before the segment's footer: the segment was written past "
                   "the room it keeps for its closing header");
         }

         inline uint32_t get_first_write_pos() const
         {
            return _first_write_pos.load(std::memory_order_relaxed);
         }

         /**
          * Returns true if the entire segment is read only
          */
         bool is_read_only() const
         {
            return _first_write_pos.load(std::memory_order_relaxed) == segment_size;
         }

         /// @return the total bytes synced/written by this session
         /// @tparam UserData the type of the user data to be stored in the sync header, must be
         /// POD and <= 44 bytes
         uint64_t sync(sync_type st, const runtime_config& cfg, std::span<char> user_data);

         // grain-aligned so every bump-allocated object lands on a true 128-B line
         // (segments are segment_size-aligned in the mapping; alignas pins data within).
         alignas(cacheline_size) char data[segment_size - segment_footer_size];
         // the next position to allocate data, only
         // modified by the thread that owns this segment and
         // set to uint64_t max when this segment is ready
         // to be marked read only to the seg_allocator, allocator
         // thread must check _first_write_pos before using
         // _alloc_pos.
        private:
         // Renamed from _alloc_pos to surface any direct field access
         // outside segment::alloc<T> / unalloc / set_alloc_pos — the only
         // paths that pair the bump with SAL_TRACK_ALLOC/FREE under
         // SAL_TRACK_LOCK.
         // Atomic so the background compactor can read it (acquire) without a
         // data race against the owner thread's writes (release on the final
         // set_alloc_pos; relaxed on the owner-only bump in alloc/unalloc, which
         // is identical codegen to a plain += on a lock-free u32).
         std::atomic<uint32_t> _alloc_pos_LOCKED{0};  /// number of bytes allocated from data
         static_assert(std::atomic<uint32_t>::is_always_lock_free,
                       "std::atomic<uint32_t> must be lock free");
         static_assert(sizeof(std::atomic<uint32_t>) == sizeof(uint32_t),
                       "std::atomic<uint32_t> must not add overhead");
        public:
         /// (Was _first_writable_page, the boundary as an OS page number. The boundary
         /// is a byte position now: _first_write_pos, below.)
         uint16_t _unused_page = 0;
         /// the session id that allocated this segment
         allocator_session_number _session_id{uint16_t(-1)};
         uint32_t       _seg_sequence = 0;  ///< the sequence number of this sessions segment alloc
         msec_timestamp _open_time_usec;    ///< segment started writing
         msec_timestamp _close_time_usec;   ///< segment was closed, ended writing

         // the provider thread assigns sequence numbers to segments as they are
         // prepared, -1 means the segment is in the free list and not used
         uint32_t _provider_sequence = 0;
         uint32_t _last_aheader_pos  = 0;
         /// The first byte of `data` that may still be modified in place: everything
         /// below it has been closed by a sync (committed) and is read-only to
         /// everyone; segment_size when the whole segment is. Advanced by the owning
         /// session's sync. A byte position, not a page number: a sync that protects
         /// no pages (sync_type::none) ends right behind its header, mid-page.
         std::atomic<uint32_t> _first_write_pos = 0;
         uint32_t              _unused          = 0;

         const sync_header* get_last_aheader() const
         {
            return (const sync_header*)(data + _last_aheader_pos);
         }
         // Tracks accumulated virtual age during allocation
         ucc::weighted_average age_accumulator;
      };  // __attribute((packed));
      static_assert(sizeof(segment) == segment_size);

      // Out-of-line so we can dereference `segment*` (full type now).
      // CRITICAL: alloc_pos MUST be read inside SAL_TRACK_LOCK. A
      // background-thread free racing a main-thread alloc would
      // otherwise capture a stale alloc_pos before the lock and pass
      // it to verify_invariant alongside up-to-date live/freed_space —
      // producing phantom invariant violations.
      template <typename T>
      inline void segment_data::add_freed_space(segment_number seg_num,
                                                const segment* seg,
                                                const T*       obj,
                                                const char*    tag)
      {
         SAL_TRACK_LOCK();
         uint32_t alloc_pos = seg->get_alloc_pos();
         verify_invariant(seg, alloc_pos, *seg_num, "before add_freed_space", tag);
         SAL_TRACK_VERIFY_SIZE(obj, obj->size(), tag);
         meta[*seg_num].add_freed_space(obj, obj->size(), tag);
      }

      inline void segment_data::add_freed_space(segment_number seg_num,
                                                const segment* seg,
                                                const void*    obj_byte_range,
                                                uint32_t       size,
                                                const char*    tag)
      {
         SAL_TRACK_LOCK();
         uint32_t alloc_pos = seg->get_alloc_pos();
         verify_invariant(seg, alloc_pos, *seg_num, "before add_freed_space", tag);
         SAL_TRACK_VERIFY_SIZE(obj_byte_range, size, tag);
         meta[*seg_num].add_freed_space(obj_byte_range, size, tag);
      }

   }  // namespace mapped_memory
}  // namespace sal