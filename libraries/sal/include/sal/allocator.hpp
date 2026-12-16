#pragma once
#include <array>
#include <cstdint>
#include <functional>
#include <memory>
#include <new>
#include <ucc/padded_atomic.hpp>
#include <stdexcept>
#include <sal/storage_full.hpp>
#include <sal/alloc_header.hpp>
#include <sal/block_allocator.hpp>
#include <sal/control_block_alloc.hpp>
#include <sal/crash_point.hpp>
#include <sal/implicit_ref_pool.hpp>
#include <sal/debug/free_range_tracker.hpp>
#include <sal/mapped_memory/allocator_state.hpp>
#include <sal/compaction_policy.hpp>
#include <sal/health.hpp>
#include <sal/mapped_memory/session_op_stats.hpp>
#include <sal/seg_alloc_dump.hpp>
#include <sal/segment_thread.hpp>
#include <sal/verify.hpp>
#include <shared_mutex>
#include "sal/config.hpp"

namespace sal
{
   class allocator_session;
   class allocator_session_ptr;
   class read_lock;

   /**
    * Indicates the nature of an unclean shutdown to guide recovery strategy.
    */
   enum class recovery_mode
   {
      none,              ///< clean shutdown, no recovery needed
      deferred_cleanup,  ///< mark ref counts stale, defer leak reclamation — O(1)
      app_crash,         ///< OS was fine, just fix ref counts — O(live objects)
      power_loss,        ///< validate sync checksums, truncate torn tails, rebuild
      full_verify        ///< deep per-object checksum verification (maintenance tool)
   };

   /**
    * Thrown by recovery when a reference reachable from a root does not resolve
    * to an object. Nothing has been freed or reclaimed when it is thrown.
    */
   class recovery_error : public std::runtime_error
   {
     public:
      using std::runtime_error::runtime_error;
   };

   /**
    * Exception thrown when a write is attempted on a corruption-halted database.
    */
   class corruption_error : public std::runtime_error
   {
     public:
      using std::runtime_error::runtime_error;
   };

   /**
    * A thread-safe smart allocator that manages objects derived from
    * sal::alloc_header.  Objects returned are reference counted and
    * persistent on disk and when sync() is called they become write-locked
    * but users can continue to copy-on-write without blocking. 
    * 
    * Example Usage:
    * ```
    *  allocator a( "db")
    *  alloc_session_ptr s = db.create_session();
    *  smart_ptr<node> n = s->alloc<node>( size, alloc_hint(), constructor args...);
    *  /// use n, then save it to a global #0 
    *  s.set_root( root_object_number(0), std::move(n) );
    *
    *  /// any thread that wishes to modify root 0 without conflict 
    *  transaction_ptr t = s->start_transaction(root_object_number(0));
    *  smart_ptr<node>& r0 = t.root(); // modify this to update temp state
    *  t->commit(sync_type::fsync); // to commit changes to r0 
    *  t->abort(); // to abandon changes... or simply let t go out of scope.
    *
    * ```
    */
   class allocator
   {
     public:
      /// 64 bits for session id
      static constexpr uint32_t max_session_count = 64;

      allocator(std::filesystem::path dir, runtime_config cfg = runtime_config(),
                bool start_threads_now = true);
      ~allocator();

      template <typename T>
      void register_type_ops(const object_type_ops& ops) noexcept
      {
         static_assert(uint8_t(T::type_id) < 128, "type_id out of range");
         if (_types_sealed) [[unlikely]]
         {  // registration AFTER background threads start = the startup race
            // this seal exists to kill (compactor walking objects whose ops
            // aren't installed yet). Programmer error: fail loudly, both modes.
            SAL_ERROR("register_type_ops({}) after start_background_threads()",
                      uint32_t(T::type_id));
            std::abort();
         }
         _type_ops[uint8_t(T::type_id)] = &ops;
         _registered_type_bits[uint8_t(T::type_id) >> 6] |= 1ull
                                                            << (uint8_t(T::type_id) & 63);
      }

      template <typename T>
      void register_type_ops() noexcept
      {
         register_type_ops<T>(default_object_type_ops<T>());
      }

      bool is_registered_type(header_type type) const noexcept
      {
         return (_registered_type_bits[uint8_t(type) >> 6] >> (uint8_t(type) & 63)) & 1;
      }

      const object_type_ops& type_ops(header_type type) const noexcept
      {
         // Unregistered types silently get alloc_header's default ops (wrong
         // destroy/compact semantics). Programmer error — debug-only check;
         // version-skew across database opens is enforced ONCE per open by the
         // persisted type bitset in start_background_threads().
         assert((is_registered_type(type) || uint8_t(type) < uint8_t(header_type::start_user_type)) &&
                "object type used before register_type_ops");
         return *_type_ops[uint8_t(type)];
      }

      const object_type_ops& type_ops(const alloc_header* obj) const noexcept
      {
         return type_ops(obj->type());
      }

      /**
       * @brief Initialize shared ownership for cross-thread shared_smart_ptr use.
       *
       * The allocator is typically a direct member of database, not managed
       * by shared_ptr. This stores an aliasing shared_ptr that shares
       * ownership with the parent, so shared_from_this() works correctly.
       *
       * Must be called after the parent object is managed by shared_ptr.
       */
      template <typename Parent>
      void init_shared_ownership(std::shared_ptr<Parent> parent)
      {
         _self = std::shared_ptr<allocator>(std::move(parent), this);
      }

      std::shared_ptr<allocator> shared_from_this() { return _self.lock(); }

      void start_background_threads();
      /// Returns when the threads have ended. The compactor finishes the segment it is
      /// copying first, and the sync that ends it: the stop waits that long.
      void stop_background_threads();
      /// [testing] Stop ONLY the compactor thread (provider/release/decay keep running).
      /// Lets a test isolate compactor interplay: run a workload with relocation disabled
      /// and compare allocation accounting against a normal run.
      void stop_compactor_thread();

      void set_runtime_config(const runtime_config& cfg);
      // Inspect the effective settings (including platform memory-limit clamps).
      // Callers must serialize this with set_runtime_config().
      runtime_config get_runtime_config() const { return _mapped_state->_config; }

      /// Returns the allocator_session for the calling thread, creating one if
      /// none exists.  Sessions are stored in thread_local storage and are
      /// 1:1 with (thread, allocator) pairs.
      ///
      /// Sessions are EXPLICIT objects (get_session/TLS removed, Dan): each
      /// component owns the sessions it creates. The only concurrency rule:
      /// two threads must not be ACTIVE on one session at the same time —
      /// serialized cross-thread use (e.g. an asio strand) is legal.
      allocator_session_ptr create_session();
      /// Thread-safe sessionless release: post from ANY thread; the release
      /// thread (which owns its own session) applies it. The path for
      /// dropping cross-thread shared roots without holding a session.
      void post_release(ptr_address adr) noexcept;

      seg_alloc_dump dump() const;

      /**
       * Where the store stands against its limits. Cheap (one statvfs, a few loads):
       * callable from any thread, as often as a node wants to report it.
       */
      storage_usage storage() const;

      /**
       * The store's health figures, read passively: atomics of the mapped header, of
       * session_ops.bin and of the control-block header, and a few atomics of this
       * object. No segment is read (data or footer), no lock is taken, nothing is
       * allocated, the filesystem is not asked. Any thread, a session or not, while
       * writers, the compactor and the provider run; see sal/health.hpp for what the
       * figures may disagree by. (dump() and storage() are not passive: dump reads
       * every segment's footer, both stat every file of the store.)
       */
      store_health health() const noexcept;

      /**
       * The meta of the first `capacity` segments (vage, freed space, flags), as it
       * lies in the header: for a map of the segments. Returns how many were written:
       * min(capacity, segments in the file). As passive as health().
       */
      uint32_t health_segments(segment_health* out, uint32_t capacity) const noexcept;

