#pragma once
#include <ucc/hash/lehmer64.h>
#include <cassert>
#include <cstdint>
#include <optional>
#include <sal/config.hpp>
#include <sal/control_block.hpp>
#include <sal/control_block_alloc.hpp>
#include <sal/colo_alloc.hpp>  // implicit_ref_addr / implicit_ref_hint (types for rr_* decls)
#include <sal/debug.hpp>
#include <sal/location.hpp>
#include <sal/mapped_memory/read_lock_queue.hpp>
#include <sal/mapped_memory/segment.hpp>
#include <sal/mapped_memory/session_data.hpp>
#include <sal/mapped_memory/session_op_stats.hpp>
#include <sal/numbers.hpp>
#include <sal/time.hpp>
#include "ucc/round.hpp"
#include <thread>

// Admission tracking: each allocation of a session is compared with what its write
// announced (allocator_session::ensure_write_space). Debug builds assert it; the test
// build (SAL_CRASH_POINTS) counts what goes past. A release build has neither the
// counters nor the comparison. The counters live in the session's back guard, so the
// session has the same layout with and without them.
#if !defined(NDEBUG) || defined(SAL_CRASH_POINTS)
#define SAL_TRACK_ADMISSION 1
#endif

namespace sal
{
   namespace detail
   {
      inline thread_local uint32_t session_operation_depth = 0;
   }

   class allocator;
   class read_lock;

   template <typename T>
   class smart_ptr;

   template <typename T>
   class smart_ref;

   class allocator_session;
   class allocator_session_ptr;
   class transaction;
   using transaction_ptr = std::unique_ptr<transaction>;

   class read_lock;
   class alloc_header;

   class allocator_session
   {
     public:
      class operation_scope
      {
        public:
         explicit operation_scope(bool entered = false) noexcept : _entered(entered) {}
         operation_scope(const operation_scope&)            = delete;
         operation_scope& operator=(const operation_scope&) = delete;
         operation_scope(operation_scope&& other) noexcept : _entered(other._entered)
         {
            other._entered = false;
         }
         operation_scope& operator=(operation_scope&& other) noexcept
         {
            if (this != &other)
            {
               release();
               _entered       = other._entered;
               other._entered = false;
            }
            return *this;
         }
         ~operation_scope() { release(); }

        private:
         void release() noexcept
         {
            if (!_entered)
               return;
            assert(detail::session_operation_depth > 0);
            --detail::session_operation_depth;
            _entered = false;
         }

         bool _entered = false;
      };

      /**
       * Returns an object that prevents the compactor from overwriting data 
       * that has been moved but for which this thread may still be reading the
       * old location. This is a wait-free atomic load/store operation. If any
       * thread attempts to dereference data without this lock debug builds will
       * assert, but release builds will not because holding the lock is an
       * invariant. This method is reentrant so the same thread can call it
       * multiple times.
       */
      [[nodiscard]] read_lock lock() noexcept;

      uint64_t get_total_allocated_objects() const noexcept;
      uint64_t get_pending_release_count() const noexcept;

      /// Segment allocation stats (for profiling).
      uint64_t seg_alloc_count() const noexcept { return _seg_alloc_count; }
      uint64_t seg_alloc_ns() const noexcept { return _seg_alloc_ns; }

      /// Grain-aligned object capacity, excluding the footer and terminal marker.
      /// Owner thread only: consume this observation before another allocation/sync.
      static constexpr uint32_t fresh_allocation_capacity =
          (segment_size - mapped_memory::segment_footer_size - cacheline_size) /
          cacheline_size * cacheline_size;
      uint32_t current_allocation_capacity() const noexcept
      {
         if (!_alloc_seg_ptr)
            return fresh_allocation_capacity;
         if (_alloc_seg_ptr->is_finalized())
            return 0;
         const auto pos = _alloc_seg_ptr->get_alloc_pos();
         return pos < fresh_allocation_capacity ? fresh_allocation_capacity - pos : 0;
      }

      /// Abandon the active tail. Normal finalization/sync credits it exactly once.
      void next_allocation_segment() { finalize_active_segment(); }

