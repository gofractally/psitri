// database::health(): the passive health figures of a store (gofractally/psibase#2396),
// and the per-session operation counts the Large Engine's public operations feed.
#include <psitri_test/scratch.hpp>
#include <catch2/catch_test_macros.hpp>

#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#include <atomic>
#include <chrono>
#include <filesystem>
#include <string>
#include <thread>
#include <vector>

#include <sal_art_ref/engine.hpp>

namespace
{
   using engine = sal_art_ref::radix::engine;
   using op     = sal::mapped_memory::session_operation;
   using ops_t  = std::array<uint64_t, sal::mapped_memory::session_operation_count>;

   struct temp_dir
   {
      std::filesystem::path path;
      explicit temp_dir(const char* name)
          : path(psitri_test::scratch() / (std::string("large_engine_health_") + name))
      {
         std::filesystem::remove_all(path);
      }
      ~temp_dir() { std::filesystem::remove_all(path); }
   };
   std::string key(unsigned i)
   {
      std::string k = "key-00000000";
      for (int p = 11; i; i /= 10, --p)
         k[size_t(p)] = char('0' + i % 10);
      return k;
   }
   uint64_t& at(ops_t& a, op o) { return a[size_t(o)]; }
   // Polls until `done()` or the time is up; returns what done() last said.
   template <class F>
   bool eventually(F&& done, std::chrono::seconds limit = std::chrono::seconds(30))
   {
      const auto end = std::chrono::steady_clock::now() + limit;
      while (!done())
      {
         if (std::chrono::steady_clock::now() > end)
            return false;
         std::this_thread::sleep_for(std::chrono::milliseconds(5));
      }
      return true;
   }
   uint32_t states(const sal::store_health& h)
   {
      return h.segments_free + h.segments_active + h.segments_read_only + h.segments_pending +
             h.segments_queued;
   }
}  // namespace

TEST_CASE("health: the operation totals are the operations performed, by kind", "[health]")
{
   temp_dir dir("ops");
   auto     db = engine::database::open(dir.path);
   REQUIRE(db->health().operations == ops_t{});  // zeroed at open

   ops_t expect{};
   auto  ws = db->start_write_session();
   {
      auto tx = ws->start_transaction(0);
      for (unsigned i = 0; i < 100; ++i)
         tx.upsert(key(i), "value " + std::to_string(i));
      at(expect, op::txn_upsert) += 100;
      for (unsigned i = 0; i < 10; ++i)
         REQUIRE(tx.remove(key(i)) == 0);
      REQUIRE(tx.remove("absent") == -1);
      at(expect, op::txn_remove) += 11;
      // 10..19: the walk inside the range remove is the engine's and counts nothing
      REQUIRE(tx.remove_range_counted(key(10), key(20)) == 10);
      at(expect, op::txn_remove_range_counted) += 1;
      for (unsigned i = 18; i < 23; ++i)
         REQUIRE(tx.get<std::string>(key(i)).has_value() == (i >= 20));
      REQUIRE(tx.get(key(50), [](std::string_view) {}));
      at(expect, op::txn_get) += 6;
      tx.commit();
   }
   REQUIRE(db->health().operations == expect);

   auto rs = db->start_read_session();
   {
      auto c = rs->create_cursor(0);
      for (unsigned i = 20; i < 27; ++i)
         REQUIRE(c.get<std::string>(key(i)) == "value " + std::to_string(i));
      REQUIRE(!c.get(key(5), [](std::string_view) {}));
      at(expect, op::cursor_get) += 8;

      REQUIRE(c.lower_bound(key(0)));
      REQUIRE(c.key() == key(20));
      REQUIRE(c.lower_bound(key(30)));
      REQUIRE(!c.lower_bound("zzz"));
      at(expect, op::cursor_lower_bound) += 3;

      REQUIRE(c.upper_bound(key(25)));  // floor: one count, though it seeks and steps inside
      REQUIRE(!c.upper_bound("a"));
      at(expect, op::cursor_upper_bound) += 2;

      REQUIRE(c.find(key(40)));
      REQUIRE(!c.find(key(1)));
      at(expect, op::cursor_find) += 2;

      unsigned seen = 0;
      REQUIRE(c.seek_begin());
      at(expect, op::cursor_seek) += 1;
      for (bool ok = true; ok; ok = c.next(), at(expect, op::cursor_next) += 1)
      {
         REQUIRE(c.value<std::string>().has_value());
         at(expect, op::cursor_value) += 1;
         ++seen;
      }
      REQUIRE(seen == 80);

      REQUIRE(c.seek_last());
      REQUIRE(c.seek(key(99)));
      REQUIRE(c.first());
      REQUIRE(c.last());
      at(expect, op::cursor_seek) += 4;
      for (unsigned i = 0; i < 5; ++i)
         REQUIRE(c.prev());
      at(expect, op::cursor_prev) += 5;

      REQUIRE(c.value_size() == int64_t(std::string("value 94").size()));
      at(expect, op::cursor_value_size) += 1;
      REQUIRE(c.get_value([](std::string_view) {}));
      at(expect, op::cursor_value) += 1;
      REQUIRE(c.count_keys() == 80);  // one count; its walk counts nothing
      at(expect, op::cursor_count_keys) += 1;
   }
   // a tree handle's point read is a cursor read
   REQUIRE(ws->get_root(0).get<std::string>(key(33)).has_value());
   at(expect, op::cursor_get) += 1;

   const auto h = db->health();
   for (size_t i = 0; i < expect.size(); ++i)
   {
      INFO(sal::mapped_memory::session_operation_names[i]);
      CHECK(h.operations[i] == expect[i]);
   }
   // What this engine never performs stays 0.
   for (op never : {op::cursor_key_info, op::txn_lower_bound, op::txn_upper_bound, op::txn_insert,
                    op::txn_update, op::txn_upsert_sorted, op::txn_remove_range_any, op::tree_upsert,
                    op::tree_remove, op::tree_remove_range_any, op::tree_remove_range_counted})
      CHECK(h.operations[size_t(never)] == 0);
}