      /**
       * What moving segment `seg` can give back: its freed space without what the
       * compactor's own copying left unused in it, and all of its freed space once
       * nothing in it is live. What the compactor's passes choose by, and what
       * health() counts compactable segments by (freed_to_gain has the reason).
       */
      uint32_t segment_freed_to_gain(segment_number seg) const noexcept
      {
         return freed_to_gain(seg, _mapped_state->_segment_data.get_freed_space(seg));
      }

      /// What health() reports as prior_shutdown: the engine says what it found in
      /// the `shutdown` record before it opened the store (the record says "open"
      /// from then on).
      void set_prior_shutdown(health_prior_shutdown state) noexcept
      {
         _health_prior_shutdown.store(uint8_t(state), std::memory_order_relaxed);
      }

      /// Segments kept out of ordinary writes once the store cannot grow: the last
      /// `compactor_reserve_segments` are for the compactor alone, the
      /// `remove_reserve_segments` above them for removes (allocator_session::use_reserve).
      static constexpr int64_t compactor_reserve_segments = 2;
      static constexpr int64_t remove_reserve_segments    = 2;
      static constexpr int64_t reserve_segments =
          compactor_reserve_segments + remove_reserve_segments;

      /// [testing] Make the allocator believe its filesystem has this much free space
      /// (-1: ask the filesystem). The seam for "the disk is full".
      void testing_set_free_disk_space(int64_t bytes) noexcept
      {
         _testing_free_disk_at_size.store(_block_alloc.file_size(), std::memory_order_relaxed);
         _testing_free_disk.store(bytes, std::memory_order_release);
      }
      /// [testing] How many of the deadest segments a store that cannot grow considers
      /// together (64). A test narrows it to see on a small store what a large one does:
      /// what matters is the share of the store's segments the window covers.
      void testing_set_deadest_window(size_t segments) noexcept
      {
         _deadest_window.store(segments, std::memory_order_relaxed);
      }
      /// [testing] Where the segment file is mapped and how many bytes of it: for the
      /// test that makes it inaccessible and then calls health().
      std::pair<void*, uint64_t> testing_segment_mapping() const noexcept
      {
         return {_block_alloc.base(), _block_alloc.file_size()};
      }
      /// [testing] Count `slots` control blocks more as in use (control_block_alloc).
      void testing_withhold_control_blocks(uint64_t slots) noexcept
      {
         _ptr_alloc.testing_withhold_slots(slots);
      }
      /// [testing] The next `count` attempts to add a zone of control blocks (or, with
      /// `counters`, of share counters) are refused with `error`.
      void testing_fail_zone_growth(uint32_t count, int error, bool counters = false)
      {
         if (counters)
            _iref.testing_fail_zone_growth(count, error);
         else
            _ptr_alloc.testing_fail_zone_growth(count, error);
      }
      /// [testing] The next `count` block reservations of the segment file fail with `error`.
      void testing_fail_reservations(uint32_t count, int error, bool partial = false) noexcept
      {
         _block_alloc.testing_fail_reservations(count, error, partial);
      }

      /// Walk all objects reachable from root objects and sum their allocated sizes.
      /// Returns total bytes occupied by live, reachable objects.
      uint64_t reachable_size();

      /// Linear scan of all segments comparing actual dead space to estimated freed space.
      /// For each read-only segment, walks all objects and checks whether the control block
      /// still points at that location. Returns per-segment data for diagnostics.
      struct segment_freed_audit
      {
         segment_number seg;
         uint64_t       estimated_freed = 0;  // from get_freed_space()
         uint64_t       actual_dead     = 0;  // objects whose CB points elsewhere or ref==0
         uint64_t       actual_live     = 0;  // objects whose CB still points here with ref>0
         uint64_t       total_objects   = 0;
         uint64_t       sync_headers    = 0;  // sync header bytes
      };
      std::vector<segment_freed_audit> audit_freed_space();

      /// Total pending releases across all session queues
      inline uint64_t total_pending_releases() const;

      /// Truncate trailing free segments from the segment file to reclaim disk space.
      /// Must be called after background threads are stopped and compaction is complete.
      void truncate_free_tail();

      /// Stop background threads and truncate trailing free segments without
      /// restarting.  Use when the allocator is about to be destroyed.
      void truncate_free_tail_final();

      /// Copy all live objects from this allocator into dest, using dest's session
      /// for allocation.  Both allocators must have background threads stopped.
      /// After this call, dest contains a packed copy of every live object and
      /// its control blocks are set up with the correct locations and ref counts.
      /// Root addresses are also copied.
      void copy_live_objects_to(allocator& dest);

      /// Verify all segment sync checksums. Walks each segment's sync_header chain
      /// and verifies the XXH3 checksum covering each sync range.
      /// Populates segment_checksums counters and segment_failures in the result.
      void verify_segments(verify_result& result);

      /// Resolve a ptr_address to its alloc_header and location.
      /// Returns {nullptr, {}} if address is invalid (no control block, ref==0,
      /// or address mismatch).
      std::pair<const alloc_header*, location> resolve(ptr_address addr);

      /// Access root objects for iteration
      auto& root_objects() const { return *_root_objects; }

      /// Check if corruption has been detected (e.g. by compactor).
      /// Writers should call this before starting transactions.
      bool corruption_detected() const noexcept
      {
         return _corruption_detected.load(std::memory_order_relaxed);
      }

      /// Throws corruption_error if corruption has been detected.
      /// Called at the start of write transactions.
      void check_corruption() const
      {
         if (__builtin_expect(_corruption_detected.load(std::memory_order_relaxed), 0)) [[unlikely]]
            throw corruption_error("database corruption detected, writes halted");
      }

      /// Signal that corruption has been detected (called by compactor).
      void signal_corruption() noexcept
      {
         _corruption_detected.store(true, std::memory_order_relaxed);
      }

      /**
       * Full recovery: clear all control blocks, scan segments newest-to-oldest
       * to rebuild object locations, walk roots to retain reachable objects,
       * then free anything unreachable. Used after an unclean shutdown.
       *
       * This is recovery_mode::full_verify: every reachable object that
       * carries a checksum is checked against it. If one does not match,
       * recovery_error is thrown before anything is freed. An object without
       * a checksum (one was never written for it) cannot be checked; the
       * number of those is logged.
       */
      void recover();

      /**
       * Lightweight recovery: reset all ref counts > 1 to 1, walk roots to
       * retain reachable objects, then free anything unreachable.
       * Used to reclaim leaked memory without a full segment scan.
       */
      void reset_reference_counts();

      /**
       * Enumerates the references one object owns, for the recovery walk.
       * Call `retain` once per owned reference and return true; return false
       * to use the object type's visit_children. An engine whose nodes share
       * branch sets through the implicit_ref_pool must supply this: a shared
       * set owns its branches once, however many nodes share it.
       */
      using recovery_walk =
          std::function<bool(const alloc_header*, const std::function<void(ptr_address)>& retain)>;

      struct recovery_hooks
      {
         /// When set, recovery also clears the implicit_ref_pool before the
         /// walk, so the walk can re-tally it.
         recovery_walk walk;
         /// Recount every segment's live data after recovery: segments left
         /// active by dead sessions become compactable, and segments with no
         /// live object become free. Requires that no session owns a segment.
         bool rebuild_segment_metadata = false;
         /// recover*() restart the background threads when they finish.
         bool restart_threads = true;
         /// Throw recovery_error, before anything is freed, if a root or a
         /// reachable reference has no object behind it. The control blocks
         /// (or, after a rebuild from segments, the data itself) cannot then
         /// be trusted, and freeing "unreachable" objects would destroy data.
         bool fail_on_unresolved = false;
         /// recover_from_power_loss(): keep only what a commit flushed. In each
         /// segment, everything after the last sync header that chains back to
         /// the segment start was written but never flushed; after a power cut
         /// it can be any mix of old and new pages, including newer, unpublished
         /// versions of live objects. Requires that every commit syncs, so only
         /// for stores opened with sync_mode fsync or stronger.
         bool truncate_unsynced_tails = false;
      };
      void set_recovery_hooks(recovery_hooks hooks) { _recovery = std::move(hooks); }