      /**
       * Called by a writer BEFORE an operation that will allocate up to `bytes`: makes
       * sure the store can give them, or throws sal::storage_full while nothing has been
       * changed yet. Afterwards the operation's allocations do not fail for lack of room
       * as long as they stay within `bytes`.
       *
       * The check is one comparison while the session's segment has the room. When it has
       * not, the session is promised the segments the operation may open (a count held by
       * the allocator; no segment is touched) and keeps the promise until it opens them.
       * Not on the path of a lookup or of a commit.
       */
      inline void ensure_write_space(uint64_t bytes);
      /**
       * True when no allocation of the write in progress can be refused. That is the
       * case when all of these hold:
       *  - ensure_write_space(bytes) has returned for this write, so the session's
       *    segment has `bytes` of room or the session holds promises for segments that
       *    exist with their storage (allocator::claim_segments), and the write is one
       *    of those it was granted control blocks and counters for
       *    (allocator::grant_metadata);
       *  - the write stays within `bytes` (the engine's write_path_budget is a bound,
       *    and a value is allocated once per write);
       *  - the store can grow, its last attempt to grow did not end in an I/O error,
       *    and the session's segment is not one of the reserve (a write on a store at
       *    its limit is given no benefit of the doubt);
       *  - no test hook is installed that refuses allocations on purpose.
       * The first is what ensure_write_space establishes. The second is checked at
       * every allocation where admission is tracked (debug builds, which assert it, and
       * the test build, which counts what exceeds it: admission_overruns). The last two
       * are tested here. An engine may change nodes in place over several allocations
       * only when this is true, and must work on a copy otherwise.
       *
       * It is not a promise that nothing throws: an allocation can still end with an
       * error that is not a full store (std::bad_alloc, an I/O error that arrives
       * between this test and the allocation). An engine that changed nodes in place
       * must treat any exception that leaves the write as having left it half done.
       */
      bool refusal_impossible() const noexcept;
#ifdef SAL_TRACK_ADMISSION
      /// The write in progress has allocated no more than it announced, with `more`
      /// bytes still to come.
      bool within_admission(uint64_t more) const noexcept
      {
         return !admission().admitted || admission().allocated + more <= admission().admitted;
      }
      /// What the last write announced, and what has been allocated since.
      uint64_t admitted_bytes() const noexcept { return admission().admitted; }
      uint64_t allocated_bytes() const noexcept { return admission().allocated; }
      /// Allocations of this session that took a write past what it had announced.
      uint64_t admission_overruns() const noexcept { return admission().overruns; }
#endif
      /// [testing] Forget what this session was granted, so that its next write asks
      /// again (a test that changes what the pools report does this).
      void testing_forget_admission() noexcept;
      /// Keep at most `keep` promised segments (after an operation that asked for many
      /// and did not open them all).
      void trim_promises(uint32_t keep = 1) noexcept;
      /// The same for a background thread: false instead of an exception, and only
      /// segments that exist are promised.
      bool try_ensure_background_space(uint64_t bytes);

      /**
       * While one of these lives, the operations of this session may use the part of
       * the store's reserve that is kept for operations that free more than they take
       * (a remove copies the path to its key before the old path is freed).
       */
      class reserve_use
      {
         allocator_session* _s;

        public:
         explicit reserve_use(allocator_session* s) noexcept : _s(s) { ++_s->_reserve_ok; }
         reserve_use(const reserve_use&)            = delete;
         reserve_use& operator=(const reserve_use&) = delete;
         ~reserve_use() { --_s->_reserve_ok; }
      };
      [[nodiscard]] reserve_use use_reserve() noexcept { return reserve_use(this); }


      /// DEBUG: Call visitor(ptr_address, ref_count, alloc_header*) for each live object
      template <typename Visitor>
      void for_each_live_object(Visitor&& visitor) const noexcept;

      template <typename T>
      [[nodiscard]] ptr_address alloc(auto&&... args)
      {
         return this->alloc<T>(T::alloc_size(std::forward<decltype(args)>(args)...), alloc_hint{},
                               std::forward<decltype(args)>(args)...);
      }
      template <typename T>
      [[nodiscard]] smart_ptr<T> smart_alloc(auto&&... args)
      {
         return this->smart_alloc<T>(T::alloc_size(std::forward<decltype(args)>(args)...),
                                     alloc_hint{}, std::forward<decltype(args)>(args)...);
      }

