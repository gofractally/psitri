#include <sal/allocator.hpp>
#include <sal/allocator_impl.hpp>
#include <sal/allocator_session.hpp>
#include <sal/mapped_memory/read_lock_queue.hpp>
#include <sal/mapped_memory/segment_impl.hpp>
#include <sal/time.hpp>
#include <ucc/round.hpp>
#include <chrono>

namespace sal
{

   allocator_session::allocator_session(allocator& a, allocator_session_number ses_num)
       : _block_base_ptr(a._block_alloc.base()),
         _control_block_base_ptr(a._ptr_alloc.try_get(ptr_address(0))),
         _nested_read_lock(0),
         _session_num(ses_num),
         _rcache_queue(a.get_rcache_queue(ses_num)),
         _release_queue(a.get_release_queue(ses_num)),
         _sega(a),
         _ptr_alloc(a._ptr_alloc),
         _alloc_seg_ptr(nullptr),
         _dirty_segments(a._mapped_state->_session_data.dirty_segments(ses_num)),
         _session_rlock(a.get_session_rlock(ses_num)),
         _alloc_seg_num(-1)
   {
      // (seeded here and not in the list above: where the member lies differs by
      // architecture, see its declaration)
      _op_slot = &a._session_op_stats->sessions[*ses_num];
      _session_rng = lehmer64_rng(uint64_t(reinterpret_cast<uintptr_t>(this)) ^
                                  (uint64_t(reinterpret_cast<uintptr_t>(&a)) << 17) ^
                                  (uint64_t(*ses_num) << 32) ^ 0xABBA7777ull);
      SAL_INFO("allocator_session: constructor: {} {} ref: {}", this, ses_num, _ref_count);
      SAL_CRASH_POINT("session:created");
   }

   allocator_session::~allocator_session()
   {
      SAL_INFO("allocator_session: destructor: {} {} ref: {}", this, _session_num, _ref_count);
      if (_session_num == allocator_session_number(-1))
         return;
      SAL_CRASH_POINT("session:destroy_begin");
      _sega.return_claims(_seg_promises);
      _seg_promises = 0;
      _sega.return_metadata(_meta_grant);
      _meta_grant = _meta_writes = 0;
      finalize_active_segment();
      // (the end of the segment this session was filling is not what a copy leaves
      // again: see count_unused)
      _ending = true;
      SAL_CRASH_POINT("session:destroy_finalized");
      // The queue belongs to the session NUMBER, in mapped state. Left
      // undrained, the segment just finalized stays flagged active for good:
      // the next open resets the queue, and a later session that is given
      // this number only finds it if it happens to sync. So it is drained
      // here, at the allocator's configured sync level: everything committed
      // in the segment was already synced at the level its commit asked for,
      // and what follows the last commit is not part of any commit.
      try
      {
         drain_dirty_segments(_sega._mapped_state->_config.sync_mode, _sega._mapped_state->_config,
                              {});
      }
      catch (...)
      {
         // A destructor cannot report it; the segments stay flagged active
         // (never compacted), which wastes space and loses nothing.
      }
      SAL_CRASH_POINT("session:destroy_drained");
      _sega.release_session_num(_session_num);
      SAL_CRASH_POINT("session:destroy_released");
      _session_num = allocator_session_number(-1);
   }

   // The session gives its segment up and takes no other now: it is no longer an active
   // write session (allocator::active_write_sessions) until its next allocation.
   void allocator_session::finalize_active_segment()
   {
      retire_active_segment();
      count_as_segment_holder(-1);
   }

   // Counted under `queue` (1 pinned, 0 unpinned) as a session that holds a segment for
   // writing, or (-1) not counted. Once per segment taken or given up, never per write.
   void allocator_session::count_as_segment_holder(int queue) noexcept
   {
      if (!_counts_as_writer)
         queue = -1;
      if (queue == _counted_queue)
         return;
      if (_counted_queue >= 0)
         _sega._segment_holders[_counted_queue].fetch_sub(1, std::memory_order_relaxed);
      if (queue >= 0)
         _sega._segment_holders[queue].fetch_add(1, std::memory_order_relaxed);
      _counted_queue = int8_t(queue);
   }

