#pragma once
#include <stdexcept>

#include <sal/config.hpp>
#include <sal/control_block_alloc.hpp>
#include <sal/debug.hpp>
#include <sal/mapped_memory/segment.hpp>
#include <sal/numbers.hpp>
#include <ucc/circular_buffer.hpp>
#include <ucc/padded_atomic.hpp>

namespace sal
{
   using rcache_queue_type  = ucc::circular_buffer<ptr_address, 1024 * 256>;
   using release_queue_type = ucc::circular_buffer<ptr_address, 1024 * 32>;

   /// Every session slot of the allocator is in use (64). Thrown by
   /// allocator::create_session, and so by every engine call that makes a
   /// session (start_read_session, start_write_session). Sessions are released
   /// when their owner is destroyed; a caller can hold on to fewer of them and
   /// try again.
   struct session_limit_error : std::runtime_error
   {
      session_limit_error()
          : std::runtime_error("sal: all 64 allocator sessions are in use; a session is "
                               "released when the last reference to it is dropped")
      {
      }
   };

   namespace mapped_memory
   {
      /**
       * Each segment a transaction writes data to gets pushed to this queue,
       * when the transaction is complete (commit or abort), everything it touched
       * is marked read-only so that it can be cached / compacted.
       * 
       * This is sized for 16kb, which enables 4096 segments, each 32 MB, allowing
       * up to 128 GB of dirty memory before an exception is thrown. There would be
       * a lot to compact / recover so it just isn't practical to even consider
       * more.
       */
      struct dirty_segment_queue
      {
         void push(segment_number segment_num)
         {
            // ARBTRIE_WARN("dirty_segment_queue::push: segment_num: ", segment_num);
            // Reached from alloc(), which is noexcept: this limit is fail-stop.
            if (_used >= 4096)
               throw std::runtime_error(
                   "sal: one session finalized more than 4,096 segments (128 GiB) without a "
                   "sync; a transaction this large must be committed in parts");
            _segments[_used++] = segment_num;
         }
         segment_number pop() noexcept
         {
            return _used == 0 ? segment_number(-1) : _segments[--_used];
         }
         void reset() noexcept { _used = 0; }

        private:
         std::array<segment_number, 4096> _segments;
         uint32_t                         _used = 0;
      };

      struct session_data
      {
         /**
          * Capped at 64 because we use 64 bit atomics 
          * in many places 
          */
         static constexpr uint32_t session_cap = 64;

         // Constructor initializes all segment locks to -1
         session_data();

         allocator_session_number alloc_session_num();
         void                     release_session_num(allocator_session_number num) noexcept;
         void                     reset_process_state() noexcept;
	         rcache_queue_type&       rcache_queue(allocator_session_number session_num);
	         release_queue_type&      release_queue(allocator_session_number session_num);
	         const rcache_queue_type& rcache_queue(allocator_session_number session_num) const;
	         const release_queue_type& release_queue(allocator_session_number session_num) const;
	         uint32_t                 max_session_num() const;

         // the maximum number of sessions that can be supported
         constexpr uint32_t session_capacity() const;
         uint32_t           active_session_count() const;
         uint64_t           free_session_bitmap() const;
         uint32_t           session_segment_seq(allocator_session_number session_num) const;
         uint32_t           next_session_segment_seq(allocator_session_number session_num);
         void add_bytes_written(allocator_session_number session_num, uint64_t bytes) noexcept
         {
            // one writer (the session's thread): a load and a store, no locked add
            auto& total = _total_bytes_written[*session_num];
            total.store(total.load(std::memory_order_relaxed) + bytes,
                        std::memory_order_relaxed);
         }
         dirty_segment_queue& dirty_segments(allocator_session_number session_num)
         {
            return _dirty_segments[*session_num];
         }

         /**
          * Gets the total bytes written by a specific session
          * @param session_num The session number to query
          * @return The total bytes written by the session
          */
         uint64_t total_bytes_written(allocator_session_number session_num) const
         {
            return _total_bytes_written[*session_num].load(std::memory_order_relaxed);
         }
         /// Bytes written by every session number since open. Monotone while the store
         /// is open: a slot is zeroed by reset_process_state (open) only, not when its
         /// number is released or given out again.
         uint64_t total_bytes_written() const noexcept
         {
            uint64_t sum = 0;
            for (const auto& total : _total_bytes_written)
               sum += total.load(std::memory_order_relaxed);
            return sum;
         }