      template <typename T>
      [[nodiscard]] ptr_address alloc(alloc_hint hint, auto&&... args)
      {
         return this->alloc<T>(T::alloc_size(std::forward<decltype(args)>(args)...), hint,
                               std::forward<decltype(args)>(args)...);
      }
      template <typename T>
      [[nodiscard]] smart_ptr<T> smart_alloc(alloc_hint hint, auto&&... args)
      {
         return this->smart_alloc<T>(T::alloc_size(std::forward<decltype(args)>(args)...), hint,
                                     std::forward<decltype(args)>(args)...);
      }

      template <typename T>
      [[nodiscard]] ptr_address alloc(uint32_t size, alloc_hint hint, auto&&... args);

      template <typename T>
      [[nodiscard]] smart_ptr<T> smart_alloc(uint32_t   size,
                                             alloc_hint hint,
                                             auto&&... args);

      template <typename To, typename From>
      [[nodiscard]] smart_ref<To> realloc(const smart_ref<From>& ptr, auto&&... args)
      {
         return this->realloc<To>(ptr, To::alloc_size(std::forward<decltype(args)>(args)...),
                                  std::forward<decltype(args)>(args)...);
      }
      template <typename To, typename From>
      [[nodiscard]] smart_ref<To> realloc(const smart_ref<From>& ptr,
                                          uint32_t               size,
                                          auto&&... args);

      /// Like realloc but allows ref > 1 (MVCC: atomically redirect shared CB to new data).
      template <typename To, typename From>
      [[nodiscard]] smart_ref<To> mvcc_realloc(const smart_ref<From>& ptr, auto&&... args)
      {
         return this->mvcc_realloc<To>(ptr, To::alloc_size(std::forward<decltype(args)>(args)...),
                                       std::forward<decltype(args)>(args)...);
      }
      template <typename To, typename From>
      [[nodiscard]] smart_ref<To> mvcc_realloc(const smart_ref<From>& ptr,
                                               uint32_t               size,
                                               auto&&... args);

      template <typename T>
      [[nodiscard]] T* copy_on_write(smart_ref<T>& ptr);

      template <typename T = alloc_header>
      [[nodiscard]] smart_ptr<T> get_root(root_object_number ro) noexcept;

      /**
       * Sets the root object for the session.
       * 
       * @param ro The root object number to set.
       * @param ptr The smart pointer to set the root object to.
       * @return The previous root object.
       */
      template <typename T>
      smart_ptr<T> set_root(root_object_number ro, smart_ptr<T> ptr, sync_type) noexcept;

      template <typename T, typename U>
      smart_ptr<T> cas_root(root_object_number ro,
                            smart_ptr<T>       expect,
                            smart_ptr<U>       desired,
                            sync_type) noexcept;

      /**
       * Returns a transaction object that can be used to modify the root object.
       * The transaction object will be released when the transaction is committed or
       * aborted.
       */
      transaction_ptr       start_transaction(root_object_number ro) noexcept;
      allocator_session_ptr get_session_ptr() noexcept;

      /// Allocate a custom control block with no segment-backed data.
      /// Stores a user-defined value (up to 41 bits) in the location field.
      /// Returns a ptr_address with ref count = 1.
      /// Throws sal::storage_full when every control block is in use and their files cannot
      /// grow.
      [[nodiscard]] ptr_address alloc_custom_cb(uint64_t user_value);

      /// Read the user-defined value from a custom control block.
      /// Precondition: adr was allocated via alloc_custom_cb().
      uint64_t read_custom_cb(ptr_address adr) const noexcept;

      /// Read a custom control block only if the address is live and has the
      /// custom marker. Crash recovery must not trust root metadata blindly.
      std::optional<uint64_t> try_read_custom_cb(ptr_address adr) const noexcept;

      /// Check if a control block is custom (no segment data).
      /// The {active=0, pending_cache=1} bit pattern marks custom CBs.
      static bool is_custom_cb(control_block_data cbd) noexcept;

      /// Range-refcount block helpers (a custom CB whose ref = share count and whose
      /// user value packs nibble counters). share = the block's reference count.
      uint32_t custom_cb_share(ptr_address adr) const noexcept;
      /// CAS the packed user value (nibbles), preserving the share count. Returns false
      /// if the value moved under us — caller re-reads via read_custom_cb and retries.
      bool custom_cb_cas_value(ptr_address adr, uint64_t expect, uint64_t desired) noexcept;

      /**
       * This is to be used if and only if the user has taken ownership of the
       * ptr_address via smart_ptr<T>::take() and is now using manual memory
       * management.
       */
      void release(ptr_address adr) noexcept;