   void allocator_session::retire_active_segment()
   {
      // sync() owns terminal-marker and trailing-space accounting when this
      // dirty segment is drained. Rollover callers (including chunk placement)
      // must not also credit the skipped tail as freed space here.
      if (_alloc_seg_ptr)
      {
         if (not _alloc_seg_ptr->is_finalized())
            _alloc_seg_ptr->finalize();
         SAL_CRASH_POINT("segment:finalized");
         _dirty_segments.push(_alloc_seg_num);
         SAL_CRASH_POINT("segment:dirty_queued");
      }
      _alloc_seg_ptr = nullptr;
      _alloc_seg_num = segment_number(-1);
   }

   // The active segment has no room for the next allocation: take a new one, and only
   // then retire the old. Taking can throw storage_full; the session then still has its
   // segment, with whatever room it has, for smaller allocations and for a later try.
   void allocator_session::replace_active_segment()
   {
      auto* old_ptr = _alloc_seg_ptr;
      auto  old_num = _alloc_seg_num;
      _alloc_seg_ptr = nullptr;
      try
      {
         init_active_segment();
      }
      catch (...)
      {
         _alloc_seg_ptr = old_ptr;
         _alloc_seg_num = old_num;
         throw;
      }
      auto* new_ptr = _alloc_seg_ptr;
      auto  new_num = _alloc_seg_num;
      _alloc_seg_ptr = old_ptr;
      _alloc_seg_num = old_num;
      retire_active_segment();  // final bookkeeping of the old one (the session keeps
                                // holding a segment: its count does not change)
      _alloc_seg_ptr = new_ptr;
      _alloc_seg_num = new_num;
   }

   bool allocator_session::refusal_impossible() const noexcept
   {
#ifdef SAL_CRASH_POINTS
      if (::sal::testing::alloc_fault_hook.load(std::memory_order_relaxed) &&
          !::sal::testing::alloc_fault_keeps_in_place.load(std::memory_order_relaxed))
         return false;
#endif
      // (An I/O error at the last attempt to grow: a session that has to wait for a
      // segment is then given std::system_error, see allocator::throw_cannot_give.)
      return !_segment_of_reserve && !_sega._grow_refused.load(std::memory_order_relaxed) &&
             !_sega._growth_io_error.load(std::memory_order_relaxed);
   }

   void allocator_session::testing_forget_admission() noexcept
   {
      _sega.return_metadata(_meta_grant);
      _meta_grant = _meta_writes = 0;
   }

   void allocator_session::trim_promises(uint32_t keep) noexcept
   {
      if (_seg_promises > keep)
      {
         _sega.return_claims(_seg_promises - keep);
         _seg_promises = keep;
      }
   }

   // The slow side of ensure_write_space. Everything here happens before the operation
   // has touched anything, outside its read lock; whatever is refused is refused here.
   void allocator_session::claim_write_space(uint64_t bytes)
   {
      if (!_meta_writes)
      {
         // control blocks and share counters for the next writes: or storage_full
         const uint32_t returned = _meta_grant;
         _meta_grant             = 0;
         _meta_grant             = _sega.grant_metadata(returned);
         _meta_writes            = _meta_grant;
      }

      const uint32_t want    = segments_for(bytes);
      const bool     freeing = _reserve_ok != 0;
      const bool     tight   = _sega._grow_refused.load(std::memory_order_acquire);
      trim_promises(want);

      if (_alloc_seg_ptr && current_allocation_capacity() >= bytes)
      {
         if (!_segment_of_reserve || freeing)
            return;
         if (!tight)
         {
            _segment_of_reserve = false;  // the store can grow again: a segment like any
            return;
         }
         // An ordinary write, a store that cannot grow, and a segment that was opened
         // for a remove out of the reserve: the write needs a segment of its own (and
         // is refused when there is none above the reserve), or the reserve would
         // drain into ordinary writes one remove at a time.
         if (_seg_promises && _promises_of_reserve)
            trim_promises(0);
         if (!_seg_promises)
         {
            _sega.claim_segments(want, allocator::space_role::ordinary);  // throws
            _seg_promises        = want;
            _promises_of_reserve = false;
         }
         replace_active_segment();
         return;
      }

      // A promise a remove was given out of the reserve is not one an ordinary write
      // may use: give it back and ask as what this operation is.
      if (_seg_promises && _promises_of_reserve && !freeing)
         trim_promises(0);
      if (_seg_promises >= want)
         return;
      _sega.claim_segments(want - _seg_promises,
                           freeing ? allocator::space_role::freeing
                                   : allocator::space_role::ordinary);  // throws storage_full
      _seg_promises        = want;
      _promises_of_reserve = freeing && tight;
   }