TEST_CASE("health: segments by state, reclaimable bytes and bytes written", "[health]")
{
   temp_dir dir("segments");
   auto     db = engine::database::open(dir.path);
   auto     ws = db->start_write_session();

   const auto empty = db->health();
   CHECK(empty.prior_shutdown == sal::health_prior_shutdown::clean);  // a new store
   CHECK(empty.compactor_running);
   CHECK(empty.sessions >= 2);  // the engine's, this write session's, and the store's own
   CHECK(empty.control_block_zones >= 1);
   CHECK(empty.cache_difficulty != 0);
   CHECK(empty.store_bytes == uint64_t(empty.segment_count) * sal::segment_size);

   // A sampler on a thread that is no session, while the writer runs: the totals never
   // go back.
   std::atomic<bool> stop{false};
   std::atomic<bool> monotone{true};
   std::atomic<uint64_t> samples{0};
   std::thread       sampler([&] {
      sal::store_health            last = db->health();
      std::vector<sal::segment_health> map(4096);
      while (!stop.load())
      {
         const auto now = db->health();
         if (now.bytes_written < last.bytes_written ||
             now.operations[size_t(op::txn_upsert)] < last.operations[size_t(op::txn_upsert)] ||
             now.segment_count < last.segment_count)
            monotone.store(false);
         (void)db->health_segments(map.data(), uint32_t(map.size()));
         last = now;
         samples.fetch_add(1);
      }
   });
   const std::string value(4096, 'v');
   constexpr unsigned keys = 4000;  // 16 MiB of values
   for (unsigned i = 0; i < keys;)
   {
      auto tx = ws->start_transaction(0);
      for (unsigned end = i + 200; i < end; ++i)
         tx.upsert(key(i), value);
      tx.commit();
   }
   REQUIRE(db->wait_for_compactor());
   sal::store_health full;
   // Every segment of the file is in exactly one state once nothing is in transit.
   REQUIRE(eventually([&] {
      full = db->health();
      return states(full) == full.segment_count;
   }));
   CHECK(full.segment_count >= 1);
   CHECK(full.segments_active >= 1);
   CHECK(full.store_bytes >= uint64_t(keys) * value.size());
   CHECK(full.bytes_written >= uint64_t(keys) * value.size());
   CHECK(full.operations[size_t(op::txn_upsert)] == keys);
   CHECK(full.limit_bytes >= full.store_bytes);
   CHECK(!full.cannot_grow);

   // the segment map says the same as the counts
   std::vector<sal::segment_health> map(full.segment_count + 8);
   REQUIRE(eventually([&] {
      full = db->health();
      const uint32_t n = db->health_segments(map.data(), uint32_t(map.size()));
      if (n != full.segment_count)
         return false;
      uint32_t free = 0, active = 0;
      uint64_t reclaimable = 0;
      for (uint32_t i = 0; i < n; ++i)
      {
         free   += (map[i].flags & 16) != 0;
         active += (map[i].flags & 4) != 0;
         if (!(map[i].flags & 16))
            reclaimable += map[i].freed;
      }
      return free == full.segments_free && active == full.segments_active &&
             reclaimable == full.reclaimable_bytes;
   }));
   CHECK(db->health_segments(map.data(), 1) == 1);
   CHECK(db->health_segments(map.data(), 0) == 0);

   // Removing half of the values frees their bytes where they lie: reclaimable grows
   // (by less than the compactor's threshold for one segment, so nothing is moved).
   {
      auto tx = ws->start_transaction(0);
      for (unsigned i = 0; i < keys; i += 2)
         REQUIRE(tx.remove(key(i)) == 0);
      tx.commit();
   }
   REQUIRE(db->wait_for_compactor());
   REQUIRE(eventually([&] {
      return db->health().reclaimable_bytes >=
             full.reclaimable_bytes + uint64_t(keys / 2) * value.size();
   }));
   const auto after = db->health();
   CHECK(after.bytes_written > full.bytes_written);
   CHECK(after.operations[size_t(op::txn_remove)] == keys / 2);

   stop.store(true);
   sampler.join();
   CHECK(monotone.load());
   CHECK(samples.load() > 0);
}