      /**
       * This is to be used if and only if the address is the last reference to the
       * object.
       */
      void final_release(ptr_address adr) noexcept;

      /**
       * This is to be used if and only if the user has taken ownership of the
       * ptr_address via smart_ptr<T>::take() and is now using manual memory
       * management.
       */
      void retain(ptr_address adr);

      // ── per-range branch-set refcounts (forward to allocator's implicit_ref_pool) ──
      // The engine batches a big node's child retain/release into 8 per-range counters; these
      // forward to the shared pool. Defined in allocator_session_impl.hpp (allocator complete
      // there). See doc/micro_refcount.md.
      ptr_address                rr_alloc_fresh();
      std::optional<ptr_address> rr_alloc_in_region(const implicit_ref_hint& h);
      [[nodiscard]] bool         rr_try_retain(ptr_address a);
      [[nodiscard]] bool         rr_release(ptr_address a);
      uint8_t                    rr_count(ptr_address a);

      template <typename T = alloc_header>
      [[nodiscard]] smart_ref<T> get_ref(ptr_address adr) noexcept;

      // Non-faulting validity check: true iff `adr` indexes a live, allocated control
      // block (in-bounds zone + not free + not a tombstone). Lets callers verify a
      // child pointer BEFORE get_ref() would index out of bounds and SIGBUS. Cheap
      // (one bound compare + one load); intended for debug/diagnostic guards.
      bool is_resolvable(ptr_address adr) noexcept
      {
         if (adr == null_ptr_address || is_reserved_ptr_address(adr))
            return false;
         return _ptr_alloc.try_get(adr) != nullptr;
      }

      inline void prefetch(ptr_address adr) const noexcept;
      inline bool is_read_only(ptr_address adr) const noexcept;

      template <typename UserData>
      void sync(sync_type st, const runtime_config& cfg, UserData user_data = 0)
      {
         static_assert(std::is_trivially_copyable_v<UserData>, "UserData must be POD");
         sync(st, cfg, std::span<char>(reinterpret_cast<char*>(&user_data), sizeof(UserData)));
      }
      // everything allocated and modified by this session since the last
      // call to sync will be saved to disk
      void sync(sync_type st, const runtime_config& cfg, std::span<char> user_data = {});
      void sync(sync_type st);

      ~allocator_session();
      allocator&               get_allocator() const noexcept { return _sega; }
      allocator_session_number get_session_num() const noexcept { return _session_num; }

      /// Read-session policy: spill EVERY last-ref release to the background release thread
      /// instead of destroying inline. A reader dropping a pinned snapshot must not pay the
      /// dead lineage's destroy cascade on its own thread — that work belongs to the releaser.
      void set_defer_destroy(bool defer) noexcept { _defer_destroy = defer; }
      /// The number the next commit of `ro` carries (see make_sync_root_info).
      uint64_t next_root_commit(root_object_number ro) const noexcept;
      [[nodiscard]] operation_scope record_operation(mapped_memory::session_operation op,
                                                     uint64_t count = 1) noexcept;
      /// Counts one public operation of an engine in this session's own row of
      /// session_ops.bin: a load and a store on a cache line no other session writes
      /// (see session_operation_slot::add_by_owner). No nesting guard: the caller
      /// counts at its public entry points only. The thread using the session calls it.
      void count_operation(mapped_memory::session_operation op, uint64_t count = 1) noexcept
      {
         _op_slot->add_by_owner(op, count);
      }

     private:
      /// A segment::sync of this session has returned. It writes a sync header exactly
      /// when it moves the allocation position (nothing else in it does), and the
      /// header's region is what it moved it by: counted in the session's own row
      /// (store_health::syncs, sync_padding_bytes). Measurement only.
      void count_sync(uint32_t pos_before, uint32_t pos_after) noexcept
      {
         if (pos_after != pos_before)
            _op_slot->add_sync_by_owner(pos_after - pos_before);
      }

     public:


     private:
      friend class transaction;
      smart_ptr<alloc_header> transaction_commit(root_object_number      ro,
                                                 smart_ptr<alloc_header> desired,
                                                 sync_type               st) noexcept;
      void                    transaction_abort(root_object_number ro) noexcept;

      friend class read_lock;
      friend class allocator_session_ptr;
      friend class allocator;
      template <typename T>
      friend class smart_ptr;
      template <typename T>
      friend class smart_ref;
      template <typename T>
      friend class modify_guard;