   void allocator_session::count_unused(segment_number seg, uint32_t bytes) noexcept
   {
      if (_background && !_ending && bytes < segment_size / 2)
         _sega.note_left_by_a_copy(seg, bytes);
   }

   bool allocator_session::try_ensure_background_space(uint64_t bytes)
   {
      _background = true;
#ifdef SAL_TRACK_ADMISSION
      admission().admitted = 0;  // (a background session's allocations are not a write's)
#endif
      if (_alloc_seg_ptr && current_allocation_capacity() >= bytes)
         return true;
      const uint32_t want = segments_for(bytes);
      if (_seg_promises >= want)
         return true;
      if (!_sega.claim_segments(want - _seg_promises, allocator::space_role::background))
         return false;
      _seg_promises = want;
      return true;
   }

   void allocator_session::init_active_segment()
   {
      auto t0 = std::chrono::steady_clock::now();

      const bool promised = _seg_promises != 0;
      if (promised)
         --_seg_promises;
      const bool of_reserve = promised && _promises_of_reserve;
      auto [num, ptr] = _sega.get_new_segment(
          _alloc_to_pinned, promised,
          _background    ? allocator::space_role::background
          : _reserve_ok ? allocator::space_role::freeing
                        : allocator::space_role::ordinary);
      _alloc_seg_num      = num;
      _alloc_seg_ptr      = ptr;
      _segment_of_reserve = of_reserve;
      count_as_segment_holder(_alloc_to_pinned ? 1 : 0);
      SAL_CRASH_POINT("segment:handed_out");

      // Initialize segment header with session information
      _alloc_seg_ptr->_session_id = _session_num;
      _alloc_seg_ptr->_seg_sequence =
          _sega._mapped_state->_session_data.next_session_segment_seq(_session_num);
      _alloc_seg_ptr->_open_time_usec  = sal::get_current_time_msec();
      _alloc_seg_ptr->_close_time_usec = msec_timestamp(0);  // Will be set when segment is closed
      SAL_CRASH_POINT("segment:initialized");

      ++_seg_alloc_count;
      _seg_alloc_ns += std::chrono::duration_cast<std::chrono::nanoseconds>(
                           std::chrono::steady_clock::now() - t0).count();
   }

   /**
    * Reclaims the most recently allocated size bytes
    * 
    * @param size The size of the object to reclaim
    * @return true if the object was reclaimed, false otherwise
    */
   bool allocator_session::unalloc(uint32_t size)
   {
      if (not _alloc_seg_ptr) [[unlikely]]
         return false;

      size = ucc::round_up_multiple<cacheline_size>(size);   // inverse of alloc_data's grain rounding

      assert(reinterpret_cast<alloc_header*>(_alloc_seg_ptr->data +
                                             _alloc_seg_ptr->get_alloc_pos() - size)
                 ->size() == size);

      _alloc_seg_ptr->unalloc(size);
      SAL_CRASH_POINT("segment:unallocated");
      return true;
   }
   void allocator_session::sync(sync_type st)
   {
      sync(st, _sega._mapped_state->_config, {});
   }

   void allocator_session::sync(sync_type st, const runtime_config& cfg, std::span<char> user_data)
   {
      // Sync the active segment to advance the modify boundary (_first_write_pos) past all
      // committed data. Without this, is_read_only() returns false for
      // objects in the current segment even after transaction commit.
      if (_alloc_seg_ptr and not _alloc_seg_ptr->is_finalized() and
          (_alloc_seg_ptr->get_alloc_pos() > _alloc_seg_ptr->get_first_write_pos() ||
           !user_data.empty()))
      {
         auto pos_before = _alloc_seg_ptr->get_alloc_pos();
         _sega.record_session_write(_session_num,
                                    _alloc_seg_ptr->sync(st, cfg, user_data));
         count_sync(pos_before, _alloc_seg_ptr->get_alloc_pos());
         // Count sync header padding as reclaimable space so the compactor
         // knows segments filled with many small commits are mostly free.
         auto sync_hdr_size = _alloc_seg_ptr->get_alloc_pos() - pos_before;
         _sega._mapped_state->_segment_data.add_freed_space(
             _alloc_seg_num,
             _alloc_seg_ptr,
             _alloc_seg_ptr->data + pos_before,
             sync_hdr_size,
             "active_sync_padding");
         count_unused(_alloc_seg_num, sync_hdr_size);
         SAL_CRASH_POINT("sync:active_synced");
      }

      drain_dirty_segments(st, cfg, user_data);
      SAL_CRASH_POINT("sync:dirty_drained");
      _sega.sync(st);
   }