TEST_CASE("health: a held read lock shows as the oldest reader's lag", "[health]")
{
   temp_dir       dir("reader_lag");
   engine::config cfg;
   cfg.compact_pinned_unused_threshold_mb   = 1;
   cfg.compact_unpinned_unused_threshold_mb = 1;
   auto db = engine::database::open(dir.path, sal::open_mode::create_or_open, cfg);
   auto ws = db->start_write_session();

   const std::string value(4096, 'v');
   constexpr unsigned keys = 32000;  // 125 MiB: several segments
   for (unsigned i = 0; i < keys;)
   {
      auto tx = ws->start_transaction(0);
      for (unsigned end = i + 400; i < end; ++i)
         tx.upsert(key(i), value);
      tx.commit();
   }
   CHECK(db->health().oldest_reader_lag == 0);

   // A reader that holds its read lock: what the compactor empties from here on waits
   // in the recycle queue behind the position the reader locked.
   auto reader = db->underlying_allocator().create_session();
   {
      auto lock = reader->lock();
      CHECK(db->health().oldest_reader_lag == 0);  // locked at the queue's end
      for (unsigned i = 0; i < keys;)
      {
         auto tx = ws->start_transaction(0);
         for (unsigned end = i + 400; i < end; ++i)
            tx.remove(key(i));
         tx.commit();
      }
      sal::store_health held;
      REQUIRE(eventually([&] {
         held = db->health();
         return held.oldest_reader_lag >= 2;
      }));
      // what waits behind the reader is still in the queue
      CHECK(held.recycled_queue_depth >= held.oldest_reader_lag);
      CHECK(held.segments_pending >= held.oldest_reader_lag);
      CHECK(held.compactor_running);
      CHECK(held.compactor_heartbeat_age_ms < 10'000);
      CHECK(held.compactor_last_alive_ms > 0);
   }
   // Released: no reader is behind, and the provider takes the queue.
   REQUIRE(eventually([&] {
      const auto h = db->health();
      return h.oldest_reader_lag == 0 && h.recycled_queue_depth == 0 && h.segments_pending == 0;
   }));
   CHECK(db->health().segments_free >= 2);
}

TEST_CASE("health: reads no segment", "[health]")
{
   temp_dir dir("passive");
   auto     db = engine::database::open(dir.path);
   {
      auto ws = db->start_write_session();
      auto tx = ws->start_transaction(0);
      for (unsigned i = 0; i < 2000; ++i)
         tx.upsert(key(i), std::string(2000, 'p'));
      tx.commit();
   }
   REQUIRE(db->wait_for_compactor());
   auto& alloc = db->underlying_allocator();
   alloc.stop_background_threads();  // they do read segments

   const auto before = db->health();
   std::vector<sal::segment_health> map_before(before.segment_count), map(before.segment_count);
   REQUIRE(db->health_segments(map_before.data(), before.segment_count) == before.segment_count);

   // The whole segment file, data and footers, made inaccessible: any read of it by
   // health() or health_segments() would end the test with a fault.
   const auto [base, bytes] = alloc.testing_segment_mapping();
   REQUIRE(bytes == before.store_bytes);
   REQUIRE(::mprotect(base, bytes, PROT_NONE) == 0);
   const auto     during = db->health();
   const uint32_t n      = db->health_segments(map.data(), before.segment_count);
   REQUIRE(::mprotect(base, bytes, PROT_READ | PROT_WRITE) == 0);

   CHECK(n == before.segment_count);
   CHECK(during.segment_count == before.segment_count);
   CHECK(during.store_bytes == before.store_bytes);
   CHECK(during.segments_free == before.segments_free);
   CHECK(during.segments_active == before.segments_active);
   CHECK(during.segments_read_only == before.segments_read_only);
   CHECK(during.reclaimable_bytes == before.reclaimable_bytes);
   CHECK(during.bytes_written == before.bytes_written);
   CHECK(during.operations == before.operations);
   CHECK(!during.compactor_running);  // stopped above
   for (uint32_t i = 0; i < n; ++i)
   {
      CHECK(map[i].flags == map_before[i].flags);
      CHECK(map[i].freed == map_before[i].freed);
      CHECK(map[i].vage == map_before[i].vage);
   }
   alloc.start_background_threads();
}

TEST_CASE("health: how the previous owner left the store", "[health]")
{
   temp_dir dir("prior_shutdown");
   auto     write = [&] {
      auto db = engine::database::open(dir.path);
      auto ws = db->start_write_session();
      auto tx = ws->start_transaction(0);
      tx.upsert("k", "v");
      tx.commit();
      return db;
   };
   {
      auto db = write();
      CHECK(db->health().prior_shutdown == sal::health_prior_shutdown::clean);  // new
   }
   {
      auto db = engine::database::open(dir.path);
      CHECK(db->health().prior_shutdown == sal::health_prior_shutdown::clean);  // closed
      // constant for the run: the record says "open" now, health() does not read it
      CHECK(!engine::database::closed_cleanly(dir.path));
      CHECK(db->health().prior_shutdown == sal::health_prior_shutdown::clean);
   }
   const pid_t child = ::fork();
   REQUIRE(child >= 0);
   if (child == 0)
   {
      auto db = write();  // never closed
      ::_exit(0);
   }
   int status = 0;
   REQUIRE(::waitpid(child, &status, 0) == child);
   REQUIRE((WIFEXITED(status) && WEXITSTATUS(status) == 0));
   {
      auto db = engine::database::open(dir.path);
      CHECK(db->prior_shutdown() == sal::shutdown_state::process_stopped);
      CHECK(db->health().prior_shutdown == sal::health_prior_shutdown::process_stopped);
      CHECK(db->health().operations == ops_t{});  // the counts start again at every open
   }
   {
      auto db = engine::database::open(dir.path);
      CHECK(db->health().prior_shutdown == sal::health_prior_shutdown::clean);
   }
}

// gofractally/psitri#52: the settings and figures a node reads and sets through the
// database. (What they do to the compactor and the provider is tested in
// libraries/sal/test/compaction_settings_tests.cpp.)
TEST_CASE("health: compaction thresholds set through the database, and the figures beside them",
          "[health][settings]")
{
   temp_dir dir("settings");
   {
      auto db = engine::database::open(dir.path);
      // the defaults, and the figures a node reports instead of mirroring constants
      CHECK(db->compact_thresholds().unpinned_mb == 16);
      CHECK(db->compact_thresholds().pinned_mb == 4);
      auto h = db->health();
      CHECK(h.segment_bytes == sal::segment_size);
      CHECK(h.compact_unpinned_threshold_bytes == 16u << 20);
      CHECK(h.compact_pinned_threshold_bytes == 4u << 20);
      CHECK(h.address_space_asked_bytes >= h.store_bytes);
      CHECK(h.address_space_granted_bytes == h.address_space_asked_bytes);  // nothing refused
      CHECK(h.address_space_asked_bytes == db->usage().address_space_bytes);
      CHECK(h.compactor_bytes_copied == 0);
      CHECK(h.syncs == 0);
      CHECK(h.sync_padding_bytes == 0);
      // one prepared segment while no session has written
      CHECK(eventually([&] { return db->health().segments_queued == 1; }));

      // set from another thread while the compactor runs
      std::thread([&] { db->set_compact_thresholds(8, 2); }).join();
      CHECK(db->compact_thresholds().unpinned_mb == 8);
      CHECK(db->compact_thresholds().pinned_mb == 2);
      h = db->health();
      CHECK(h.compact_unpinned_threshold_bytes == 8u << 20);
      CHECK(h.compact_pinned_threshold_bytes == 2u << 20);
      CHECK_THROWS_AS(db->set_compact_thresholds(33, 2), std::invalid_argument);
      CHECK(db->compact_thresholds().unpinned_mb == 8);
      db->set_compact_thresholds(32, 0);
      CHECK(db->health().compact_unpinned_threshold_bytes == sal::segment_size - 64);
      CHECK(db->health().compact_pinned_threshold_bytes == 0);

      // the read cache's settings, likewise from another thread
      const auto cache_was = db->read_cache_settings();
      std::thread([&] { db->set_read_cache_settings({!cache_was.enabled, 600, 64}); }).join();
      CHECK(db->read_cache_settings() ==
            sal::allocator::read_cache_settings{!cache_was.enabled, 600, 64});
      CHECK_THROWS_AS(db->set_read_cache_settings({true, 0, 64}), std::invalid_argument);
      CHECK(db->read_cache_settings().window_sec == 600);
      db->set_read_cache_settings(cache_was);
      CHECK(db->read_cache_settings() == cache_was);

      // every commit that has something new syncs once
      auto ws = db->start_write_session();
      for (unsigned i = 0; i < 5; ++i)
      {
         auto tx = ws->start_transaction(0);
         tx.upsert(key(i), "v");
         tx.commit();
      }
      h = db->health();
      CHECK(h.syncs >= 5);
      CHECK(h.sync_padding_bytes > 0);
      CHECK(h.sync_padding_bytes <=
            h.syncs * (sal::system_config::os_page_size() - 64));
   }
   {
      // a reopen: the thresholds are its configuration's, the totals start again
      auto db = engine::database::open(dir.path);
      CHECK(db->compact_thresholds().unpinned_mb == 16);
      CHECK(db->compact_thresholds().pinned_mb == 4);
      CHECK(db->health().syncs == 0);
      CHECK(db->health().sync_padding_bytes == 0);
      CHECK(db->health().compactor_bytes_copied == 0);
   }
}