        private:
         void notify_sync_thread(allocator_session_number session_num);

         // 1 bits mean free, 0 bits mean in use
         std::atomic<uint64_t> free_sessions{-1ull};

         // uses the 1/8th the space as tracking 1 bit per potential object id
         // but avoids the contention of using an atomic_hierarchical_bitmap
         // and allows the compactor to group data that is accessed together
         // next to each other in memory. session threads push to
         // their thread-local circular buffer and the compactor pops from
         // them and moves the referenced address to a pinned segment with
         // recent age.
         rcache_queue_type  _rcache_queue[session_cap];
         release_queue_type _release_queue[session_cap];

         /// each transaction
         dirty_segment_queue _dirty_segments[session_cap];

         // the sequence number of the next segment to be allocated by each session
         uint32_t _session_seg_seq[session_cap];

         /** tracks the number of bytes written by each session so we can
          * measure write amplification.
          */
         // (atomic so that a thread that is not the session may read it; the layout
         // is that of the plain word it was)
         std::atomic<uint64_t> _total_bytes_written[session_cap];
         static_assert(sizeof(std::atomic<uint64_t>) == sizeof(uint64_t) &&
                       alignof(std::atomic<uint64_t>) == alignof(uint64_t));
      };

      // Implementation of session_data methods

      inline session_data::session_data() {}

      inline void session_data::reset_process_state() noexcept
      {
         free_sessions.store(~uint64_t{0}, std::memory_order_relaxed);
         for (uint32_t i = 0; i < session_cap; ++i)
         {
            _rcache_queue[i].reset();
            _release_queue[i].reset();
            _dirty_segments[i].reset();
            _session_seg_seq[i] = 0;
            _total_bytes_written[i].store(0, std::memory_order_relaxed);
         }
      }

	      inline rcache_queue_type& session_data::rcache_queue(allocator_session_number session_num)
	      {
	         return _rcache_queue[*session_num];
	      }
	      inline const rcache_queue_type& session_data::rcache_queue(
	          allocator_session_number session_num) const
	      {
	         return _rcache_queue[*session_num];
	      }
	      inline release_queue_type& session_data::release_queue(allocator_session_number session_num)
	      {
	         return _release_queue[*session_num];
	      }
	      inline const release_queue_type& session_data::release_queue(
	          allocator_session_number session_num) const
	      {
	         return _release_queue[*session_num];
	      }

      inline uint32_t session_data::max_session_num() const
      {
         return std::countr_zero(free_sessions.load(std::memory_order_relaxed));
      }

      inline constexpr uint32_t session_data::session_capacity() const
      {
         return sizeof(_rcache_queue) / sizeof(_rcache_queue[0]);
      }

      inline uint32_t session_data::active_session_count() const
      {
         return session_capacity() - std::popcount(free_sessions.load(std::memory_order_relaxed));
      }

      inline uint64_t session_data::free_session_bitmap() const
      {
         return free_sessions.load(std::memory_order_relaxed);
      }

      inline uint32_t session_data::session_segment_seq(allocator_session_number session_num) const
      {
         return _session_seg_seq[*session_num];
      }

      inline uint32_t session_data::next_session_segment_seq(allocator_session_number session_num)
      {
         return _session_seg_seq[*session_num] += 1;
      }

      inline allocator_session_number session_data::alloc_session_num()
      {
         auto     fs_bits = free_sessions.load(std::memory_order_relaxed);
         uint64_t new_fs_bits;
         uint32_t session_num;

         do
         {
            if (fs_bits == 0)
               throw session_limit_error();

            session_num = std::countr_zero(fs_bits);
            new_fs_bits = fs_bits & ~(1ULL << session_num);
         } while (not free_sessions.compare_exchange_weak(fs_bits, new_fs_bits,
                                                          std::memory_order_relaxed));
         return allocator_session_number(session_num);
      }

      inline void session_data::release_session_num(allocator_session_number num) noexcept
      {
         // bit should be 0 (in use) when we attempt to release it
         assert(!(free_sessions.load(std::memory_order_relaxed) & (1ULL << *num)));

         // Set the bit to 1 to mark it as free
         free_sessions.fetch_or(uint64_t(1) << *num, std::memory_order_relaxed);
      }

   }  // namespace mapped_memory
}  // namespace sal
