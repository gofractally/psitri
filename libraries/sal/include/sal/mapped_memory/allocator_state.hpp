#pragma once
#include <atomic>
#include <cstddef>
#include <sal/alloc_header.hpp>
#include <sal/config.hpp>
#include <sal/control_block.hpp>
#include <sal/mapped_memory/cache_difficulty_state.hpp>
#include <sal/mapped_memory/read_lock_queue.hpp>
#include <sal/mapped_memory/segment.hpp>
#include <sal/mapped_memory/segment_provider.hpp>
#include <sal/mapped_memory/segment_thread_state.hpp>
#include <sal/mapped_memory/session_data.hpp>
#include <ucc/padded_atomic.hpp>

namespace sal
{
   namespace mapped_memory
   {
      /**
       * The data stored in the allocator_state is not written to disk on sync
       * and may be in a corrupt state after a hard crash. All values contained
       * within the allocator_state must be reconstructed from the segments
       */
      struct allocator_state
      {
         /// What says that a `header` file holds THIS struct. The file is mapped and its
         /// fields are used where they lie, so a file written with any other layout
         /// (another version of this struct, of runtime_config or of anything it
         /// contains) must be refused, never read: its free-segment map and queues
         /// would be taken from the wrong bytes. The stamp is the first thing in the
         /// file. `layout` changes with the size of the struct; `layout_version` is to
         /// be raised by hand for a change that keeps the size, and for a change to
         /// any of the store's other mapped files (`ptrs`, `iref`, their
         /// `free_list.bin`, `roots`, the footer of a segment), which carry no stamp of
         /// their own and are read only after this one has been accepted. The
         /// static_asserts after this struct are what notices such a change.
         static constexpr uint64_t header_magic   = 0x316864722d6c6173ull;  // "sal-rdh1"
         static constexpr uint64_t layout_version = 1;
         static constexpr uint64_t layout_stamp(uint64_t struct_size) noexcept
         {
            return (layout_version << 48) | struct_size;
         }
         uint64_t magic  = 0;  // set last, once the rest of a new header is in place
         uint64_t layout = 0;

         // set to 0 just before exit, set to 1 when opening database
         std::atomic<bool> clean_exit_flag;
         runtime_config    _config;

         // Thread state for the read bit decay thread
         segment_thread_state  read_bit_decay_thread_state;
         std::atomic<uint32_t> next_clear_read_bit_position{0};

         // Thread state for the segment provider thread
         segment_thread_state segment_provider_thread_state;

         // gofractally/psitri#52. These three words lie in what was padding between the
         // provider's thread state and its (64-byte aligned) queues: 48 bytes that every
         // header of layout_version 1 has and that were never written (zero from the
         // file's creation). The size of the struct and the offset of everything else
         // are unchanged, so the stamp is unchanged: a store written before these
         // fields opens here (they are stored afresh at every open) and a store
         // written here opens with a build that does not know them (it does not look).
         //
         /// The address space asked of the system for the segment file at this open
         /// (block_allocator: allocator.cpp address_space_for), bytes.
         std::atomic<uint64_t> address_space_asked{0};
         /// What was granted: the request, or a half, a quarter, ... of it when the
         /// system refused (block_allocator's constructor). The file cannot grow past
         /// it in this open. Less than address_space_asked: the request was refused.
         std::atomic<uint64_t> address_space_granted{0};
         /// Bytes the compactor has copied since open (compacted segments and
         /// promotions to the cache). One writer, the compactor thread: a load and a
         /// store. Zeroed at open. On this line: the provider thread's heartbeat (one
         /// store a millisecond) and, with lines of 128 bytes, the first slots of the
         /// queue of prepared segments (touched when a segment is prepared or taken);
         /// nothing a writer touches per write.
         std::atomic<uint64_t> compactor_bytes_copied{0};
         /// Padding still unused (zero).
         uint64_t _unused_before_provider[3] = {0, 0, 0};

         segment_provider     _segment_provider;

         // Thread state for the release thread (frees objects with fine-grained read locks)
         segment_thread_state   release_thread_state;

         // Thread state for the compactor thread
         segment_thread_state   compact_thread_state;
         cache_difficulty_state _cache_difficulty_state;

         segment_thread_state pinned_compact_thread_state;

         // read lock queue, compactor pushes provider pops
         read_lock_queue _read_lock_queue;

         // data per session
         session_data _session_data;

         // data per segment
         segment_data _segment_data;
      };