      /// After recover() or recover_from_power_loss(): how many copies of objects the
      /// rebuild from the segments did not take because they were not whole (a checksum
      /// that does not match, or a header with nothing behind it), where another copy
      /// of the same sequence was there to take. Such a copy is what a process leaves
      /// that dies while it copies a live object, if it advanced the allocation
      /// position first (builds before segment::reserve did).
      uint64_t recovery_passed_over() const noexcept { return _recovery_passed_over; }

      /**
       * Flush the state the commit path deliberately leaves unflushed (control
       * blocks, implicit refcounts, allocator state) together with the data and
       * root files. After this returns, the files alone describe the store.
       */
      void sync_control_state(sync_type st) noexcept;

      /// Run sync_control_state(st) as the last step of destruction.
      void sync_control_state_on_close(sync_type st) noexcept { _close_sync = st; }

      /**
       * Power-loss recovery: validate sync header chains in each segment,
       * truncate torn tails, rebuild roots from sync_root_info embedded in
       * sync headers, then rebuild control blocks and ref counts.
       */
      void recover_from_power_loss();

      void retain(ptr_address adr) noexcept { _ptr_alloc.get(adr).retain(); }

      /// posts to the thread-safe release queue (sessionless, any thread)
      void release(ptr_address adr) noexcept;

      /// Total number of live (allocated) pointers across all sessions.
      /// Mirrors `allocator_session::get_total_allocated_objects()` but at
      /// the database level so callers without a session can read it.
      uint64_t total_allocated_objects() const noexcept { return _ptr_alloc.used(); }

      /// The per-range branch-set refcount pool (sessions forward rr_* here).
      implicit_ref_pool& iref() noexcept { return _iref; }

	      struct custom_control_block_audit
	      {
	         uint64_t custom_blocks = 0;
	         uint64_t live_blocks   = 0;
	         uint64_t out_of_range_live_blocks = 0;
	         uint64_t zero_ref_blocks = 0;
	         uint64_t min_value     = 0;
	         uint64_t max_value     = 0;
	      };

	      custom_control_block_audit audit_custom_control_blocks(
	          uint64_t max_live_value = control_block::max_cacheline_offset) const noexcept;

	      template <typename Visitor>
	      void for_each_live_custom_cb_value(uint64_t max_live_value, Visitor&& visitor) const
	         noexcept(noexcept(visitor(uint64_t{})))
	      {
	         _ptr_alloc.for_each_allocated_control_block(
	             [&](ptr_address, control_block_data data) noexcept(noexcept(visitor(uint64_t{})))
	             {
	                if (data.active || !data.pending_cache || data.ref == 0)
	                   return;
	                auto value = uint64_t(data.cacheline_offset);
	                if (value <= max_live_value)
	                   visitor(value);
	             });
	      }

	      /**
       * Syncs the root object to disk.
       * 
       * @param st The sync type to use.
       */
      void sync(sync_type st) noexcept
      {
         if (st < sync_type::msync_sync)
            return;
         _commit_flushes.fetch_add(1, std::memory_order_relaxed);

         // we don't msync() the _block_alloc because that is done
         // on a session-by-session basis, but we still need to fsync() it
         // because that applies to the entire file. But we don't want to
         // fsync(full=true) because _root_object_file also need to be synced
         // and it will do a full (computer-wide) sync if needed and implicitly
         // grab data synced by _block_alloc.
         if (st >= sync_type::fsync && !_block_alloc.fsync(false))
            fail_durable_io("data file fsync", EIO);
         _root_object_file.sync(st);

         // we don't sync _ptr_alloc because that data can be recovered from data
         // that is being synced. We also don't sync _mapped_state because it also
         // can be recovered from data that is being synced.
      }

     private:
      std::weak_ptr<allocator> _self;  ///< aliasing weak_ptr for shared_from_this(); weak to avoid circular ref with parent

      /// Core truncation logic — assumes background threads are already stopped.
      /// Does not restart threads; caller is responsible for that.
      void truncate_free_tail_stopped();

      friend class transaction;
      /**
       * @name Root Object Methods
       * These methods set and get "global" root objects that can be looked up by
       * a number, there are at most 1024 root objects that can be used and these
       * objects are updated atomically and synced to disk when transactions are
       * committed.
       *
       * Any number of readers can operate at the same time, and there are two ways
       * of doing updates: compare and swap (CAS) that asserts the current value is
       * the same as the initial value (thereby proving no one else wrote), or
       * by starting a transaction which will block any others from attempting to
       * start a transaction or compare and swap until it is committed. Note:
       * compare and swap is essentially starting a transaction, setting the root,
       * and committing the transaction. 
       * These methods are private to be used by friend classes of allocator_session
       * and transaction only.
       *
       * @group root_object_methods Root Object Methods
       */
      ///@{

      /**
       * Caller is responsible for releasing the returned tree_id's root.
       */
      [[nodiscard]] tree_id get(root_object_number ro) noexcept
      {
         assert(ro < _root_objects->size() && "invalid root object number");
         std::shared_lock<std::shared_mutex> lock(_root_object_mutex[*ro]);
         auto tid = _root_objects->at(*ro).load(std::memory_order_acquire);
         SAL_TRACE("get root object: {} adr: {}", ro, tid.root);
         SAL_CRASH_POINT("root:get_loaded");
         if (tid.root != null_ptr_address)
            retain(tid.root);
         return tid;
      }

      /// One more than the number of the last commit of `ro`. The caller is that root's one
      /// writer, so nothing else changes the number between this and its commit.
      uint64_t next_root_commit(root_object_number ro) const noexcept
      {
         return _root_objects->at(*ro).commit_number() + 1;
      }

      /**
       * Caller is responsible for *giving* a valid root reference,
       * and releasing the returned tree_id's root.
       */
      [[nodiscard]] tree_id set(root_object_number ro,
                                tree_id            tid,
                                sync_type          st,
                                uint64_t           root_version = 0) noexcept
      {
         std::lock_guard<std::mutex>        wlock(_write_mutex[*ro]);
         std::lock_guard<std::shared_mutex> rlock(_root_object_mutex[*ro]);
         SAL_CRASH_POINT("root:store_before");
         auto result = _root_objects->at(*ro).exchange(tid, root_version,
                                                       std::memory_order_release);
         SAL_CRASH_POINT("root:store_after");
         sync(st);
         return result;
      }

      /**
       * Caller is responsible for *giving* a valid desire reference, and releasing the
       * expected reference if successful.  On failure the caller remains responsible for
       * the reference to the desired outcome.
       */
      bool cas_root(root_object_number ro,
                    tree_id            expect,
                    tree_id            desire,
                    sync_type          st,
                    uint64_t           root_version = 0) noexcept
      {
         return cas_root(ro, expect, desire, st, root_version, []() noexcept {});
      }

      template <typename OnCommit>
      bool cas_root(root_object_number ro,
                    tree_id            expect,
                    tree_id            desire,
                    sync_type          st,
                    uint64_t           root_version,
                    OnCommit&&         on_commit) noexcept
      {
         std::lock_guard<std::mutex>        wlock(_write_mutex[*ro]);
         std::lock_guard<std::shared_mutex> rlock(_root_object_mutex[*ro]);
         if (_root_objects->at(*ro).compare_exchange(expect, desire, root_version,
                                                     std::memory_order_release))
         {
            on_commit();
            sync(st);
            return true;
         }
         return false;
      }