   // Every segment this session finalized since its last sync: write its
   // terminal sync header, make it read-only, sync it at `st`, and hand it to
   // the compactor. This runs whether or not the session has an active
   // segment: after next_allocation_segment() (a big value's chunk placement)
   // it has none, and the commit that follows must still make what it wrote
   // read-only and durable.
   void allocator_session::drain_dirty_segments(sync_type             st,
                                                const runtime_config& cfg,
                                                std::span<char>       user_data)
   {
      segment_number seg_num = _dirty_segments.pop();
      while (seg_num != segment_number(-1))
      {
         SAL_CRASH_POINT("sync:dirty_popped");
         auto seg = _sega.get_segment(seg_num);

         // Snapshot alloc_pos before sync(). If sync()'s fall-through path
         // wrote a small terminal sync_header (the partial-segment finalize
         // case), the unused tail [pos_before_terminal, segment_size - footer)
         // is reclaimable by the compactor and must be recorded as
         // freed_space exactly once. The caller — not segment::sync() — owns
         // this accounting because the segment-side sync_header's size()
         // intentionally only covers the marker itself.
         const uint32_t pos_before = seg->get_alloc_pos();
         const bool was_partial_finalized =
             seg->is_finalized() and not seg->is_read_only();

         uint64_t bytes_synced = 0;
         try
         {
            bytes_synced = seg->sync(st, cfg, user_data);
         }
         catch (...)
         {
            // It stays in the queue for the next sync (as the Rust port keeps it):
            // dropped here it would stay flagged active for good.
            _dirty_segments.push(seg_num);
            throw;
         }
         count_sync(pos_before, seg->get_alloc_pos());
         SAL_CRASH_POINT("sync:dirty_synced");
         _sega.record_session_write(_session_num, bytes_synced);

         // Only attribute last_aheader to freed_space when sync() actually
         // wrote a new sync_header in *this* drain pass. The natural-fill
         // path already accounted for the terminal sync_header in the
         // active-segment block of allocator_session::sync; calling
         // record_freed_space on the same last_aheader during the drain
         // would double-count its bytes against this segment's freed_space
         // counter and trip the overflow assertion when live data is small
         // (heavy-COW workloads like Bitcoin Core's chainstate flush).
         if (bytes_synced > 0)
         {
            auto ahead = seg->get_last_aheader();
            _sega.record_freed_space(_session_num, ahead, "drain_terminal_sync_header");
            count_unused(seg_num, ahead->size());
         }

         // If this drain pass transitioned a partial-finalized segment to
         // fully read-only via the fall-through path, the bytes past the
         // terminal sync_header are unallocated tail — reclaimable by the
         // compactor, and must be recorded once. (Must match segment_impl's grain.)
         constexpr uint32_t terminal_size = sal::cacheline_size;
         const bool wrote_fall_through_terminal =
             was_partial_finalized and seg->is_read_only() and bytes_synced > 0 and
             seg->get_alloc_pos() == pos_before + terminal_size and
             seg->get_last_aheader()->size() == terminal_size;
         if (wrote_fall_through_terminal)
         {
            constexpr uint32_t footer        = mapped_memory::segment_footer_size;
            const uint32_t     tail_start    = pos_before + terminal_size;
            if (tail_start + footer < segment_size)
            {
               const uint32_t tail = segment_size - footer - tail_start;
               _sega._mapped_state->_segment_data.add_freed_space(
                   seg_num,
                   seg,
                   seg->data + tail_start,
                   tail,
                   "drain_fall_through_tail");
               count_unused(seg_num, tail);
            }
         }

         assert(seg->is_finalized() ? seg->is_read_only() : true);
         if (seg->is_read_only())
         {
            _sega._mapped_state->_segment_data.prepare_for_compaction(
                seg_num, seg->age_accumulator.average());
            SAL_CRASH_POINT("sync:dirty_compactable");
         }
         seg_num = _dirty_segments.pop();
      }
   }
}  // namespace sal