      template <typename T>
      T*             get(location loc) noexcept;
      control_block& get(ptr_address adr) noexcept { return _ptr_alloc.get(adr); }

      void retain_read_lock() noexcept;
      void release_read_lock() noexcept;

      void init_active_segment();
      void finalize_active_segment();
      void drain_dirty_segments(sync_type st, const runtime_config& cfg, std::span<char> user_data);

      //   void end_modify();
      //   bool try_modify_segment(segment_number segment_num);

      allocator_session(allocator& a, allocator_session_number ses_num);
      allocator_session()                                    = delete;
      allocator_session(const allocator_session&)            = delete;
      allocator_session& operator=(const allocator_session&) = delete;

      inline void record_freed_space(const alloc_header* obj, const char* tag) noexcept;

      /**
       * Check if a node location has been synced to disk.
      inline bool is_synced(location loc) const;
       */
      inline bool is_read_only(location loc) const noexcept;

      /// requires segment be owned by this session and loc not on read-only page
      inline bool can_modify(location loc) const noexcept;

      /**
       * Get the cache difficulty value which is used for determining read bit updates
       */
      inline uint64_t get_cache_difficulty() const noexcept;

      /**
       * Check if an object should be cached based on its size and difficulty threshold
       * @param adr The control block address being dereferenced
       * @param size The size of the object in bytes
       * @return true if the object should be cached, false otherwise
       */
      inline bool should_cache(ptr_address adr, uint32_t size) noexcept;

      /**
       * Generate a random number for cache decisions
       * @return A random 64-bit number
       */
      inline uint64_t get_random() noexcept;

      /**
       * Reclaims the most recently allocated size bytes
       */
      bool unalloc(uint32_t size);

      template <typename T>
      std::pair<location, T*> alloc_data(uint32_t size, auto&&... args);
      template <typename T>
      std::pair<location, T*> alloc_data_vage(uint32_t size, msec_timestamp vage, auto&&... args);

      /// The destination of a copy of a live object: constructs T(size, args...) at the
      /// allocation position of the session's segment and leaves the position where it
      /// is, so that nothing that walks the segment (recovery, above all) finds a header
      /// with the object's address in front of bytes that are not the object yet. The
      /// caller writes the content and calls publish_copy(); until then it must not
      /// allocate from this session. A copy that is not wanted after all is simply not
      /// published.
      template <typename T>
      std::pair<location, T*> reserve_copy(uint32_t size, msec_timestamp vage, auto&&... args);
      /// Advances the allocation position over the copy reserve_copy() gave, now whole.
      void publish_copy(const alloc_header* head, uint32_t size);

      /**
       * Set the allocation policy for the session
       * 
       * @param alloc_to_pinned true if the session should allocate to pinned segments when it needs
       * to allocate more memory.
       */
      void set_alloc_to_pinned(bool alloc_to_pinned) { _alloc_to_pinned = alloc_to_pinned; }

      /// Position the most frequently used members at the beginning of the class
      /// to reduce cache misses since the session is queiried for every dereference
      /// of an address or locaiton.

      // cache these pointers from sega._block_allocator()... and sega._control_block_alloc...
      // so that users of the session can have faster indexing with less indirection.
      // Sessions are separate heap objects, each used by one thread at a time. Whatever
      // the heap puts next to one (another thread's session, cursor or transaction) must
      // not share a cache line with its fields: the pointers at the start are read at
      // every lookup, the count of pointers to the session is written at every copy of
      // one. The two guards keep that independent of the object's size (24 bytes more
      // or less in the object, unguarded, is a fifth of the speed of reads). They are
      // inside the object rather than an over-alignment of it, so that the session
      // stays where the heap puts the objects that are used with it.
      char _guard_front[ucc::hardware_cacheline_size] = {};

      char*                        _block_base_ptr;
      control_block*               _control_block_base_ptr;
      int                          _nested_read_lock = 0;
      allocator_session_number     _session_num;  // index into _sega's active sessions list
      rcache_queue_type&           _rcache_queue;
      release_queue_type&          _release_queue;
      allocator&                   _sega;
      control_block_alloc&         _ptr_alloc;
      mapped_memory::segment*      _alloc_seg_ptr  = nullptr;
      mapped_memory::segment_meta* _alloc_seg_meta = nullptr;