      /**
       * Grabs the write mutex for root object, which will ensure that no other
       * threads will be working on a update to this root object until this transaction
       * is committed or aborted.
       */
      [[nodiscard]] tree_id start_transaction(root_object_number ro)
      {
         check_corruption();
         assert(ro < _root_objects->size() && "invalid root object number");
         _write_mutex[*ro].lock();
         return get(ro);
      }

      /**
       * Commits the transaction, and updates the root object with the desired tree_id.
       * Caller is responsible for releasing the returned tree_id.
       */
      [[nodiscard]] tree_id transaction_commit(root_object_number ro,
                                               tree_id            desired,
                                               sync_type          st,
                                               uint64_t           root_version = 0) noexcept
      {
         assert(ro < _root_objects->size() && "invalid root object number");
         tree_id result;
         {
            // get() loads the root and then retains it, under the shared lock. Without
            // the exclusive lock here the exchange can come between the two, the caller
            // of this function releases the old root, and get() retains a freed object.
            std::lock_guard<std::shared_mutex> rlock(_root_object_mutex[*ro]);
            result = _root_objects->at(*ro).exchange(desired, root_version,
                                                     std::memory_order_release);
         }
         sync(st);
         _write_mutex[*ro].unlock();
         return result;
      }

      /**
       * Aborts the transaction, and releases the write mutex.
       */
      void transaction_abort(root_object_number ro) noexcept
      {
         assert(ro < _root_objects->size() && "invalid root object number");
         _write_mutex[*ro].unlock();
      }
      ///@}

      /// @see create_session() — const access path.
      allocator_session_ptr create_session() const;

      friend class allocator_session;
      friend class read_lock;
      static uint64_t root_object_check(uint64_t packed_tree,
                                        uint64_t root_version) noexcept
      {
         uint64_t x = packed_tree ^ (root_version + 0x9e3779b97f4a7c15ull +
                                     (packed_tree << 6) + (packed_tree >> 2));
         x ^= x >> 30;
         x *= 0xbf58476d1ce4e5b9ull;
         x ^= x >> 27;
         x *= 0x94d049bb133111ebull;
         x ^= x >> 31;
         return x ? x : 1;
      }

      struct root_object_record
      {
         root_object_record() noexcept
         {
            store(null_tree_id, 0, std::memory_order_relaxed);
         }

         tree_id load(std::memory_order order) const noexcept
         {
            return tree_id::unpack(tree.load(order));
         }

         /// The number of the last commit of this root, as stored (not checked against
         /// the record's check word: a writer only needs a number above it).
         uint64_t commit_number() const noexcept
         {
            return version.load(std::memory_order_relaxed);
         }

         uint64_t version_for(tree_id tid) const noexcept
         {
            auto root_version = version.load(std::memory_order_relaxed);
            auto expected = root_object_check(tid.pack(), root_version);
            if (check.load(std::memory_order_relaxed) != expected)
               return 0;
            return root_version;
         }

         void store(tree_id tid,
                    uint64_t root_version,
                    std::memory_order order) noexcept
         {
            auto packed = tid.pack();
            version.store(root_version, std::memory_order_relaxed);
            check.store(root_object_check(packed, root_version),
                        std::memory_order_relaxed);
            tree.store(packed, order);
         }

         tree_id exchange(tree_id tid,
                          uint64_t root_version,
                          std::memory_order order) noexcept
         {
            auto packed = tid.pack();
            version.store(root_version, std::memory_order_relaxed);
            SAL_CRASH_POINT("root:record_version_stored");
            check.store(root_object_check(packed, root_version),
                        std::memory_order_relaxed);
            SAL_CRASH_POINT("root:record_check_stored");
            return tree_id::unpack(tree.exchange(packed, order));
         }

         bool compare_exchange(tree_id expect,
                               tree_id desire,
                               uint64_t root_version,
                               std::memory_order order) noexcept
         {
            auto expect_packed = expect.pack();
            if (!tree.compare_exchange_strong(expect_packed, desire.pack(), order))
               return false;
            version.store(root_version, std::memory_order_relaxed);
            check.store(root_object_check(desire.pack(), root_version),
                        std::memory_order_relaxed);
            return true;
         }

         void copy_from(const root_object_record& other) noexcept
         {
            tree.store(other.tree.load(std::memory_order_relaxed),
                       std::memory_order_relaxed);
            version.store(other.version.load(std::memory_order_relaxed),
                          std::memory_order_relaxed);
            check.store(other.check.load(std::memory_order_relaxed),
                        std::memory_order_relaxed);
         }

         std::atomic<uint64_t> tree;
         std::atomic<uint64_t> version;
         std::atomic<uint64_t> check;
      };
      // The records of the `roots` file, which has no stamp of its own (see the pinned
      // layout in mapped_memory/allocator_state.hpp).
      static_assert(sizeof(root_object_record) == 24,
                    "the layout of a mapped file changed: raise "
                    "allocator_state::layout_version (allocator_state.hpp)");
      using root_object_array = std::array<root_object_record, 1024>;

      mapped_memory::allocator_state* _mapped_state;
      control_block_alloc             _ptr_alloc;
      implicit_ref_pool               _iref;  // per-range branch-set refcounts (doc/micro_refcount.md)
      sal::block_allocator            _block_alloc;
      uint32_t                        _allocator_index;
      std::mutex               _post_release_mx;  // sessionless ASYNC release queue
      std::vector<ptr_address> _post_release_q;
      std::atomic<uint64_t>    _post_release_pending{0};  // queued, not yet applied
      bool                     apply_posted_releases(allocator_session& ses);
      void                     drain_releases_stopped();
      // Guards _segment_provider.mlock_segments (a non-atomic hierarchical_bitmap):
      // the provider thread mutates it (update_segment_pinned_state / reset) while the
      // compactor thread iterates it (compactor_promote_rcache_data) — an unsynchronized
      // RMW vs read torn the bitmap, corrupting the segment set (TSan-confirmed race).
      mutable std::mutex       _mlock_segments_mx;
      // The read cache's settings were changed (set_read_cache_settings): the
      // compactor, which owns the controller's interval, starts it again.
      std::atomic<bool>        _cache_restart{false};
      std::mutex               _cache_settings_mx;  // one change at a time
      std::mutex               _utility_mx;   // sessionless SYNC release (serialized session)
      allocator_session_ptr    _utility_ses{nullptr};
      bool                     _utility_init = false;
      mapping                         _seg_alloc_state_file;
      mapping                         _root_object_file;
      mapping                         _session_op_stats_file;
      root_object_array*              _root_objects;
      mapped_memory::session_operation_stats* _session_op_stats = nullptr;
      std::array<const object_type_ops*, 128> _type_ops;
      // Types registered THIS run (sal-internal ids excluded); compared against
      // the database's persisted bitset once per open at thread start.
      std::array<uint64_t, 2> _registered_type_bits{};
      bool                    _types_sealed = false;
      bool                    _read_only    = false;
      recovery_hooks          _recovery;
      sync_type               _close_sync   = sync_type::none;
      uint64_t                _recovery_unresolved = 0;
      /// recover(): every reachable object that carries a checksum is checked
      /// against it as the walk reaches it. The counts are of the walk in
      /// progress: objects that failed, objects checked, and objects that
      /// carry no checksum and so could not be checked.
      bool                    _recovery_verify_checksums = false;
      uint64_t                _recovery_corrupt          = 0;
      uint64_t                _recovery_verified         = 0;
      uint64_t                _recovery_unchecked        = 0;
      /// Copies a rebuild from the segments did not take because they were not whole.
      uint64_t                _recovery_passed_over      = 0;
      bool                    recovery_copy_is_whole(location loc) const noexcept;
      void                    begin_recovery_walk();
      void                    finish_recovery_walk();
      void                    rebuild_segment_metadata();
      void                    repair_provider_state();

