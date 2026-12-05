#pragma once
#include <sal/alloc_header.hpp>
#include <sal/durable_io.hpp>
#include <sal/mapped_memory/segment.hpp>

namespace sal
{
   namespace mapped_memory
   {
      /// @return the total bytes synced/written by this session
      /// @tparam UserData the type of the user data to be stored in the sync header, must be
      /// POD and <= 44 bytes
      uint64_t segment::sync(sync_type st, const runtime_config& cfg, std::span<char> user_data)
      {
         // What this sync does, decided ONCE. `cfg` is, on the commit paths, the store's
         // live configuration, which allocator::set_runtime_config rewrites from another
         // thread: were the switch read where the sync decides to pad and again where
         // it decides to protect, a change between the two would protect a page the
         // sync did not pad, with allocation going on in it, and the writer's next
         // allocation would fault.
         const bool protects = sync_protects_pages(st, cfg.write_protect_on_commit);
         const bool pads     = protects;  // sync_pads_to_page: the same question
         const bool flushes  = sync_flushes_pages(st);
         static_assert(sync_pads_to_page(sync_type::none, true) &&
                       !sync_pads_to_page(sync_type::fsync, false));

         auto alloc_pos = get_alloc_pos();

         uint32_t cur_first_writable_page_pos = _first_write_pos.load(std::memory_order_relaxed);

         // Detect the fall-through case: a segment was finalized via
         // allocator_session::finalize_active_segment() (which doesn't run
         // sync()), so it sits in `finalized && !read_only` with
         // alloc_pos == the modify boundary. We must complete the
         // transition to read-only here, but with a small terminal
         // sync_header — NOT one that claims the entire unused tail as its
         // "size", because:
         //   - record_freed_space(seg, last_aheader) in the caller adds
         //     last_aheader->size() to the segment's freed_space counter.
         //   - If we made that header span the unused tail (~28 MB), we'd
         //     be claiming "this many bytes are reclaimable here" all in
         //     one shot. The unused tail IS reclaimable, but the freed_space
         //     accounting is per-segment and capped by segment_size; mixing
         //     "padding bytes within [0, alloc_pos)" already counted during
         //     the active-segment per-page sync path with "the tail" breaks
         //     bounds and trips the assertion in add_freed_space.
         // So this fall-through writes a one-grain terminal header (just a
         // marker for compaction's alloc_header chain walk), advances
         // the modify boundary directly to the segment's end, mprotects/
         // msyncs the rest. The caller is responsible for accounting the
         // unused-tail bytes in freed_space exactly once.
         // A sync header is sizeof(sync_header) = 68 bytes, its checksum last, and
         // positions are whole grains of 128. A segment that is still written keeps
         // room for the header that will close it: its allocation position stays at or
         // below segment_size - 256, from where 192 bytes are left before the footer
         // (allocator_session::fresh_allocation_capacity; from segment_size - 128 only
         // 64 are, too few). Every header written while the segment stays open must
         // keep that: a marker (one grain, for a
         // commit that wrote nothing but has root information) is written only where a
         // whole grain is left behind it for the closing header. Where it is not, this
         // header is the closing one: the segment is closed and the header written by
         // the code below, to the end of the usable space. (A marker in the last
         // grains left the next header 64 bytes: it ran 4 bytes into the footer, over
         // the allocation position.)
         const bool nothing_new = alloc_pos <= cur_first_writable_page_pos;
         const bool wants_marker =
             nothing_new && !user_data.empty() && not is_finalized() && not is_read_only();
         const bool closes_instead = wants_marker && alloc_pos + 2 * cacheline_size > end_pos();
         if (closes_instead)
         {
            // (checked before the segment is closed: a refusal leaves it as it was)
            require_header_room(alloc_pos, end_pos() - alloc_pos);
            finalize();
         }
         if (nothing_new && !closes_instead)
         {
            if (wants_marker)
            {
               constexpr uint32_t marker_size = cacheline_size;   // grain-aligned: alloc continues after
               require_header_room(alloc_pos, marker_size);
               assert(user_data.size() <= sync_header_user_data_capacity);

               SAL_TRACK_LOCK();
               char* alloc_ptr = data + alloc_pos;
               auto* ahead     = new (alloc_ptr) sync_header(marker_size);
               ahead->set_timestamp(sal::get_current_time_usec());
               ahead->set_prev_aheader_pos(_last_aheader_pos);
               memcpy(ahead->user_data(), user_data.data(), user_data.size());
               ahead->set_user_data_size(user_data.size());
               {
                  auto lah = get_last_aheader();
                  if (lah->type() == header_type::sync_head)
                     ahead->set_start_checksum_pos(_last_aheader_pos + lah->size());
                  auto cksum = alloc_pos + ahead->checksum_offset() -
                               ahead->start_checksum_pos();
                  if (cfg.checksum_on_commit)
                     ahead->set_sync_checksum(
                         XXH3_64bits(data + ahead->start_checksum_pos(), cksum));
               }
               _last_aheader_pos = alloc_pos;
               set_alloc_pos(alloc_pos + marker_size);
               SAL_TRACK_ALLOC(ahead, marker_size, "metadata_sync_header");
               SAL_CRASH_POINT("segsync:marker_written");
               if (flushes)
               {
                  const uint32_t page_size = system_config::os_page_size();
                  const uint32_t page_pos  = alloc_pos & ~(page_size - 1);
                  int mode = st == sync_type::msync_async ? MS_ASYNC : MS_SYNC;
                  durable_msync(data + page_pos, page_size, mode);
               }
               return marker_size;
            }

            //  1. Not finalized: still being written. Tail is writable. NOOP.
            //  2. Finalized && read_only: terminal state, no work.
            //  3. Finalized && !read_only: write small terminal header,
            //     mprotect + msync the rest, advance fwp to end.
            if (not is_finalized() or is_read_only())
               return 0;

            constexpr uint32_t terminal_size = cacheline_size;   // grain-aligned
            require_header_room(alloc_pos, terminal_size);

            // Lock the tracker for the entire sync_header alloc bookkeeping
            // (alloc_pos bump + SAL_TRACK_ALLOC) so concurrent ops can't
            // observe a torn invariant.
            SAL_TRACK_LOCK();
            char* alloc_ptr = data + alloc_pos;
            auto* ahead     = new (alloc_ptr) sync_header(terminal_size);
            ahead->set_timestamp(sal::get_current_time_usec());
            ahead->set_prev_aheader_pos(_last_aheader_pos);
            memcpy(ahead->user_data(), user_data.data(), user_data.size());
            ahead->set_user_data_size(user_data.size());
            {
               auto lah = get_last_aheader();
               if (lah->type() == header_type::sync_head)
                  ahead->set_start_checksum_pos(_last_aheader_pos + lah->size());
               auto cksum = alloc_pos + ahead->checksum_offset() - ahead->start_checksum_pos();
               if (cfg.checksum_on_commit)
                  ahead->set_sync_checksum(
                      XXH3_64bits(data + ahead->start_checksum_pos(), cksum));
            }
            _last_aheader_pos = alloc_pos;
            set_alloc_pos(alloc_pos + terminal_size);
            // Track AFTER alloc_pos bumped so the invariant holds.
            SAL_TRACK_ALLOC(ahead, terminal_size, "fall_through_terminal_header");
            SAL_CRASH_POINT("segsync:terminal_written");

            // Make the entire remainder of the segment read-only.
            // (a position left mid-page by a sync without protection: the page it is
            // in holds only committed data below it, and is protected whole)
            const uint64_t newly_read_only = segment_size - cur_first_writable_page_pos;
            uint32_t old_fwp_pos =
                cur_first_writable_page_pos & ~uint32_t(system_config::os_page_size() - 1);
            _first_write_pos.store(uint32_t(segment_size), std::memory_order_relaxed);
            SAL_CRASH_POINT("segsync:terminal_read_only");
            uint64_t protect_size = segment_size - old_fwp_pos;

            if (protects && mprotect(data + old_fwp_pos, protect_size, PROT_READ))
            {
               SAL_ERROR("mprotect failed: {}", strerror(errno));
               throw std::runtime_error("mprotect failed");
            }
            if (flushes)
            {
               int mode = st == sync_type::msync_async ? MS_ASYNC : MS_SYNC;
               durable_msync(data + old_fwp_pos, protect_size, mode);
            }
            assert(is_finalized() ? is_read_only() : true);
            return newly_read_only;
         }

         char* alloc_ptr = data + alloc_pos;

         // Where this sync ends. A sync that protects pages
         // (runtime_config::write_protect_on_commit, or the level sync_type::mprotect)
         // ends at the next page boundary at least 64 bytes on (positions are whole
         // grains of 128, so that leaves the 68-byte header a grain or more): only
         // whole pages can be protected, so what follows must start on a new one. A
         // sync that protects nothing, whether it flushes or not, has no reason to:
         // its header takes one grain and allocation goes on right behind it.
         uint32_t next_page_pos =
             pads
                 ? ucc::round_up_multiple<uint32_t>(alloc_pos + 64,
                                                    system_config::os_page_size())
                 : alloc_pos + cacheline_size;

         // Nothing fits behind this header (a segment that is still written keeps one
         // grain for its last header): the segment is full. It is closed, and wholly
         // read-only from here on.
         const bool fills = !is_finalized() && next_page_pos + cacheline_size > end_pos();
         if (is_finalized() || fills)
            next_page_pos = segment_size;

         auto new_alloc_pos = std::min<uint32_t>(next_page_pos, end_pos());

         // Set size to reach page boundary
         auto asize = new_alloc_pos - alloc_pos;
         // (before the segment is closed: a refusal leaves it as it was)
         require_header_room(alloc_pos, asize);
         if (fills)
            finalize();

         auto ahead = new (alloc_ptr) sync_header(asize);
         ahead->set_timestamp(sal::get_current_time_usec());
         ahead->set_prev_aheader_pos(_last_aheader_pos);
         memcpy(ahead->user_data(), user_data.data(), user_data.size());
         ahead->set_user_data_size(user_data.size());
         auto lah = get_last_aheader();

         if (lah->type() == header_type::sync_head)
            ahead->set_start_checksum_pos(_last_aheader_pos + lah->size());

         auto cheksum_size = alloc_pos + ahead->checksum_offset() - ahead->start_checksum_pos();

         assert(alloc_pos <= segment_size - 64);
         SAL_CRASH_POINT("segsync:header_built");
         _last_aheader_pos = alloc_pos;

         // TODO: maybe restore this once we are validating it in recovery
         if (cfg.checksum_on_commit)
            ahead->set_sync_checksum(XXH3_64bits(data + ahead->start_checksum_pos(), cheksum_size));

         // (rounded down to its page: see the terminal case above)
         const uint32_t boundary_before         = _first_write_pos.load(std::memory_order_relaxed);
         auto           old_first_writable_page_pos =
             boundary_before & ~uint32_t(system_config::os_page_size() - 1);

         SAL_CRASH_POINT("segsync:header_linked");
         _first_write_pos.store(next_page_pos, std::memory_order_relaxed);
         SAL_CRASH_POINT("segsync:read_only_advanced");
         uint64_t protect_size = next_page_pos - old_first_writable_page_pos;
         assert(protect_size > 0);
         {
            // Atomic {alloc_pos bump + mark_alloc} for the verifier.
            SAL_TRACK_LOCK();
            set_alloc_pos(new_alloc_pos);
            SAL_TRACK_ALLOC(ahead, asize, "active_sync_header");
         }
         SAL_CRASH_POINT("segsync:alloc_pos_advanced");

         // Whole pages, for the protection and for the flush alike: from the start of
         // the page the boundary lay in to the end of the page this sync ends in. (A
         // sync that pads ends on a page boundary. One that flushes without padding
         // would flush the page its header lies in as it is now, and the next sync
         // would flush that page again with what was written to it since.)
         protect_size = std::min<uint64_t>(segment_size,
                                           ucc::round_up_multiple<uint64_t>(
                                               next_page_pos, system_config::os_page_size())) -
                        old_first_writable_page_pos;
         if (protects &&
             mprotect(data + old_first_writable_page_pos, protect_size, PROT_READ))
         {
            SAL_ERROR("mprotect failed: {}", strerror(errno));
            throw std::runtime_error("mprotect failed");
         }
         if (flushes)
         {
            int mode = st == sync_type::msync_async ? MS_ASYNC : MS_SYNC;
            durable_msync(data + old_first_writable_page_pos, protect_size, mode);
         }
         assert(is_finalized() ? is_read_only() : true);
         return next_page_pos - boundary_before;  // what this sync closed
      }
   }  // namespace mapped_memory
}  // namespace sal
