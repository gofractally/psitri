#pragma once

#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <string_view>

#include <sal/numbers.hpp>
#include <ucc/padded_atomic.hpp>

namespace sal::mapped_memory
{
   enum class session_operation : uint8_t
   {
      cursor_get = 0,
      cursor_find,
      cursor_lower_bound,
      cursor_upper_bound,
      cursor_seek,
      cursor_next,
      cursor_prev,
      cursor_value,
      cursor_value_size,
      cursor_count_keys,
      cursor_key_info,
      txn_get,
      txn_lower_bound,
      txn_upper_bound,
      txn_insert,
      txn_update,
      txn_upsert,
      txn_upsert_sorted,
      txn_remove,
      txn_remove_range_any,
      txn_remove_range_counted,
      tree_upsert,
      tree_remove,
      tree_remove_range_any,
      tree_remove_range_counted,
      count
   };

   inline constexpr uint32_t session_operation_count =
       static_cast<uint32_t>(session_operation::count);

   inline constexpr std::array<std::string_view, session_operation_count>
       session_operation_names = {
           "cursor.get",
           "cursor.find",
           "cursor.lower_bound",
           "cursor.upper_bound",
           "cursor.seek",
           "cursor.next",
           "cursor.prev",
           "cursor.value",
           "cursor.value_size",
           "cursor.count_keys",
           "cursor.key_info",
           "txn.get",
           "txn.lower_bound",
           "txn.upper_bound",
           "txn.insert",
           "txn.update",
           "txn.upsert",
           "txn.upsert_sorted",
           "txn.remove",
           "txn.remove_range_any",
           "txn.remove_range_counted",
           "tree.upsert",
           "tree.remove",
           "tree.remove_range_any",
           "tree.remove_range_counted",
       };

   inline constexpr std::size_t session_operation_cacheline_size =
       ucc::hardware_cacheline_size;

   struct alignas(session_operation_cacheline_size) session_operation_slot
   {
      std::array<std::atomic<uint64_t>, session_operation_count> counts{};
      // (gofractally/psitri#52) In what was padding of the row (bytes 200..215 of 256;
      // zero in every file written before): the session's syncs. Same owner, same
      // discipline as the counts. The file's schema_version is unchanged: a build
      // without these fields neither reads nor writes them.
      /// Calls of segment::sync by this session that wrote a sync header.
      std::atomic<uint64_t> syncs{0};
      /// Over those calls: bytes the header's region took of the segment (the
      /// allocation position after the sync less the position before) less the 64
      /// bytes the header itself is given.
      std::atomic<uint64_t> sync_padding_bytes{0};

      /// The bytes of a sync header's region that are the header's own.
      static constexpr uint32_t sync_header_own_bytes = 64;

      void clear() noexcept
      {
         for (auto& count : counts)
            count.store(0, std::memory_order_relaxed);
         syncs.store(0, std::memory_order_relaxed);
         sync_padding_bytes.store(0, std::memory_order_relaxed);
      }

      /// A sync by the session's owner moved the allocation position by `region`
      /// bytes (a sync header and what follows it to the end of the page): a load and
      /// a store each, see add_by_owner.
      void add_sync_by_owner(uint32_t region) noexcept
      {
         syncs.store(syncs.load(std::memory_order_relaxed) + 1, std::memory_order_relaxed);
         sync_padding_bytes.store(
             sync_padding_bytes.load(std::memory_order_relaxed) +
                 (region > sync_header_own_bytes ? region - sync_header_own_bytes : 0),
             std::memory_order_relaxed);
      }

      void add(session_operation op, uint64_t delta = 1) noexcept
      {
         counts[static_cast<uint32_t>(op)].fetch_add(delta, std::memory_order_relaxed);
      }

      /// One more, by the thread that owns the session this row belongs to: a load
      /// and a store, not a locked add. A session is used by one thread at a time, so
      /// its row has one writer; readers (the health sampler) see either count.
      void add_by_owner(session_operation op, uint64_t delta = 1) noexcept
      {
         auto& count = counts[static_cast<uint32_t>(op)];
         count.store(count.load(std::memory_order_relaxed) + delta, std::memory_order_relaxed);
      }

      uint64_t get(session_operation op) const noexcept
      {
         return counts[static_cast<uint32_t>(op)].load(std::memory_order_relaxed);
      }
   };

   static_assert(sizeof(session_operation_slot) % session_operation_cacheline_size == 0,
                 "session op slots should not share cache lines");
   // (the Rust port reads the row by these numbers: sal/src/health.rs)
   static_assert(sizeof(session_operation_slot) == 256);
   static_assert(offsetof(session_operation_slot, syncs) == 200);
   static_assert(offsetof(session_operation_slot, sync_padding_bytes) == 208);

   struct session_operation_stats
   {
      static constexpr uint64_t magic_value = 0x7073697472696f70ull;  // psitriop
      static constexpr uint32_t schema_version = 1;
      static constexpr uint32_t session_cap = 64;

      std::atomic<uint64_t> magic{magic_value};
      std::atomic<uint32_t> version{schema_version};
      std::atomic<uint32_t> session_capacity{session_cap};
      std::atomic<uint32_t> operation_capacity{session_operation_count};
      std::atomic<uint32_t> reserved{0};

      std::array<session_operation_slot, session_cap> sessions;

      void reset() noexcept
      {
         magic.store(magic_value, std::memory_order_relaxed);
         version.store(schema_version, std::memory_order_relaxed);
         session_capacity.store(session_cap, std::memory_order_relaxed);
         operation_capacity.store(session_operation_count, std::memory_order_relaxed);
         reserved.store(0, std::memory_order_relaxed);
         for (auto& session : sessions)
            session.clear();
      }

      bool compatible() const noexcept
      {
         return magic.load(std::memory_order_relaxed) == magic_value &&
                version.load(std::memory_order_relaxed) == schema_version &&
                session_capacity.load(std::memory_order_relaxed) == session_cap &&
                operation_capacity.load(std::memory_order_relaxed) == session_operation_count;
      }

      void add(allocator_session_number session,
               session_operation        op,
               uint64_t                 delta = 1) noexcept
      {
         if (*session >= session_cap)
            return;
         sessions[*session].add(op, delta);
      }

      uint64_t get(allocator_session_number session, session_operation op) const noexcept
      {
         if (*session >= session_cap)
            return 0;
         return sessions[*session].get(op);
      }

      uint64_t total(session_operation op) const noexcept
      {
         uint64_t result = 0;
         for (uint32_t i = 0; i < session_cap; ++i)
            result += sessions[i].get(op);
         return result;
      }

      /// Syncs that wrote a header, and their padding, summed over the session rows.
      void sync_totals(uint64_t& syncs, uint64_t& padding_bytes) const noexcept
      {
         syncs = padding_bytes = 0;
         for (uint32_t i = 0; i < session_cap; ++i)
         {
            syncs         += sessions[i].syncs.load(std::memory_order_relaxed);
            padding_bytes += sessions[i].sync_padding_bytes.load(std::memory_order_relaxed);
         }
      }

      /// Every kind, summed over the session rows (relaxed loads; no row is locked).
      void totals(std::array<uint64_t, session_operation_count>& out) const noexcept
      {
         out.fill(0);
         for (uint32_t i = 0; i < session_cap; ++i)
            for (uint32_t op = 0; op < session_operation_count; ++op)
               out[op] += sessions[i].counts[op].load(std::memory_order_relaxed);
      }
   };
}  // namespace sal::mapped_memory