     public:
      bool read_only() const noexcept { return _read_only; }

     private:
      std::filesystem::path   _types_file;
      std::mutex                      _sync_mutex;
      /// used by readers/writers to grab/update a root object
      std::array<std::shared_mutex, 1024> _root_object_mutex;
      /// mutexes used by transactions to ensure that only one writer per root object
      std::array<std::mutex, 1024> _write_mutex;

      /// Corruption flag — set by compactor on checksum failure, checked by writers.
      /// Own cacheline to avoid false sharing (128 bytes for Apple M-series).
      alignas(ucc::hardware_cacheline_size) std::atomic<bool> _corruption_detected{false};

      /// Callback invoked when a custom control block's refcount drops to 0.
      /// The argument is the user value stored in the CB (e.g., MVCC version number).
      /// Called from final_release() context (release thread, compactor, or writer thread).
      std::function<void(uint64_t)> _on_custom_cb_released;

     public:
      void set_on_custom_cb_released(std::function<void(uint64_t)> cb)
      {
         _on_custom_cb_released = std::move(cb);
      }

     private:
      inline bool config_validate_checksum_on_compact() const;
      inline bool config_update_checksum_on_compact() const;

      void mlock_pinned_segments();
      void recursive_retain_all(ptr_address addr, void* visited);
      // Implementation helper for reachable_size(); defined in allocator.cpp
      void recursive_sum_size(ptr_address addr, uint64_t& total, void* visited);

      /**
       * Utilized by allocator_session 
       */
      /// @{
      mapped_memory::segment* get_segment(segment_number seg) noexcept
      {
         return reinterpret_cast<mapped_memory::segment*>(
             _block_alloc.get(block_allocator::block_number(*seg)));
      }
      const mapped_memory::segment* get_segment(segment_number seg) const noexcept
      {
         return reinterpret_cast<const mapped_memory::segment*>(
             _block_alloc.get(block_allocator::block_number(*seg)));
      }

      allocator_session_number alloc_session_num();  // throws session_limit_error
      void                     release_session_num(allocator_session_number sn) noexcept;

      /**
       * Read bit decay thread methods
       */
      //@{
      /**
       * Decays the read bits over time to provide a least-recently-read approximation
       *
       * @param thread Reference to the segment_thread running this function
       */
      void clear_read_bits_loop(segment_thread& thread);

      std::optional<segment_thread> _read_bit_decay_thread;
      //@}

      /**
       * Compactor Thread Methods
       */
      //@{
      /**
       * Main loop for the compactor thread that processes and compacts segments
       * 
       * @param thread Reference to the segment_thread running this function
       */
      void compactor_loop(segment_thread& thread);

      void compact_segment(allocator_session& ses,
                           segment_number     seg_num,
                           const segment_thread* thread = nullptr);
      bool compact_pinned_segment(allocator_session& ses, const segment_thread* thread = nullptr);
      bool compact_unpinned_segment(allocator_session& ses, const segment_thread* thread = nullptr);
      bool compactor_promote_rcache_data(allocator_session& ses);

      // segment_thread implementation for the compactor
      std::optional<segment_thread> _compactor_thread;
      // Sessions made by start_background_threads for the two loops, owned here only until
      // the loop takes them.
      std::atomic<allocator_session*> _compactor_session{nullptr};
      std::atomic<allocator_session*> _release_session{nullptr};
      //@}

      /**
       * Release Thread Methods — dedicated thread for processing deferred object releases.
       * Frees the compactor from release processing so it can focus on space reclamation.
       * Uses fine-grained read locks to avoid blocking the compactor.
       */
      ///@{
      void release_loop(segment_thread& thread);

      std::optional<segment_thread> _release_thread;
      /// Entries the release thread has POPPED from the queues but not yet finished destroying
      /// (its local batch + the in-flight cascade). Counted by total_pending_releases() so a
      /// drain-poll can't return while background destruction is still running.
      std::atomic<uint64_t> _release_in_flight{0};
      /// Bumped by the release thread each time it takes entries off a queue and each
      /// time it has finished one (whose cascade may have queued more, on any queue).
      /// total_pending_releases() reads the queues and the in-flight count between two
      /// equal readings of this, so that it never adds up a moment that did not exist
      /// (the in-flight count read as 0 before a pop, the queue read as empty after it).
      std::atomic<uint64_t> _release_steps{0};
      ///@}

      /**
       * Methods for the segment provider thread, this thread is responsible for ensuring
       * that session threads always have access to new segments without unexpected delays
       * caused by waiting on the operating system to grow files, or lock memory.
       * 
       * @group segment_provider_thread Segment Provider Thread Methods
       */
      ///@{
      void                          provider_munlock_excess_segments();
      void                          provider_prepare_segment(segment_number seg_num, bool pin_it);
      void                          provider_process_recycled_segments();
      void                          provider_populate_pinned_segments();
      void                          provider_populate_unpinned_segments();
      bool                          provider_populate_one(bool pinned_queue);
      void                          provider_return_surplus_segments();
      void                          provider_keep_spare_segments();
      std::optional<segment_number> find_first_free_and_pinned_segment();
      std::optional<segment_number> provider_take_segment(bool for_pinned);
      std::optional<segment_number> provider_obtain_storage(bool for_demand);
      void                          provider_publish_room(const storage_usage& now);
      void                          provider_grow_on_demand();
      void                          provider_record_refusal(const storage_usage& at, int os_error);
      void                          provider_record_io_failure(int os_error, const char* what);
      void                          provider_set_backing(segment_number seg, uint8_t state);
      void                          reset_pool_accounting();
      void                          provider_notify() noexcept;
      bool                          compact_deadest_segments(allocator_session&    ses,
                                                             const segment_thread* thread);

      // ── the store against its limits (process state; nothing of it is stored) ──
      // What a session may do when it needs a segment the store may not be able to give.
      enum class space_role : uint8_t
      {
         ordinary,    // any write: leaves reserve_segments once the store cannot grow
         freeing,     // a remove: leaves compactor_reserve_segments
         background,  // the compactor: may take the last one; never waits, never throws out
      };
      storage_usage evaluate_limits() const;
      // Promise `count` segments to a session (see allocator_session::ensure_write_space).
      // Only segments that exist with their storage are promised: the session's later
      // allocations cannot find the store full. ordinary/freeing: waits for the provider
      // to add them, throws storage_full when the store cannot. background: returns
      // false instead of waiting or throwing.
      bool claim_segments(uint32_t count, space_role role);
      void return_claims(uint32_t count) noexcept
      {
         if (count)
         {
            _seg_promised.fetch_sub(count, std::memory_order_relaxed);
            _seg_avail.fetch_add(count, std::memory_order_release);
         }
      }
      // Control blocks and share counters for one write: enough free slots, or the
      // files grown, or storage_full before the write starts.
      // A session asks once for many writes (grant_metadata) and counts them down
      // itself, so that a write's own check is one comparison of a number the session
      // owns. What is granted is set aside in _meta_reserved, in slots, for as long as
      // the session holds the grant: the slots other sessions may be granted are those
      // that are free AND not set aside. (A grant stays set aside in full until it is
      // returned, though its writes use slots up meanwhile: it is counted twice then,
      // which errs on the side of refusing.)
      uint32_t grant_metadata(uint32_t returned);
      void     return_metadata(uint32_t grant) noexcept
      {
         _meta_reserved.fetch_sub(int64_t(grant) * int64_t(metadata_slots_per_write),
                                  std::memory_order_release);
      }
      std::atomic<int64_t> _meta_reserved{0};
      [[noreturn]] void throw_storage_full(const char* what_needed) const;
      [[noreturn]] void throw_cannot_give(const char* what_needed) const;
      [[noreturn]] void throw_no_provider() const;