      // RNG for cache decisions (read-cache sampling), seeded per session. Where its 32
      // bytes lie is a measured choice, and a different one per architecture:
      //  - Apple silicon (128-byte lines): HERE, between the pointers above, which every
      //    operation reads, and the fields below, which every write changes. With the
      //    fields below directly behind the pointers and the RNG after them, bulk
      //    inserts are 1.5 to 2% slower (fair_bank `load`: 23 of 24 pairs, and 8 of 8
      //    in two full runs; 40 bytes of padding in its place do what the RNG does, a
      //    larger object alone does nothing, the guards make no difference).
      //  - x86-64 (64-byte lines): after those fields. Between them it was ahead in 15
      //    of 40 pairs of `load` and in 5 of 16 pairs of mixed writes, on a server too
      //    busy to say more than "no gain".
      // Why the distance matters on the one and not on the other was not established.
      // Do not move it without measuring `load` on both.
#if defined(__aarch64__) || defined(__arm__)
#define SAL_SESSION_RNG_BEFORE_WRITE_STATE 1
      lehmer64_rng _session_rng{0};  // 32 bytes; seeded by the constructor
#endif

      // The rest of what a write touches at every operation: the queue of segments to
      // sync, this session's read lock, the admission state, the destroy budget and the
      // count of pointers to the session.
      mapped_memory::dirty_segment_queue& _dirty_segments;
      // Reference to the session read lock from read_lock_queue
      mapped_memory::session_rlock&       _session_rlock;
      segment_number                      _alloc_seg_num   = segment_number(-1);
      bool                                _alloc_to_pinned = true;
      // What a write's admission looks at (ensure_write_space) beside the segment
      // pointer.
      // The active segment was opened for a remove while the store could not grow: it
      // is part of the reserve, and ordinary writes do not go into it until the store
      // can grow again.
      bool     _segment_of_reserve  = false;
      bool     _promises_of_reserve = false;  // promises given to a remove: not for other writes
      /// When set (read sessions), EVERY last-ref release spills to the background release
      /// thread instead of destroying inline: a reader dropping a pinned snapshot must not run
      /// the dead lineage's destroy cascade on its own thread (that is the writer's garbage).
      bool _defer_destroy = false;
      // Writes this session may still start without asking the allocator for control
      // blocks and counters.
      uint32_t _meta_writes = 0;
      // Segments the allocator has promised this session (allocator::claim_segments).
      uint32_t _seg_promises = 0;
      // Remaining inline-destroy node budget for the release cascade currently unwinding on THIS
      // session (single-thread-owned, so a plain member is the right scope — no TLS/global).
      // UINT32_MAX = not in a cascade; the recursive type_ops.destroy → release(child) chain seeds
      // it on the top-level call, decrements per node, and spills the remainder to the background
      // release thread once it hits 0 so one drop can't stall the writer unboundedly.
      uint32_t _destroy_budget = UINT32_MAX;
      int      _ref_count      = 1;

#ifndef SAL_SESSION_RNG_BEFORE_WRITE_STATE
      lehmer64_rng _session_rng{0};  // (see above)
#endif


      // ── Segment allocation stats (for profiling merge drain) ───────
      // This session's row of session_ops.bin (count_operation). Never null.
      mapped_memory::session_operation_slot* _op_slot = nullptr;
      uint64_t _seg_alloc_count   = 0;  ///< Number of init_active_segment() calls.
      uint64_t _seg_alloc_ns      = 0;  ///< Cumulative nanoseconds in init_active_segment().
      void prepare_alloc(uint32_t size, msec_timestamp vage);
      void reserve_data_space(uint32_t size);
      void replace_active_segment();

     public:
      /// The store's own background sessions (compactor, release thread) are not
      /// active write sessions: see allocator::active_write_sessions. Called before the
      /// session takes a segment.
      void exclude_from_write_sessions() noexcept
      {
         count_as_segment_holder(-1);
         _counts_as_writer = false;
      }

