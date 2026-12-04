#pragma once
#include <adb/concepts.hpp>
#include <sal_art_ref/radix_engine.hpp>

namespace sal_art_ref::radix
{
   struct engine
   {
      static constexpr uint64_t max_value_size = large_value_detail::max_value_size;
      using database      = sal_art_ref::radix::database;
      using write_session = sal_art_ref::radix::write_session;
      using read_session  = sal_art_ref::radix::read_session;
      using transaction   = sal_art_ref::radix::transaction;
      using cursor        = sal_art_ref::radix::cursor;
      using shared_tree   = sal_art_ref::radix::shared_tree;
      using config        = sal_art_ref::radix::runtime_config;
      /// Thrown by a write that needs storage the store cannot take: it reached
      /// config::max_database_size, or its filesystem has no more than
      /// config::min_free_disk_space free (`which` says which, with the numbers).
      /// Abort the transaction; the database remains usable. The same type as the
      /// Small Engine's (psitri::storage_full).
      using storage_full  = sal::storage_full;
      using usage         = sal::storage_usage;
      /// What database::health() returns, and an entry of database::health_segments().
      using health         = sal::store_health;
      using segment_health = sal::segment_health;
   };
   static_assert(adb::openable_engine<engine, sal::open_mode>);
}