     public:
      /// Slots (control blocks, share counters) a write is assumed to need at most: one
      /// per node on the path to a key of the greatest length, several times over.
      static constexpr uint64_t metadata_slots_per_write = 8192;
      /// [engine] A write failed after its descent had begun: refused for lack of room,
      /// or ended by any other exception. The room a write needs is asked for before it
      /// starts, so the first is not expected to happen; both are counted so that they
      /// are seen (storage_usage::refusals_inside_writes).
      void note_refusal_inside_write() noexcept
      {
         _refusals_inside_writes.fetch_add(1, std::memory_order_relaxed);
#ifdef SAL_CRASH_POINTS
         ::sal::testing::writes_failed_inside.fetch_add(1, std::memory_order_relaxed);
#endif
      }
      /// How many times this process flushed the store to the device since it was
      /// opened: calls of sync() at msync_sync or above. A commit at such a level makes
      /// them (one once it has written its sync header, one once the root is stored),
      /// so the count goes up with every commit that flushes; a commit at a lower
      /// level publishes without flushing and leaves it as it was. A count of
      /// flushes, not of commits.
      uint64_t commit_flushes() const noexcept
      {
         return _commit_flushes.load(std::memory_order_relaxed);
      }
      /// Segments writers and removes took without holding a promise for them: by a
      /// session that announces nothing (ensure_write_space is the engine's to call), or
      /// by a write that outgrew what it announced.
      uint64_t segments_taken_unannounced() const noexcept
      {
         return _unannounced_takes.load(std::memory_order_relaxed);
      }
      /// Change the limits of an open store. May be called at any time, from any
      /// thread, also before the first session exists; the provider applies them at its
      /// next pass. (max_database_size beyond the address space reserved at open is
      /// bounded by it; see address_space_bytes().)
      void set_storage_limits(int64_t max_database_size, int64_t min_free_disk_space) noexcept;
      /// The most the segment file can grow to in this open, whatever the limits.
      uint64_t address_space_bytes() const noexcept
      {
         return _block_alloc.max_blocks() * segment_size;
      }

      /// The compaction thresholds, in MiB of freed space
      /// (runtime_config::compact_unpinned_unused_threshold_mb and
      /// compact_pinned_unused_threshold_mb).
      struct compact_thresholds_mb
      {
         uint32_t unpinned_mb = 0;
         uint32_t pinned_mb   = 0;
      };
      /**
       * Change the compaction thresholds of an open store (gofractally/psitri#52).
       * Each is 0..sal::max_compact_threshold_mb (the segment size in MiB: 32); 0:
       * every segment the compactor may take qualifies; the largest value: only a
       * segment that is wholly freed. A value out of range throws
       * std::invalid_argument and nothing is changed. On a store opened read-only:
       * std::logic_error (the Rust port refuses it too).
       *
       * This is the only way the thresholds of an open store change:
       * set_runtime_config leaves them as they are.
       *
       * Any thread, at any time after open, while the compactor runs: the values are
       * written to the mapped configuration, one byte each, and the compactor loads
       * them at the start of each pass over the segments (it keeps no copy between
       * passes), as health() does at each call. The two bytes are independent: a pass
       * may see the new value of one and the old of the other.
       *
       * To qualify is not yet to be moved (gofractally/psitri#66): of the segments of a
       * kind that qualify, a pass moves the 8 youngest (16 of the pinned) when those
       * hold a whole segment of freed space between them, else the 8 (16) deadest if
       * those do, else none. So a low threshold copies nothing for less than a segment
       * back, and where the youngest do not hold a segment what is deader does not wait
       * behind them. (Where they do hold one they go first, at any threshold, and of
       * the deadest the whole list is moved, not as many as make up a segment.) A
       * whole segment of freed space is what one segment holds, the segment less its
       * footer (sal::gives_a_segment_back): one segment with nothing live in it is
       * enough by itself.
       */
      void set_compact_thresholds(uint32_t unpinned_mb, uint32_t pinned_mb);
      /// The thresholds in force, as configured (MiB).
      compact_thresholds_mb get_compact_thresholds() const noexcept;

      /// The read cache's settings (set_read_cache_settings).
      struct read_cache_settings
      {
         bool     enabled         = false;  ///< reads are sampled, the hot is promoted
         uint64_t window_sec      = 0;      ///< not 0
         uint64_t pinned_cache_mb = 0;      ///< 32 per pinned segment
         bool     operator==(const read_cache_settings&) const = default;
      };
      /**
       * Change the read cache's settings of an open store: whether reads are
       * sampled, the window over which the pinned cache's budget is spent on
       * promotions and after which a read's mark is cleared, and the pinned
       * cache's size. The Rust port has the same function.
       *
       * Any thread, while sessions read and the compactor runs: each value is one
       * atomic word of the mapped configuration. In force: sampling at once; the
       * window at the sweep's next pass; the budget at the provider's next pass
       * (pinned segments over a smaller budget are unlocked, oldest first). A
       * change starts the promotion controller again (the initial difficulty, a
       * new interval), on the compactor's thread.
       *
       * A window of 0 throws std::invalid_argument and nothing is changed; on a
       * store opened read-only: std::logic_error. The budget is not capped by
       * RLIMIT_MEMLOCK here: a segment that cannot be locked is not pinned and
       * is counted (failed_mlock_regions).
       */
      void set_read_cache_settings(const read_cache_settings& settings);
      read_cache_settings get_read_cache_settings() const noexcept;
      /// Sets the read cache's difficulty (tests, and a tool that wants every
      /// read, or none, to be a candidate); the controller moves it from there.
      /// The Rust port has the same function.
      void set_read_cache_difficulty(uint64_t difficulty) noexcept
      {
         _mapped_state->_cache_difficulty_state._cache_difficulty.store(
             difficulty, std::memory_order_relaxed);
      }
      /// The same in bytes of freed space, as sal::qualifies takes them
      /// (sal::compact_threshold_bytes of each).
      compact_thresholds compact_thresholds_now() const noexcept
      {
         const auto mb = get_compact_thresholds();
         return {compact_threshold_bytes(mb.unpinned_mb), compact_threshold_bytes(mb.pinned_mb),
                 _grow_refused.load(std::memory_order_relaxed) ? deadest_min_freed_bytes : 0};
      }