      // THE LAYOUT OF A STORE'S MAPPED FILES, pinned. A store is refused at open when
      // its stamp differs (allocator_state::layout_stamp), and the stamp only changes by
      // itself with sizeof(allocator_state). Everything else that would make this build
      // read an existing store's bytes as something they are not is pinned here: fields
      // of the header that move without changing its size, and the records of the files
      // that have no stamp.
      //
      // A FAILING ASSERT HERE MEANS: RAISE allocator_state::layout_version (stores
      // written before the change are then refused at open instead of misread), and
      // then set the assert to the new value. (root_object_record, the records of the
      // `roots` file, is pinned where it is defined: allocator.hpp. The zone header of
      // the control-block files is pinned in control_block_alloc.hpp.)
// (offsetof into these types is conditionally supported: they have no virtual members
// and no bases with data, and both compilers the store is built with give the offset.)
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Winvalid-offsetof"
#define SAL_PIN_LAYOUT(what, value) \
   static_assert((what) == (value), "the layout of a mapped file changed: raise " \
                                    "allocator_state::layout_version (allocator_state.hpp)")
// What is padded to the machine's cache line has two layouts: lines of 64 bytes (x86-64)
// and of 128 (Apple silicon). A store is not carried from one to the other; the sizes
// differ, so the stamp refuses it.
#define SAL_PIN_LAYOUT_BY_LINE(what, with_64, with_128) \
   SAL_PIN_LAYOUT(what, ucc::hardware_cacheline_size == 128 ? (with_128) : (with_64))
      static_assert(ucc::hardware_cacheline_size == 64 || ucc::hardware_cacheline_size == 128);
      SAL_PIN_LAYOUT(allocator_state::layout_version, 1);
      SAL_PIN_LAYOUT_BY_LINE(sizeof(allocator_state), 93616640, 93637376);
      SAL_PIN_LAYOUT(offsetof(allocator_state, magic), 0);
      SAL_PIN_LAYOUT(offsetof(allocator_state, layout), 8);
      SAL_PIN_LAYOUT(offsetof(allocator_state, clean_exit_flag), 16);
      SAL_PIN_LAYOUT(offsetof(allocator_state, _config), 24);
      SAL_PIN_LAYOUT(offsetof(allocator_state, read_bit_decay_thread_state), 88);
      SAL_PIN_LAYOUT(offsetof(allocator_state, segment_provider_thread_state), 120);
      SAL_PIN_LAYOUT(offsetof(allocator_state, address_space_asked), 144);
      SAL_PIN_LAYOUT(offsetof(allocator_state, address_space_granted), 152);
      SAL_PIN_LAYOUT(offsetof(allocator_state, compactor_bytes_copied), 160);
      SAL_PIN_LAYOUT(offsetof(allocator_state, _segment_provider), 192);
      SAL_PIN_LAYOUT(offsetof(allocator_state, _cache_difficulty_state), 267376);
      SAL_PIN_LAYOUT_BY_LINE(offsetof(allocator_state, _read_lock_queue), 267584, 267648);
      SAL_PIN_LAYOUT_BY_LINE(offsetof(allocator_state, _session_data), 275904, 280192);
      SAL_PIN_LAYOUT_BY_LINE(offsetof(allocator_state, _segment_data), 76839424, 76860160);
      SAL_PIN_LAYOUT(sizeof(runtime_config), 64);
      SAL_PIN_LAYOUT(sizeof(segment_thread_state), 24);
      SAL_PIN_LAYOUT(sizeof(segment_provider), 267136);
      SAL_PIN_LAYOUT(sizeof(cache_difficulty_state), 160);
      SAL_PIN_LAYOUT_BY_LINE(sizeof(read_lock_queue), 8320, 12544);
      SAL_PIN_LAYOUT_BY_LINE(sizeof(session_data), 76563520, 76579968);
      SAL_PIN_LAYOUT(sizeof(segment_data), 16777216);
      // `ptrs`: one control block per object.
      SAL_PIN_LAYOUT(sizeof(control_block), 8);
      // A segment: its size, where its footer starts and what lies in it, and the
      // headers every object and every sync marker in it begins with.
      SAL_PIN_LAYOUT(sizeof(segment), 32u << 20);
      SAL_PIN_LAYOUT(segment_footer_size, 64);
      // (the modify boundary was a page number at -60; it is a byte position at -24, in
      // what was unused. The layout version is not raised: no store exists that was
      // written with the page number and is to be read again.)
      SAL_PIN_LAYOUT(offsetof(segment, _unused_page), sizeof(segment) - 60);
      SAL_PIN_LAYOUT(offsetof(segment, _first_write_pos), sizeof(segment) - 24);
      SAL_PIN_LAYOUT(offsetof(segment, _session_id), sizeof(segment) - 58);
      SAL_PIN_LAYOUT(offsetof(segment, _provider_sequence), sizeof(segment) - 32);
      SAL_PIN_LAYOUT(offsetof(segment, _last_aheader_pos), sizeof(segment) - 28);
      SAL_PIN_LAYOUT(offsetof(segment, age_accumulator), sizeof(segment) - 16);
      SAL_PIN_LAYOUT(sizeof(alloc_header), 16);
      SAL_PIN_LAYOUT(sizeof(sync_header), 68);  // (segment::require_header_room has the number)
#undef SAL_PIN_LAYOUT_BY_LINE
#undef SAL_PIN_LAYOUT
#pragma GCC diagnostic pop
   }  // namespace mapped_memory
}  // namespace sal