     private:
      void claim_write_space(uint64_t bytes);
      uint32_t segments_for(uint64_t bytes) const noexcept
      {
         return bytes <= fresh_allocation_capacity
                    ? 1
                    : uint32_t(bytes / fresh_allocation_capacity) + 2;
      }
      uint32_t _meta_grant           = 0;  // the size of the grant _meta_writes is left of
      uint32_t _reserve_ok         = 0;       // live reserve_use guards
      bool     _background         = false;   // the compactor's session
      bool     _ending             = false;   // its destructor has begun
      /**
       * `bytes` of segment `seg` were just counted as freed that hold no object: a
       * sync header of this session with its padding, or the end of a segment this
       * session has done with. In the compactor's session, while it runs, they are
       * what its copying left unused, and are recorded as that: the header that ends
       * a pass, and the end of a segment the next copy did not fit in. A copy of the
       * segment would leave the like again (allocator::freed_to_gain). Not recorded,
       * and so freed space like any other:
       *
       *  - a writer's: its segment holds a sync header for every commit, and a copy
       *    of it holds one;
       *  - what a session leaves whose destructor has begun: the end of the segment
       *    it was filling, where nothing was refused, and of any other it had not
       *    synced yet. A copy of what such a segment holds into a segment that is
       *    being filled gives the rest back;
       *  - an end of half a segment or more. An object of more than half a segment
       *    was refused there, and what lies before the end is less than the end:
       *    copied into the room another segment has, it gives the end back (13 MiB
       *    of small objects, closed by one of 20 MiB, kept 19 MiB for as long as one
       *    of them lived). The passes end all the same: it takes an object of more
       *    than half a segment to leave such an end, and that object is then in a
       *    segment whose own end is under half and recorded, so nothing brings it
       *    past a second time.
       */
      void count_unused(segment_number seg, uint32_t bytes) noexcept;
      // allocator::active_write_sessions: whether this session is counted there while
      // it holds a segment (false for the store's own background sessions), and the
      // queue it is counted under now (1 pinned, 0 unpinned, -1 not counted).
      bool     _counts_as_writer   = true;
      int8_t   _counted_queue      = -1;
      void     count_as_segment_holder(int queue) noexcept;
      void     retire_active_segment();


      friend class allocator_session_ptr;
      friend class allocator;
      void end_session();
      void retain_session() { ++_ref_count; }
      alignas(uint64_t) unsigned char _guard_back[ucc::hardware_cacheline_size] = {};
#ifdef SAL_TRACK_ADMISSION
      // What the last write announced (0: this session announces nothing), what has been
      // allocated since, and how many allocations went past it.
      struct admission_track
      {
         uint64_t admitted, allocated, overruns;
      };
      static_assert(sizeof(admission_track) <= sizeof(_guard_back));
      admission_track& admission() noexcept
      {
         return *reinterpret_cast<admission_track*>(_guard_back);
      }
      const admission_track& admission() const noexcept
      {
         return *reinterpret_cast<const admission_track*>(_guard_back);
      }
#endif

   };  // end of class allocator_session

   /**
    * A non-atomic reference counted smart pointer that will release the allocator_session 
    * when it goes out of scope, do not pass this pointer to another thread.
    */
   class allocator_session_ptr
   {
     public:
      explicit allocator_session_ptr(allocator_session* session_ptr) : _session_ptr(session_ptr) {}
      allocator_session_ptr(allocator_session* session_ptr, bool retain) : _session_ptr(session_ptr)
      {
         if (retain) [[likely]]
            _session_ptr->retain_session();
      }
      ~allocator_session_ptr()
      {
         if (_session_ptr)
            _session_ptr->end_session();
      }

      allocator_session_ptr(const allocator_session_ptr& other) : _session_ptr(other._session_ptr)
      {
         if (_session_ptr)
            _session_ptr->retain_session();
      }
      allocator_session_ptr(allocator_session_ptr&& other) : _session_ptr(other._session_ptr)
      {
         other._session_ptr = nullptr;
      }
      allocator_session_ptr& operator=(const allocator_session_ptr& other)
      {
         if (this == &other)
            return *this;
         if (other._session_ptr)
            other._session_ptr->retain_session();
         if (_session_ptr)
            _session_ptr->end_session();
         _session_ptr = other._session_ptr;
         return *this;
      }
      allocator_session_ptr& operator=(allocator_session_ptr&& other)
      {
         std::swap(_session_ptr, other._session_ptr);
         return *this;
      }

      allocator_session* operator->() const { return _session_ptr; }
      allocator_session& operator*() const { return *_session_ptr; }
      allocator_session* get() const { return _session_ptr; }

     private:
      allocator_session* _session_ptr;
   };

}  // namespace sal
#include <sal/read_lock.hpp>