      /**
       * ACTIVE WRITE SESSIONS (gofractally/psitri#52): sessions that hold a segment
       * open for writing now. A session becomes one when it takes a segment from the
       * provider (its first allocation, or the first after it gave its segment up) and
       * stops being one when it gives the segment up without taking another
       * (allocator_session::next_allocation_segment, or its destruction). A session
       * that rolls over from a full segment to the next stays one; a commit or sync
       * does not give the segment up, so a session that has written once is active
       * until it is destroyed. A session that only reads never takes a segment and is
       * never one.
       *
       * The store's own background sessions (the compactor's, the release thread's) are
       * NOT counted, though the compactor holds a segment it copies into: a prepared
       * segment is kept so that a writer does not wait for one, the compactor loses
       * nothing by waiting a pass of the provider (a millisecond) for its next, and
       * counting it would keep one more empty segment (32 MiB) in every store for
       * good. It takes from the same queue: a writer that fills its segment in the
       * moment after the compactor took the prepared one waits that pass.
       *
       * The count is two atomics of this object (by the queue the session takes from),
       * changed when a segment is taken or given up (once per 32 MiB written), read by
       * the provider thread at each pass. Nothing is added to an allocation.
       */
      uint32_t active_write_sessions() const noexcept
      {
         return uint32_t(std::max(0, _segment_holders[0].load(std::memory_order_relaxed)) +
                         std::max(0, _segment_holders[1].load(std::memory_order_relaxed)));
      }
      /**
       * How many prepared segments the provider keeps in the pinned queue (the one
       * sessions take from by default) or the other: one per active write session that
       * takes from that queue, or one per session waiting for that queue when those
       * are more; at least one between the two queues (in the pinned queue) when both
       * would be none. At most 64 (the session numbers, and the queue's capacity).
       * A surplus (sessions closed) is given back to the free segments, one a pass.
       */
      uint32_t prepared_segment_target(bool pinned_queue) const noexcept;
      /**
       * How many segments the provider keeps existing with their storage, in nobody's
       * hands and promised to no session (storage_usage::available_segments), prepared
       * or free: reserve_segments plus one for each active write session, at least
       * one (prepared_segment_target; those are the prepared ones, the reserve is free
       * segments that keep their storage).
       *
       * Where the count comes from. What a store that can no longer grow must still
       * be able to do without being given a segment: a remove takes at most one
       * segment before it gives space back, and compacting one segment takes at
       * most two (the compactor's open destination and the next: a source holds less
       * than a segment). claim_segments keeps compactor_reserve_segments (2) from
       * removes and remove_reserve_segments (2) more from ordinary writes: 4, and
       * it enforces it on what exists: an ordinary write takes existing segments only
       * while 4 remain, a remove while 2 remain; what the arithmetic admits beyond
       * that (the store may still grow) is waited for until the provider has added it.
       * So the 4 cannot be taken by writers, however old the provider's figure of what
       * the store may still be given is.
       *
       * Beyond the 4 there is one segment per active write session, the prepared
       * one: a session takes one segment at a time, so each can roll over once
       * without waiting for the provider (which tops the level up at its next pass,
       * a millisecond, and asks the filesystem afresh each time it does). With one
       * writer: 5. (Until #52 the two queues were kept at eight between them, which
       * was this reserve for up to four writers, without saying so.)
       */
      uint32_t spare_segment_level() const noexcept;

     private:
      // Segments that exist with their storage and are nobody's (free with blocks, being
      // prepared, or ready), less those promised to sessions. Negative while the
      // compactor, which takes without a promise, waits for one.
      std::atomic<int64_t> _seg_avail{0};
      // Promises outstanding (and sessions waiting without one): what _seg_avail has
      // had subtracted, for when the pool is counted afresh.
      std::atomic<int64_t> _seg_promised{0};
      // The level of _seg_avail a waiting session needs; the provider adds segments up
      // to it (within the limits) at its next pass.
      std::atomic<int64_t> _seg_wanted{0};
      // Segments the store could still be given, as the provider last worked it out
      // (provider_publish_room), and whether the last attempt to add one for a waiting
      // session was refused.
      std::atomic<int64_t> _seg_room{0};
      std::atomic<bool>    _demand_refused{false};
      // Bumped (and notified) by the provider each time it queues a segment and at the
      // end of each pass that ran while a session was waiting.
      std::atomic<uint32_t> _provider_events{0};
      std::atomic<uint64_t> _provider_passes{0};
      std::atomic<uint32_t> _space_waiters{0};
      // See active_write_sessions() and prepared_segment_target(). [0]: the unpinned
      // queue, [1]: the pinned queue. Holders: sessions with a segment open for writing
      // (background sessions excluded). Waiters: sessions inside acquire_segment's wait.
      std::atomic<int32_t> _segment_holders[2] = {};
      std::atomic<int32_t> _queue_waiters[2]   = {};
      // Ordinary growth was refused when last tried (cleared when it succeeds or the
      // limits allow it again). While set, ordinary writes leave the reserve alone.
      std::atomic<bool>     _grow_refused{false};
      // Per segment, the bytes that the compactor's own copying left unused in it
      // and that are counted in its freed space: the sync headers of its passes with
      // their padding, and the end no object fitted in. Process memory, not the
      // store's: one count for every segment the file can have under this open
      // (_block_alloc says how many: this member must stay behind it).
      // See freed_to_gain.
      std::unique_ptr<std::atomic<uint32_t>[]> _left_by_copies{
          new std::atomic<uint32_t>[_block_alloc.max_blocks()]()};
      /// The compactor's session counted `bytes` of segment `seg` as freed that hold
      /// no object and never held one: a sync header of its own with its padding, or
      /// the end of the segment that the next copy did not fit in.
      void note_left_by_a_copy(segment_number seg, uint32_t bytes) noexcept
      {
         if (*seg < _block_alloc.max_blocks())
            _left_by_copies[*seg].fetch_add(bytes, std::memory_order_relaxed);
      }
      /// A session takes segment `seg` to fill it (the one way a segment comes to be
      /// written again): what a copy left in it described its last use. Stored only
      /// where it changes something.
      void segment_taken_anew(segment_number seg) noexcept
      {
         if (*seg < _block_alloc.max_blocks() &&
             _left_by_copies[*seg].load(std::memory_order_relaxed) != 0)
            _left_by_copies[*seg].store(0, std::memory_order_relaxed);
      }
      /**
       * What moving segment `seg` can give back, of the `freed` bytes its count
       * holds: what the compactor chooses by, and what health() counts compactable
       * segments by.
       *
       * The freed space of a segment the compactor filled is, when nothing in it has
       * died, what its own copying left unused: a sync header for each segment it
       * moved into it, and the end no object fitted in. A copy of that segment
       * leaves an end like it in the segment it fills, so it gives nothing back, and
       * a pass that took such segments for their count found as much to take when it
       * was done: on a store that cannot grow, where a segment's worth between 64
       * segments is enough, it never ended. So those bytes are not counted here.
       * They stay in the segment's freed space, which says what of the file holds
       * nothing, and they count again the moment nothing in the segment is live: it
       * then comes back whole, with nothing to copy.
       *
       * What a copy would give back is not recorded: an end of half a segment or
       * more, and what a session left whose destructor had begun
       * (allocator_session::count_unused). The headers are the exception. A segment
       * filled from N others holds N of them, and a copy of it would leave one. They
       * are a grain each, and with page protection up to a page: at most a page for
       * every segment moved, each of which was moved for the freed space it held.
       *
       * The record is this process's. After a reopen it is empty, and the segments
       * an earlier compactor filled count in full once more: each is moved at most
       * once for it.
       */
      uint32_t freed_to_gain(segment_number seg, uint32_t freed) const noexcept
      {
         if (freed >= wholly_freed_bytes || *seg >= _block_alloc.max_blocks())
            return freed;
         const uint32_t left = _left_by_copies[*seg].load(std::memory_order_relaxed);
         return freed > left ? freed - left : 0;
      }
      std::atomic<int>      _last_reservation_error{0};
      // Growing failed for a reason that is not "full" (EIO, EROFS, no address space):
      // the errno, or -1. Writers that need the growth get a std::system_error.
      std::atomic<int>      _growth_io_error{0};
      std::atomic<int64_t>  _max_database_size{0};
      // What health() reports without asking the filesystem: the limit and its kind as
      // provider_publish_room last had them, and what the engine found in the shutdown
      // record (255: nobody said).
      std::atomic<uint64_t> _health_limit_bytes{0};
      std::atomic<uint8_t>  _health_limit_kind{0};
      std::atomic<uint8_t>  _health_prior_shutdown{255};
      std::atomic<int64_t>  _min_free_disk_space{0};
      std::atomic<int64_t>  _testing_free_disk{-1};
      std::atomic<uint64_t> _refusals_inside_writes{0};
      std::atomic<uint64_t> _unannounced_takes{0};
      std::atomic<uint64_t> _commit_flushes{0};
      std::atomic<uint64_t> _background_deferrals{0};
      std::atomic<size_t>   _deadest_window{64};
      std::atomic<uint64_t> _testing_free_disk_at_size{0};
      std::filesystem::path _dir;
      // Whether each free segment has its storage. Provider thread only (and whoever
      // runs with the threads stopped).
      enum : uint8_t
      {
         backing_yes = 0,
         backing_no  = 1,  // given back to the filesystem (punch_hole)
      };
      std::vector<uint8_t> _backing;
      int64_t              _free_backed   = 0;  // free segments that have their blocks
      int64_t              _free_unbacked = 0;  // free segments that need them back
      std::chrono::steady_clock::time_point _last_limit_evaluation{};

      /**
       * Main loop for the segment provider thread
       * 
       * @param thread Reference to the segment_thread running this function
       */
      void provider_loop(segment_thread& thread);

      std::optional<segment_thread> _segment_provider_thread;
      ///@}

      /**
        * @name Segment Write Protection
        * Methods to enable/disable write protection on segments
        */
      void disable_segment_write_protection(segment_number seg_num);

      segment_number get_segment_for_object(const void* obj) const
      {
         auto base   = (const char*)_block_alloc.get(offset_ptr(0));
         auto offset = (const char*)obj - base;
         return segment_number(offset / segment_size);
      }

      /**
        * When an object is moved its space is freed and we need to record the freed space
        * so the compactor has the metadata it needs to efficiently identify segments that
        * can be compacted.
        * 
        * @param obj The object on the segment being freed
        * @param seg The segment number containing the object
        */
      template <typename T>
      inline void record_freed_space(allocator_session_number /*ses_num*/, T* obj,
                                     const char* tag);
      /*
      {
         //static std::vector<T*> ptrs;
         //ptrs.push_back(obj);
         if (*obj->address() == 873472)
         {
            SAL_WARN("record_freed_space: {} adr: {} ptr: {}", obj->size(), obj->address(),
                     int64_t(obj));
            auto nref = create_session()->get_ref<leaf_node>(obj->address());
            SAL_WARN("record_freed_space: {} adr: {} ptr: {}", obj->size(), obj->address(),
                     int64_t(nref.obj()));
         }
         _mapped_state->_segment_data.add_freed_space(get_segment_for_object(obj), obj);
      }  
      */

      // One writer (the compactor thread): a load and a store, no locked add.
      inline void add_compactor_bytes_copied(uint64_t bytes) noexcept
      {
         auto& total = _mapped_state->compactor_bytes_copied;
         total.store(total.load(std::memory_order_relaxed) + bytes, std::memory_order_relaxed);
      }

      inline void record_session_write(allocator_session_number session_num,
                                       uint64_t                 bytes) noexcept
      {
         _mapped_state->_session_data.add_bytes_written(session_num, bytes);
      }

      inline void record_session_operation(allocator_session_number        session_num,
                                           mapped_memory::session_operation op,
                                           uint64_t delta = 1) noexcept
      {
         if (_session_op_stats)
            _session_op_stats->add(session_num, op, delta);
      }

      /**
        * Check if a node location has been synced to disk.
        * 
        * @param loc The node location to check
        * @return true if the location is synced, false otherwise
        */
      inline bool is_read_only(location loc) const
      {
         segment_number seg = loc.segment();
         assert(seg < max_segment_count && "invalid segment passed to is_read_only");
         return get_segment(seg)->get_first_write_pos() > loc.segment_offset();
      }

      inline bool can_modify(allocator_session_number ses_num, location loc) const
      {
         auto seg = get_segment(loc.segment());
         //         SAL_INFO("can_modify: ses_num: {} == ses_ses: {}  loc-seg-off: {} >= seg-first-write: {}",
         ////                 ses_num, seg->_session_id, loc.segment_offset(), seg->get_first_write_pos());
         return seg->_session_id == ses_num && seg->get_first_write_pos() <= loc.segment_offset();
      }

      /**
       * Get a reference to the session_rlock for a given session number
       * 
       * @param session_num The session number
       * @return Reference to the session_rlock
       */
      inline mapped_memory::session_rlock& get_session_rlock(allocator_session_number session_num)
      {
         return _mapped_state->_read_lock_queue.get_session_lock(session_num);
      }

      /**
        * Get the cache difficulty value which is used for determining read bit updates
        * 
        * @return The current cache difficulty value
        */
      inline uint64_t get_cache_difficulty() const
      {
         return _mapped_state->_cache_difficulty_state.get_cache_difficulty();
      }

      /**
        * Get the cache queue for a given session number
        * 
        * @param session_num The session number
        * @return Reference to the cache queue
        */
      inline auto& get_rcache_queue(allocator_session_number session_num) const
      {
         return _mapped_state->_session_data.rcache_queue(session_num);
      }
      inline auto& get_release_queue(allocator_session_number session_num) const
      {
         return _mapped_state->_session_data.release_queue(session_num);
      }

      /**
       * Get a new segment from the block allocator
       * 
       * @return A pair containing the segment number and the segment header
       */
      // `promised`: the session holds a promise for this segment (claim_segments).
      // Throws storage_full when the store cannot give one; see acquire_segment.
      std::pair<segment_number, mapped_memory::segment*> get_new_segment(
          bool alloc_to_pinned, bool promised, space_role role)
      {
         segment_number segnum = acquire_segment(alloc_to_pinned, promised, role);
         auto shp = get_segment(segnum);
         SAL_CRASH_POINT("segment:popped");
         shp->age_accumulator.reset(*sal::get_current_time_msec());
         shp->_provider_sequence = _mapped_state->_segment_provider._next_alloc_seq.fetch_add(
             1, std::memory_order_relaxed);
         SAL_CRASH_POINT("segment:sequenced");
         _mapped_state->_segment_data.allocated_by_session(segnum);
         segment_taken_anew(segnum);
         SAL_CRASH_POINT("segment:claimed");
         // Drop any tracker entries from the segment's prior life so a fresh
         // session starts with a clean accounting.
         SAL_TRACK_SEG_RESET(shp, segment_size);
         return {segnum, shp};
      }

      segment_number acquire_segment(bool alloc_to_pinned, bool promised, space_role role);

      // Helper to synchronize segment pinned state between bitmap and metadata
      void update_segment_pinned_state(segment_number seg_num, bool is_pinned);
   };  // seg_allocator

   inline bool allocator::config_validate_checksum_on_compact() const
   {
      return _mapped_state->_config.validate_checksum_on_compact;
   }

   inline bool allocator::config_update_checksum_on_compact() const
   {
      return _mapped_state->_config.update_checksum_on_compact;
   }

   inline uint64_t allocator::total_pending_releases() const
   {
      // Queued entries PLUS the release thread's in-flight work (its popped-but-unprocessed
      // batch + the cascade it is currently destroying). Without the in-flight term a caller
      // polling "pending == 0" (wait-for-drain before asserting an exact object count) returns
      // while up to 1024 popped entries are still being destroyed in the background — object
      // counts then read high by however much was in flight (a phantom "leak").
      for (;;)
      {
         const uint64_t step  = _release_steps.load(std::memory_order_acquire);
         uint64_t       total = _release_in_flight.load(std::memory_order_acquire) +
                                _post_release_pending.load(std::memory_order_acquire);
         for (uint32_t i = 0; i < max_session_count; ++i)
            total += get_release_queue(allocator_session_number(i)).usage();
         // Something is pending, or the release thread did nothing while this looked.
         if (total || _release_steps.load(std::memory_order_acquire) == step)
            return total;
      }
   }

};  // namespace sal
