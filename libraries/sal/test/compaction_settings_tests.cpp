// gofractally/psitri#52: the compaction thresholds as a run-time setting, the one
// function that decides whether a segment qualifies (sal::qualifies), prepared
// segments that follow the active write sessions, and the health figures added with
// them (segment size, thresholds, address space asked and granted, bytes the
// compactor copied, syncs and their padding).
//
// The Rust port has the same cases: rust/sal/tests/compaction_settings.rs.
#include <catch2/catch_test_macros.hpp>
#include <algorithm>
#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <map>
#include <thread>
#include <vector>

#include <unistd.h>

#include <sal/allocator_impl.hpp>
#include <sal/allocator_session_impl.hpp>
#include <sal/smart_ptr_impl.hpp>

namespace fs = std::filesystem;

namespace
{
   using meta = sal::mapped_memory::segment_meta;
   constexpr uint64_t MiB = 1024 * 1024;

   struct cs_node : sal::alloc_header
   {
      static constexpr sal::header_type type_id = sal::header_type::start_user_type;
      cs_node(uint32_t size, sal::ptr_address_seq seq) noexcept
          : sal::alloc_header(size, type_id, seq)
      {
      }
   };

   // A store of this test, under the temp directory: named by the case and by this
   // process, as the Rust twin names its own. (By the case alone, two runs of these
   // tests at once on one machine removed each other's store: gofractally/psitri#67.)
   struct temp_store
   {
      fs::path path;
      explicit temp_store(const char* name)
          : path(fs::temp_directory_path() / (std::string("sal_compaction_settings_") + name +
                                              "_" + std::to_string(::getpid())))
      {
         fs::remove_all(path);
         fs::create_directories(path);
      }
      ~temp_store() { fs::remove_all(path); }
   };

   template <class F>
   bool eventually(F&& done, std::chrono::seconds limit = std::chrono::seconds(60))
   {
      const auto end = std::chrono::steady_clock::now() + limit;
      while (!done())
      {
         if (std::chrono::steady_clock::now() > end)
            return false;
         std::this_thread::sleep_for(std::chrono::milliseconds(2));
      }
      return true;
   }
   // `value()` is `want` now and still is a little later (the provider and the
   // compactor pass about once a millisecond).
   template <class F>
   bool settles_at(F&& value, uint64_t want)
   {
      if (!eventually([&] { return uint64_t(value()) == want; }, std::chrono::seconds(20)))
         return false;
      std::this_thread::sleep_for(std::chrono::milliseconds(40));
      return uint64_t(value()) == want;
   }

   // Nothing is pinned (no pinned cache), nothing is promoted: every segment is an
   // unpinned one and only the threshold passes of the compactor move anything.
   sal::runtime_config config(uint8_t unpinned_mb, uint8_t pinned_mb)
   {
      sal::runtime_config cfg;
      cfg.max_pinned_cache_size_mb             = 0;
      cfg.enable_read_cache                    = false;
      cfg.compact_unpinned_unused_threshold_mb = unpinned_mb;
      cfg.compact_pinned_unused_threshold_mb   = pinned_mb;
      return cfg;
   }

   std::vector<sal::segment_health> segments(const sal::allocator& a)
   {
      std::vector<sal::segment_health> out(a.health().segment_count);
      out.resize(a.health_segments(out.data(), uint32_t(out.size())));
      return out;
   }

   // Where an object lies. Under the session's read lock: the compactor recycles
   // segments, and what is read here is in one of them.
   uint32_t segment_of(sal::allocator& a, sal::allocator_session& ses, sal::ptr_address adr)
   {
      auto lock = ses.lock();
      return *a.resolve(adr).second.segment();
   }
   // The allocation position right behind the object, and the object's size.
   std::pair<uint32_t, uint32_t> end_of(sal::allocator& a, sal::allocator_session& ses,
                                        sal::ptr_address adr)
   {
      auto lock             = ses.lock();
      const auto [obj, loc] = a.resolve(adr);
      return {uint32_t(loc.segment_offset()) + obj->size(), obj->size()};
   }

   // Objects of 64 KiB, by the segment they were written to.
   constexpr uint32_t object_bytes = 64 * 1024;
   struct filled
   {
      std::map<uint32_t, std::vector<sal::ptr_address>> by_segment;
      uint32_t                                          active = ~0u;  // the writer's own
   };
   // Fills `whole` segments and starts one more (which stays the session's active one).
   // With a `pause`, it is made behind the first object of each segment: a segment's
   // virtual age is the average of the times its objects were allocated at, in
   // milliseconds, so a pause of a few of them gives each segment an age above the
   // one filled before it.
   filled fill(sal::allocator& a, sal::allocator_session& ses, uint32_t whole,
               std::chrono::milliseconds pause = std::chrono::milliseconds(0))
   {
      filled   out;
      uint32_t last = ~0u;
      for (;;)
      {
         const sal::ptr_address adr = ses.alloc<cs_node>(object_bytes, sal::alloc_hint{});
         const uint32_t         seg = segment_of(a, ses, adr);
         out.by_segment[seg].push_back(adr);
         if (seg != last && out.by_segment.size() == whole + 1)
         {
            out.active = seg;
            break;
         }
         if (seg != last && pause.count() != 0)
            std::this_thread::sleep_for(pause);
         last = seg;
      }
      ses.sync(sal::sync_type::none);
      return out;
   }
   // Releases objects of `seg` until its freed count is the largest it can be below
   // `below` bytes; with `one_more`, one object further (at or over `below`).
   uint32_t free_to_just_under(sal::allocator& a, sal::allocator_session& ses, filled& f,
                               uint32_t seg, uint64_t below, bool one_more)
   {
      const uint64_t base = segments(a)[seg].freed;
      REQUIRE(base < below);
      uint64_t count = (below - 1 - base) / object_bytes + (one_more ? 1 : 0);
      auto&    objs  = f.by_segment[seg];
      REQUIRE(count < objs.size());
      for (uint64_t i = 0; i < count; ++i)
      {
         ses.release(objs.back());
         objs.pop_back();
      }
      const uint64_t want = base + count * object_bytes;
      REQUIRE(eventually([&] { return segments(a)[seg].freed == want; }));
      return uint32_t(want);
   }
   // Every object still alive of `seg` is where it was written / is somewhere else.
   bool none_moved(sal::allocator& a, sal::allocator_session& ses, const filled& f, uint32_t seg)
   {
      for (auto adr : f.by_segment.at(seg))
         if (segment_of(a, ses, adr) != seg)
            return false;
      return true;
   }
   bool all_moved(sal::allocator& a, sal::allocator_session& ses, const filled& f, uint32_t seg)
   {
      for (auto adr : f.by_segment.at(seg))
         if (segment_of(a, ses, adr) == seg)
            return false;
      return true;
   }
   uint32_t count_qualifying(const sal::allocator& a)
   {
      const auto     t   = a.compact_thresholds_now();
      const uint64_t now = *sal::get_current_time_msec();
      uint32_t       n   = 0;
      const auto     s   = segments(a);
      for (uint32_t i = 0; i < s.size(); ++i)
         n += sal::qualifies(sal::segment_number(i), s[i].freed, s[i].flags, now, t);
      return n;
   }
   // The unpinned threshold pass's lists over the segments as they are, as the pass
   // makes them: scanned by number, of the segments that qualify the 8 youngest (by
   // virtual age; of two of one age the one scanned first) and the 8 deadest (by freed
   // space; of two equally dead the one scanned first).
   struct scan
   {
      uint64_t              entered = 0;  // freed space of every segment that was in the list
                                          // of the youngest at some point of the scan (what
                                          // the gate summed before psitri#66)
      std::vector<uint32_t> youngest;     // the youngest, by number
      uint64_t              youngest_hold = 0;  // ... and the freed space they hold
      std::vector<uint32_t> deadest;      // the deadest, the deadest first
      uint64_t              deadest_hold = 0;
   };
   scan threshold_scan(const sal::allocator& a)
   {
      constexpr size_t N = 8;
      struct entry
      {
         uint32_t seg;
         uint64_t key;  // age, or freed space
         uint64_t freed;
      };
      const auto         t   = a.compact_thresholds_now().for_threshold_pass();
      const uint64_t     now = *sal::get_current_time_msec();
      const auto         s   = segments(a);
      std::vector<entry> youngest, deadest;
      scan               out;
      // (true when the entry went in)
      auto keep_largest = [](std::vector<entry>& list, entry e) {
         if (list.size() == N and not(e.key > list.back().key))
            return false;
         auto at = std::find_if(list.begin(), list.end(),
                                [&](const entry& have) { return have.key < e.key; });
         list.insert(at, e);
         if (list.size() > N)
            list.pop_back();
         return true;
      };
      for (uint32_t i = 0; i < s.size(); ++i)
      {
         if ((s[i].flags & meta::pinned) or
             not sal::qualifies(sal::segment_number(i), s[i].freed, s[i].flags, now, t))
            continue;
         if (keep_largest(youngest, entry{i, s[i].vage, s[i].freed}))
            out.entered += s[i].freed;
         keep_largest(deadest, entry{i, s[i].freed, s[i].freed});
      }
      for (const auto& e : youngest)
      {
         out.youngest_hold += e.freed;
         out.youngest.push_back(e.seg);
      }
      std::sort(out.youngest.begin(), out.youngest.end());
      for (const auto& e : deadest)
      {
         out.deadest_hold += e.freed;
         out.deadest.push_back(e.seg);
      }
      return out;
   }
   // Ten segments filled one after the other, each younger than the one before: the two
   // oldest and the eight youngest (the pass's n for segments that are not pinned), by
   // number.
   struct ten
   {
      filled                f;
      std::vector<uint32_t> old, young;
   };
   ten two_old_and_eight_young(sal::allocator& a, sal::allocator_session& ses)
   {
      ten out;
      out.f = fill(a, ses, 10, std::chrono::milliseconds(4));
      std::vector<uint32_t> whole;
      for (auto& [seg, objs] : out.f.by_segment)
         if (seg != out.f.active)
         {
            (out.old.size() < 2 ? out.old : out.young).push_back(seg);
            whole.push_back(seg);
         }
      REQUIRE(out.young.size() == 8);
      // filled in the order of their numbers, each younger than the one before
      REQUIRE(eventually([&] {
         const auto s = segments(a);
         for (auto seg : whole)
            if ((s[seg].flags & ~uint32_t(meta::pinned)) != meta::read_only)
               return false;
         return true;
      }));
      for (size_t i = 1; i < whole.size(); ++i)
         REQUIRE(segments(a)[whole[i - 1]].vage < segments(a)[whole[i]].vage);
      return out;
   }
}  // namespace

// The same table as rust/sal/src/compactor.rs (`qualifies_cases`).
TEST_CASE("qualifies: the cases", "[sal][compaction][settings]")
{
   const sal::compact_thresholds t{16 * MiB, 4 * MiB};
   const uint32_t                seg_bytes = uint32_t(sal::segment_size);
   struct row
   {
      uint32_t freed;
      uint32_t flags;
      bool     expect;
   };
   const row table[] = {
       // read-only, not pinned: the unpinned threshold
       {uint32_t(16 * MiB), meta::read_only, true},      // exactly at the threshold
       {uint32_t(16 * MiB) - 1, meta::read_only, false},  // one byte under
       {uint32_t(16 * MiB) + 1, meta::read_only, true},
       {uint32_t(4 * MiB), meta::read_only, false},  // the pinned threshold is not its
       {0, meta::read_only, false},
       {seg_bytes, meta::read_only, true},
       // read-only and pinned: the pinned threshold
       {uint32_t(4 * MiB), meta::read_only | meta::pinned, true},
       {uint32_t(4 * MiB) - 1, meta::read_only | meta::pinned, false},
       {uint32_t(16 * MiB), meta::read_only | meta::pinned, true},
       // states that are not the compactor's, however much is freed
       {seg_bytes, meta::active, false},
       {seg_bytes, meta::active | meta::pinned, false},
       {seg_bytes, meta::read_only | meta::pending, false},  // compacted, waiting for readers
       {seg_bytes, meta::read_only | meta::pending | meta::pinned, false},
       {seg_bytes, meta::free, false},
       {seg_bytes, meta::queued, false},
       {seg_bytes, meta::queued | meta::pinned, false},
       {seg_bytes, meta::read_only | meta::active, false},
       {seg_bytes, 0, false},  // never used
       {seg_bytes, meta::pinned, false},
   };
   for (const auto& r : table)
   {
      INFO("freed " << r.freed << " flags " << r.flags);
      CHECK(sal::qualifies(sal::segment_number(7), r.freed, r.flags, 1234, t) == r.expect);
      // neither the segment's number nor the time decides today
      CHECK(sal::qualifies(sal::segment_number(0), r.freed, r.flags, 0, t) == r.expect);
   }
   // a threshold of 0: everything the compactor may take
   const sal::compact_thresholds zero{0, 0};
   CHECK(sal::qualifies(sal::segment_number(1), 0, meta::read_only, 0, zero));
   CHECK(sal::qualifies(sal::segment_number(1), 0, meta::read_only | meta::pinned, 0, zero));
   CHECK(!sal::qualifies(sal::segment_number(1), 0, meta::active, 0, zero));
   // the largest threshold: only a segment with nothing live (all but its footer freed)
   const uint64_t                whole = sal::compact_threshold_bytes(sal::max_compact_threshold_mb);
   const sal::compact_thresholds most{whole, whole};
   CHECK(whole == sal::segment_size - 64);
   CHECK(sal::qualifies(sal::segment_number(1), uint32_t(whole), meta::read_only, 0, most));
   CHECK(!sal::qualifies(sal::segment_number(1), uint32_t(whole) - 128, meta::read_only, 0, most));
   CHECK(sal::qualifies(sal::segment_number(1), uint32_t(whole), meta::read_only | meta::pinned,
                        0, most));
   // A store that cannot grow: from 64 KiB of freed space on, whatever the kind; the
   // state word decides as before.
   const sal::compact_thresholds full{16 * MiB, 4 * MiB, sal::deadest_min_freed_bytes};
   CHECK(sal::deadest_min_freed_bytes == 64 * 1024);
   CHECK(sal::qualifies(sal::segment_number(1), 64 * 1024, meta::read_only, 0, full));
   CHECK(!sal::qualifies(sal::segment_number(1), 64 * 1024 - 1, meta::read_only, 0, full));
   CHECK(sal::qualifies(sal::segment_number(1), 64 * 1024, meta::read_only | meta::pinned, 0, full));
   CHECK(!sal::qualifies(sal::segment_number(1), seg_bytes, meta::active, 0, full));
   CHECK(!sal::qualifies(sal::segment_number(1), seg_bytes, meta::read_only | meta::pending, 0, full));
   CHECK(!sal::qualifies(sal::segment_number(1), 64 * 1024, meta::read_only, 0, t));  // can grow
   // what each pass goes by
   CHECK(full.for_threshold_pass() == t);
   const auto deadest = sal::compact_thresholds::for_deadest_pass();
   CHECK(sal::qualifies(sal::segment_number(1), 64 * 1024, meta::read_only, 0, deadest));
   CHECK(!sal::qualifies(sal::segment_number(1), 64 * 1024 - 1, meta::read_only, 0, deadest));
   CHECK(!sal::qualifies(sal::segment_number(1), seg_bytes, meta::queued, 0, deadest));
   // MiB to bytes
   CHECK(sal::compact_threshold_bytes(0) == 0);
   CHECK(sal::compact_threshold_bytes(16) == 16 * MiB);
   CHECK(sal::compact_threshold_bytes(31) == 31 * MiB);
   CHECK(sal::max_compact_threshold_mb == sal::segment_size / MiB);
   // above the range (only a configuration given at open can hold it): never reached
   CHECK(sal::compact_threshold_bytes(255) == 255 * MiB);
}

TEST_CASE("compaction thresholds: defaults, range and what health reports",
          "[sal][compaction][settings]")
{
   temp_store dir("range");
   {
      sal::allocator a(dir.path, sal::runtime_config{});
      // the defaults are what they were
      CHECK(a.get_compact_thresholds().unpinned_mb == 16);
      CHECK(a.get_compact_thresholds().pinned_mb == 4);
      auto h = a.health();
      CHECK(h.segment_bytes == sal::segment_size);
      CHECK(h.compact_unpinned_threshold_bytes == 16 * MiB);
      CHECK(h.compact_pinned_threshold_bytes == 4 * MiB);

      // out of range: refused, nothing changed (neither value)
      CHECK_THROWS_AS(a.set_compact_thresholds(sal::max_compact_threshold_mb + 1, 2),
                      std::invalid_argument);
      CHECK_THROWS_AS(a.set_compact_thresholds(2, sal::max_compact_threshold_mb + 1),
                      std::invalid_argument);
      CHECK_THROWS_AS(a.set_compact_thresholds(~0u, ~0u), std::invalid_argument);
      CHECK_THROWS_AS(a.set_compact_thresholds(256, 0), std::invalid_argument);  // (not 0 mod 256)
      CHECK(a.get_compact_thresholds().unpinned_mb == 16);
      CHECK(a.get_compact_thresholds().pinned_mb == 4);

      // the ends of the range
      a.set_compact_thresholds(0, sal::max_compact_threshold_mb);
      CHECK(a.get_compact_thresholds().unpinned_mb == 0);
      CHECK(a.get_compact_thresholds().pinned_mb == 32);
      h = a.health();
      CHECK(h.compact_unpinned_threshold_bytes == 0);
      CHECK(h.compact_pinned_threshold_bytes == sal::segment_size - 64);
      CHECK(a.get_runtime_config().compact_unpinned_unused_threshold_mb == 0);
      CHECK(a.get_runtime_config().compact_pinned_unused_threshold_mb == 32);

      a.set_compact_thresholds(9, 3);
      h = a.health();
      CHECK(h.compact_unpinned_threshold_bytes == 9 * MiB);
      CHECK(h.compact_pinned_threshold_bytes == 3 * MiB);

      // set_runtime_config with a configuration taken before (here: the one of the
      // open, thresholds 16 and 4) changes the rest and leaves the thresholds
      sal::runtime_config stale;
      stale.read_cache_window_sec = 1234;
      a.set_runtime_config(stale);
      CHECK(a.get_runtime_config().read_cache_window_sec == 1234);
      CHECK(a.get_compact_thresholds().unpinned_mb == 9);
      CHECK(a.get_compact_thresholds().pinned_mb == 3);
      CHECK(a.get_runtime_config().compact_unpinned_unused_threshold_mb == 9);
      // nor does it take a value out of range with it
      stale.compact_unpinned_unused_threshold_mb = 200;
      a.set_runtime_config(stale);
      CHECK(a.health().compact_unpinned_threshold_bytes == 9 * MiB);
   }
   {
      // the setting is the opener's: a reopen has what its configuration says
      sal::allocator a(dir.path, sal::runtime_config{});
      CHECK(a.get_compact_thresholds().unpinned_mb == 16);
      CHECK(a.get_compact_thresholds().pinned_mb == 4);
   }
}

TEST_CASE("compaction thresholds set at run time decide what the compactor takes",
          "[sal][compaction][settings]")
{
   temp_store dir("thresholds");
   // Opened at the largest threshold: nothing is taken unless it is wholly freed.
   sal::allocator a(dir.path, config(32, 32), false);
   a.register_type_ops<cs_node>();
   a.start_background_threads();
   auto ses = a.create_session();

   constexpr uint32_t under_count = 5, over_count = 5;
   auto               f           = fill(a, *ses, under_count + over_count);
   std::vector<uint32_t> under, over;
   for (auto& [seg, objs] : f.by_segment)
      if (seg != f.active)
         (under.size() < under_count ? under : over).push_back(seg);
   REQUIRE(over.size() == over_count);
   for (auto seg : under)
      REQUIRE((segments(a)[seg].flags & ~uint32_t(meta::pinned)) == meta::read_only);

   // Freed to just under 8 MiB (under) and to just over it (over): one object apart.
   const uint64_t                 T = 8 * MiB;
   std::map<uint32_t, uint32_t>   freed;
   for (auto seg : under)
   {
      freed[seg] = free_to_just_under(a, *ses, f, seg, T, false);
      CHECK(freed[seg] < T);
      CHECK(freed[seg] + object_bytes >= T);
   }
   for (auto seg : over)
   {
      freed[seg] = free_to_just_under(a, *ses, f, seg, T, true);
      CHECK(freed[seg] >= T);
      CHECK(freed[seg] < T + object_bytes);
   }
   ses->sync(sal::sync_type::none);

   // At 32 the running compactor takes none of them, pass after pass.
   std::this_thread::sleep_for(std::chrono::milliseconds(150));
   CHECK(a.health().segments_compactable == 0);
   CHECK(a.health().compactor_bytes_copied == 0);
   for (auto seg : f.by_segment)
      CHECK(none_moved(a, *ses, f, seg.first));

   // What health counts as compactable is what qualifies for the pass: with the compactor
   // stopped, at each threshold, the count is the one sal::qualifies gives for the
   // segments as they are, and at 8 MiB it is the segments freed to just over it.
   a.stop_compactor_thread();
   for (uint32_t mb : {0u, 1u, 7u, 8u, 9u, 16u, 31u, 32u})
   {
      a.set_compact_thresholds(mb, mb);
      INFO("threshold " << mb << " MiB");
      CHECK(a.health().segments_compactable == count_qualifying(a));
      if (mb == 0)
         CHECK(a.health().segments_compactable == a.health().segments_read_only);
      if (mb == 7)
         CHECK(a.health().segments_compactable == under_count + over_count);
      if (mb == 8)
         CHECK(a.health().segments_compactable == over_count);
      if (mb >= 9)
         CHECK(a.health().segments_compactable == 0);
   }
   a.set_compact_thresholds(8, 8);
   const uint64_t written_before = a.health().bytes_written;
   uint64_t       live_in_over   = 0;
   for (auto seg : over)
      live_in_over += f.by_segment[seg].size() * uint64_t(object_bytes);
   a.start_background_threads();  // (restarts them all)

   // 8 MiB: the segments just over it are compacted, those just under are not.
   REQUIRE(eventually([&] {
      for (auto seg : over)
         if (!all_moved(a, *ses, f, seg))
            return false;
      return true;
   }));
   std::this_thread::sleep_for(std::chrono::milliseconds(100));
   for (auto seg : under)
   {
      INFO("segment " << seg);
      CHECK(none_moved(a, *ses, f, seg));
      CHECK(segments(a)[seg].freed == freed[seg]);
      CHECK((segments(a)[seg].flags & ~uint32_t(meta::pinned)) == meta::read_only);
   }
   CHECK(none_moved(a, *ses, f, f.active));
   // what the compactor copied is what was live in the segments it took
   CHECK(a.health().compactor_bytes_copied == live_in_over);
   // ... and the store's bytes written count the compactor's writes too (its session
   // is one of the 64 summed; the writer wrote nothing meanwhile)
   CHECK(a.health().bytes_written - written_before >= live_in_over);
   std::printf("[settings] compactor copied %llu bytes; bytes_written rose by %llu\n",
               (unsigned long long)a.health().compactor_bytes_copied,
               (unsigned long long)(a.health().bytes_written - written_before));
   // the compactor holds a segment it copies into and is not an active write session
   CHECK(a.active_write_sessions() == 1);
   CHECK(a.health().segments_active >= 2);

   // Lowered while the compactor runs: in force at its next pass.
   a.set_compact_thresholds(7, 7);
   CHECK(eventually([&] {
      for (auto seg : under)
         if (!all_moved(a, *ses, f, seg))
            return false;
      return true;
   }));
   CHECK(none_moved(a, *ses, f, f.active));
   uint64_t live_in_under = 0;
   for (auto seg : under)
      live_in_under += f.by_segment[seg].size() * uint64_t(object_bytes);
   CHECK(a.health().compactor_bytes_copied == live_in_over + live_in_under);

   for (auto& [seg, objs] : f.by_segment)
      for (auto adr : objs)
         ses->release(adr);
}

TEST_CASE("the largest threshold takes only a segment that is wholly freed",
          "[sal][compaction][settings]")
{
   temp_store     dir("whole");
   sal::allocator a(dir.path, config(32, 32), false);
   a.register_type_ops<cs_node>();
   a.start_background_threads();
   a.stop_compactor_thread();
   auto ses = a.create_session();

   auto                  f = fill(a, *ses, 4);
   std::vector<uint32_t> segs;
   for (auto& [seg, objs] : f.by_segment)
      if (seg != f.active)
         segs.push_back(seg);
   REQUIRE(segs.size() == 4);
   // two wholly freed, one with a single object left, one untouched
   for (uint32_t i = 0; i < 3; ++i)
   {
      auto& objs = f.by_segment[segs[i]];
      while (objs.size() > (i == 2 ? 1u : 0u))
      {
         ses->release(objs.back());
         objs.pop_back();
      }
   }
   const uint64_t whole = sal::segment_size - 64;
   REQUIRE(eventually([&] {
      const auto s = segments(a);
      return s[segs[0]].freed == whole && s[segs[1]].freed == whole &&
             s[segs[2]].freed == whole - object_bytes;
   }));
   CHECK(a.health().compact_unpinned_threshold_bytes == whole);
   CHECK(a.health().segments_compactable == 2);
   CHECK(count_qualifying(a) == 2);

   a.start_background_threads();
   // the two with nothing live come back (their state is no longer read-only alone)
   CHECK(eventually([&] {
      const auto s = segments(a);
      return (s[segs[0]].flags & ~uint32_t(meta::pinned)) != meta::read_only &&
             (s[segs[1]].flags & ~uint32_t(meta::pinned)) != meta::read_only;
   }));
   std::this_thread::sleep_for(std::chrono::milliseconds(100));
   // one object alive keeps a segment, at the largest threshold
   CHECK(none_moved(a, *ses, f, segs[2]));
   CHECK(none_moved(a, *ses, f, segs[3]));
   CHECK((segments(a)[segs[2]].flags & ~uint32_t(meta::pinned)) == meta::read_only);
   CHECK(a.health().compactor_bytes_copied == 0);  // nothing was live in what it took

   // 0: every segment the compactor may take qualifies
   a.stop_compactor_thread();
   a.set_compact_thresholds(0, 0);
   CHECK(a.health().segments_compactable == a.health().segments_read_only);
   CHECK(a.health().segments_compactable >= 2);

   for (auto& [seg, objs] : f.by_segment)
      for (auto adr : objs)
         ses->release(adr);
}

// gofractally/psitri#67: one segment with nothing live in it passes the gate of a pass
// by itself. It holds what a segment gives back, which is the segment less its footer
// and not the segment size: compared with the segment size it waited until a second
// segment of its kind qualified.
TEST_CASE("a wholly freed segment comes back though no other segment qualifies",
          "[sal][compaction][settings]")
{
   STATIC_REQUIRE(sal::gives_a_segment_back == sal::wholly_freed_bytes);
   STATIC_REQUIRE(sal::gives_a_segment_back == sal::segment_size - 64);
   temp_store     dir("whole_alone");
   sal::allocator a(dir.path, config(32, 32), false);
   a.register_type_ops<cs_node>();
   a.start_background_threads();
   a.stop_compactor_thread();
   auto ses = a.create_session();

   auto                  f = fill(a, *ses, 3);
   std::vector<uint32_t> segs;
   for (auto& [seg, objs] : f.by_segment)
      if (seg != f.active)
         segs.push_back(seg);
   REQUIRE(segs.size() == 3);
   // one wholly freed, one with a single object left, one untouched
   for (uint32_t i = 0; i < 2; ++i)
   {
      auto& objs = f.by_segment[segs[i]];
      while (objs.size() > i)
      {
         ses->release(objs.back());
         objs.pop_back();
      }
   }
   ses->sync(sal::sync_type::none);
   REQUIRE(eventually([&] {
      const auto s = segments(a);
      return s[segs[0]].freed == sal::wholly_freed_bytes &&
             s[segs[1]].freed == sal::wholly_freed_bytes - object_bytes;
   }));
   CHECK(a.health().segments_compactable == 1);
   CHECK(count_qualifying(a) == 1);

   a.start_background_threads();
   // it comes back (its state is no longer read-only alone)
   CHECK(eventually([&] {
      return (segments(a)[segs[0]].flags & ~uint32_t(meta::pinned)) != meta::read_only;
   }));
   // and all the way: recycled (free, or handed out again), not left waiting
   CHECK(eventually([&] {
      return (segments(a)[segs[0]].flags & (meta::read_only | meta::pending)) == 0;
   }));
   a.stop_compactor_thread();
   CHECK(none_moved(a, *ses, f, segs[1]));
   CHECK(none_moved(a, *ses, f, segs[2]));
   CHECK(a.health().compactor_bytes_copied == 0);  // nothing was live in it

   for (auto& [seg, objs] : f.by_segment)
      for (auto adr : objs)
         ses->release(adr);
}

// The same on a store that cannot grow, for the pass that takes the deadest segments
// whatever the thresholds are: its gate is the same one. The thresholds are above
// their range here (33 MiB, which a configuration given at open can hold): by them
// nothing qualifies, so the threshold passes, which would take the segment first, take
// nothing.
TEST_CASE("on a store that cannot grow a wholly freed segment comes back by itself",
          "[sal][compaction][settings][full]")
{
   temp_store     dir("whole_alone_full");
   sal::allocator a(dir.path, config(33, 33), false);
   a.register_type_ops<cs_node>();
   a.start_background_threads();
   auto ses = a.create_session();
   auto f   = fill(a, *ses, 3);
   REQUIRE(settles_at([&] { return a.storage().available_segments; }, a.spare_segment_level()));

   a.testing_set_free_disk_space(0);  // the disk is full, from now on

   // The writer goes on until it needs a segment that would come out of the reserve:
   // every segment it has written is full, but the one it is in.
   std::vector<sal::ptr_address> more;
   bool                          refused = false;
   try
   {
      for (int i = 0; i < 4 * 512; ++i)
         more.push_back(ses->alloc<cs_node>(object_bytes, sal::alloc_hint{}));
   }
   catch (const sal::storage_full&)
   {
      refused = true;
   }
   REQUIRE(refused);
   ses->sync(sal::sync_type::none);
   REQUIRE(eventually([&] { return a.health().cannot_grow; }));
   CHECK(a.compact_thresholds_now().unpinned_bytes == 33 * MiB);
   CHECK(a.compact_thresholds_now().cannot_grow_bytes == sal::deadest_min_freed_bytes);
   // (nothing is dead: what a full segment has freed is the end no object fitted in,
   // under the 64 KiB a full store asks for)
   CHECK(a.health().segments_compactable == 0);

   // One whole segment is emptied.
   a.stop_compactor_thread();
   uint32_t emptied = ~0u;
   for (auto& [seg, objs] : f.by_segment)
      if (seg != f.active && emptied == ~0u)
         emptied = seg;
   REQUIRE(emptied != ~0u);
   for (auto adr : f.by_segment[emptied])
      ses->release(adr);
   f.by_segment[emptied].clear();
   ses->sync(sal::sync_type::none);
   REQUIRE(eventually([&] { return segments(a)[emptied].freed == sal::wholly_freed_bytes; }));
   CHECK((segments(a)[emptied].flags & ~uint32_t(meta::pinned)) == meta::read_only);
   CHECK(a.health().segments_compactable == 1);
   CHECK(count_qualifying(a) == 1);
   // (by the thresholds not even it qualifies)
   CHECK(!sal::qualifies(sal::segment_number(emptied), segments(a)[emptied].freed,
                         segments(a)[emptied].flags, 0,
                         a.compact_thresholds_now().for_threshold_pass()));

   const uint64_t size_before  = a.health().store_bytes;
   const auto     avail_before = a.storage().available_segments;
   a.start_background_threads();
   CHECK(eventually([&] {
      return (segments(a)[emptied].flags & ~uint32_t(meta::pinned)) != meta::read_only;
   }));
   CHECK(eventually([&] { return a.storage().available_segments > avail_before; }));
   a.stop_compactor_thread();
   CHECK(a.health().store_bytes == size_before);
   CHECK(a.health().compactor_bytes_copied == 0);  // nothing was live in it

   for (auto adr : more)
      ses->release(adr);
   for (auto& [seg, objs] : f.by_segment)
      for (auto adr : objs)
         ses->release(adr);
}

// gofractally/psitri#66: the threshold pass moves segments when the ones it MOVES give
// back a whole segment between them. A segment that was in the list of the youngest
// during the scan and was pushed out of it by a younger one does not count for them.
//
// Ten segments, the two oldest freed to just over 7 MiB, the eight youngest to just
// over 2.25 MiB, at a threshold of 1 MiB: all ten qualify. Over the scan the list of the
// youngest held 32.6 MiB; at its end it holds 18.5, and the eight deadest hold 28. No
// eight of them give a segment back: moving the eight youngest would write 237 MiB to
// get 18.5 back.
TEST_CASE("the threshold pass counts the freed space of the segments it moves",
          "[sal][compaction][settings]")
{
   temp_store     dir("gate_sum");
   sal::allocator a(dir.path, config(32, 32), false);
   a.register_type_ops<cs_node>();
   a.start_background_threads();
   a.stop_compactor_thread();
   auto ses = a.create_session();
   auto [f, old, young] = two_old_and_eight_young(a, *ses);

   for (auto seg : old)
   {
      const uint64_t now = free_to_just_under(a, *ses, f, seg, 7 * MiB, true);
      CHECK(now >= 7 * MiB);
      CHECK(now < 7 * MiB + object_bytes);
   }
   for (auto seg : young)
   {
      const uint64_t now = free_to_just_under(a, *ses, f, seg, 9 * MiB / 4, true);
      CHECK(now >= 9 * MiB / 4);
      CHECK(now < 9 * MiB / 4 + object_bytes);
   }
   ses->sync(sal::sync_type::none);
   a.set_compact_thresholds(1, 1);

   // The case: every one of the ten qualifies; over the scan the list held a segment's
   // worth of freed space and more; at its end it does not, and neither do the eight
   // deadest.
   REQUIRE(a.health().segments_compactable == 10);
   {
      const scan now = threshold_scan(a);
      REQUIRE(now.youngest == young);
      REQUIRE(now.entered >= sal::gives_a_segment_back);
      REQUIRE(now.youngest_hold < sal::gives_a_segment_back);
      REQUIRE(now.deadest_hold < sal::gives_a_segment_back);
   }

   // Nothing is moved, pass after pass.
   a.start_background_threads();  // (restarts them all)
   std::this_thread::sleep_for(std::chrono::milliseconds(300));
   CHECK(a.health().compactor_bytes_copied == 0);
   for (auto* part : {&old, &young})
      for (auto seg : *part)
      {
         INFO("segment " << seg);
         CHECK(none_moved(a, *ses, f, seg));
         CHECK((segments(a)[seg].flags & ~uint32_t(meta::pinned)) == meta::read_only);
      }
   a.stop_compactor_thread();
   REQUIRE(a.health().compactor_bytes_copied == 0);

   // The eight youngest freed to just over 4 MiB each: now they hold a whole segment,
   // and they are the ones that are moved, though the two old ones are deader. Those two
   // are what qualifies after that, with 14 MiB between them: they stay.
   for (auto seg : young)
      free_to_just_under(a, *ses, f, seg, 4 * MiB, true);
   ses->sync(sal::sync_type::none);
   {
      const scan now = threshold_scan(a);
      CHECK(now.youngest == young);
      CHECK(now.youngest_hold >= sal::gives_a_segment_back);
   }
   uint64_t live_in_young = 0;
   for (auto seg : young)
      live_in_young += f.by_segment[seg].size() * uint64_t(object_bytes);
   const uint64_t deferrals_before = a.storage().background_deferrals;
   a.start_background_threads();
   const bool young_moved = eventually([&] {
      for (auto seg : young)
         if (!all_moved(a, *ses, f, seg))
            return false;
      return true;
   });
   std::this_thread::sleep_for(std::chrono::milliseconds(150));
   // (a segment the compactor had no room for is left for a later pass, and the passes
   // after it see other lists: a failure below with this not 0 is that, not the gate)
   CAPTURE(a.storage().background_deferrals - deferrals_before);
   CHECK(young_moved);
   for (auto seg : old)
   {
      INFO("segment " << seg);
      CHECK(none_moved(a, *ses, f, seg));
      CHECK((segments(a)[seg].flags & ~uint32_t(meta::pinned)) == meta::read_only);
   }
   CHECK(a.health().compactor_bytes_copied == live_in_young);

   for (auto& [seg, objs] : f.by_segment)
      for (auto adr : objs)
         ses->release(adr);
}

// gofractally/psitri#66, the other half: when the n youngest that qualify do not hold a
// segment between them and there are more than n, the pass does not wait for them: it
// takes the n DEADEST of the segments that qualify, if those hold one. Without this a
// store with a low threshold stops being compacted: the list of the youngest is full of
// segments that have only just crossed the threshold, and whatever is older waits behind
// them, however dead.
//
// Ten segments, the two oldest freed to just over 15 MiB, the eight youngest to just
// over 1 MiB, at a threshold of 1 MiB. The eight youngest hold 8.5 MiB. The eight
// deadest are the two old ones and six of the young, with 36.5 MiB: those are moved,
// the two old ones among them. The two that are left hold 2 MiB and stay.
TEST_CASE("when the youngest do not hold a segment the deadest that do are moved",
          "[sal][compaction][settings]")
{
   temp_store     dir("gate_deadest");
   sal::allocator a(dir.path, config(32, 32), false);
   a.register_type_ops<cs_node>();
   a.start_background_threads();
   a.stop_compactor_thread();
   auto ses = a.create_session();
   auto [f, old, young] = two_old_and_eight_young(a, *ses);

   for (auto seg : old)
   {
      const uint64_t now = free_to_just_under(a, *ses, f, seg, 15 * MiB, true);
      CHECK(now >= 15 * MiB);
      CHECK(now < 15 * MiB + object_bytes);
   }
   for (auto seg : young)
   {
      const uint64_t now = free_to_just_under(a, *ses, f, seg, MiB, true);
      CHECK(now >= MiB);
      CHECK(now < MiB + object_bytes);
   }
   ses->sync(sal::sync_type::none);
   a.set_compact_thresholds(1, 1);

   // The case: the list of the youngest is full and does not hold a segment; the
   // deadest do, and the two old ones are the first of them.
   REQUIRE(a.health().segments_compactable == 10);
   const scan now = threshold_scan(a);
   REQUIRE(now.youngest == young);
   REQUIRE(now.youngest_hold < sal::gives_a_segment_back);
   REQUIRE(now.deadest_hold >= sal::gives_a_segment_back);
   REQUIRE(now.deadest.size() == 8);
   {
      std::vector<uint32_t> first_two(now.deadest.begin(), now.deadest.begin() + 2);
      std::sort(first_two.begin(), first_two.end());
      REQUIRE(first_two == old);
   }
   std::vector<uint32_t> left;
   for (auto seg : young)
      if (std::find(now.deadest.begin(), now.deadest.end(), seg) == now.deadest.end())
         left.push_back(seg);
   REQUIRE(left.size() == 2);
   uint64_t live_in_deadest = 0;
   for (auto seg : now.deadest)
      live_in_deadest += f.by_segment[seg].size() * uint64_t(object_bytes);

   const uint64_t deferrals_before = a.storage().background_deferrals;
   a.start_background_threads();  // (restarts them all)
   // (see the case above for what a deferral does to a failure here)
   const bool all = eventually([&] {
      for (auto seg : now.deadest)
         if (!all_moved(a, *ses, f, seg))
            return false;
      return true;
   });
   CAPTURE(a.storage().background_deferrals - deferrals_before);
   CHECK(all);
   // what is left does not hold a segment, and is not a full list
   std::this_thread::sleep_for(std::chrono::milliseconds(150));
   for (auto seg : left)
   {
      INFO("segment " << seg);
      CHECK(none_moved(a, *ses, f, seg));
      CHECK((segments(a)[seg].flags & ~uint32_t(meta::pinned)) == meta::read_only);
   }
   CHECK(a.health().compactor_bytes_copied == live_in_deadest);

   for (auto& [seg, objs] : f.by_segment)
      for (auto adr : objs)
         ses->release(adr);
}

TEST_CASE("prepared segments follow the active write sessions", "[sal][provider][settings]")
{
   temp_store     dir("prepared");
   sal::allocator a(dir.path, config(255, 255), false);
   a.register_type_ops<cs_node>();
   // Without its threads the store has prepared what the floor asks for: one.
   CHECK(a.health().segments_queued == 1);
   CHECK(a.prepared_segment_target(true) == 1);
   CHECK(a.prepared_segment_target(false) == 0);
   {
      // A session takes it. For the next there is no provider thread to prepare one:
      // the session is told so, in a release build too; it does not wait.
      auto ses   = a.create_session();
      auto first = ses->alloc<cs_node>(uint32_t(256), sal::alloc_hint{});
      ses->next_allocation_segment();
      bool told = false;
      try
      {
         (void)ses->alloc<cs_node>(uint32_t(256), sal::alloc_hint{});
      }
      catch (const std::logic_error& e)
      {
         told = std::string(e.what()).find("no segment_provider thread") != std::string::npos;
      }
      CHECK(told);
      // nothing was taken for it, and the session works once the threads run
      CHECK(a.storage().promised_segments == 0);
      a.start_background_threads();
      ses->release(ses->alloc<cs_node>(uint32_t(256), sal::alloc_hint{}));
      ses->release(first);
   }
   a.start_background_threads();
   auto queued = [&] { return a.health().segments_queued; };

   // no session writes: the floor
   CHECK(a.active_write_sessions() == 0);
   CHECK(settles_at(queued, 1));
   // (spare: exist with their storage, are nobody's and promised to nobody)
   auto spare = [&] { return a.storage().available_segments; };
   CHECK(settles_at(spare, sal::allocator::reserve_segments + 1));

   // a session that has taken no segment is not an active write session
   auto idle = a.create_session();
   CHECK(a.active_write_sessions() == 0);

   std::vector<sal::allocator_session_ptr> writers;
   std::vector<sal::ptr_address>           objects;
   auto add_writers = [&](size_t upto) {
      while (writers.size() < upto)
      {
         writers.push_back(a.create_session());
         objects.push_back(writers.back()->alloc<cs_node>(uint32_t(256), sal::alloc_hint{}));
      }
   };
   for (size_t n : {size_t(1), size_t(4), size_t(16)})
   {
      add_writers(n);
      CHECK(a.active_write_sessions() == n);
      CHECK(a.prepared_segment_target(true) == n);
      CHECK(settles_at(queued, n));
      // Spare segments that exist with their storage, prepared or free: the reserve
      // and the prepared ones.
      CHECK(a.spare_segment_level() == sal::allocator::reserve_segments + n);
      CHECK(settles_at(spare, a.spare_segment_level()));
      std::printf("[settings] %zu writer(s): %u prepared segment(s), %u active, %lld spare with "
                  "storage (prepared and free), file %llu MiB\n",
                  n, queued(), a.health().segments_active,
                  (long long)spare(), (unsigned long long)(a.health().store_bytes >> 20));
   }
   // the store's own sessions (compactor, release thread) are not counted
   CHECK(a.health().sessions == 16 + 1 + 2);

   // A session that gives its segment up stops being one; it is one again at its next
   // allocation.
   writers[0]->next_allocation_segment();
   CHECK(a.active_write_sessions() == 15);
   CHECK(settles_at(queued, 15));
   objects.push_back(writers[0]->alloc<cs_node>(uint32_t(256), sal::alloc_hint{}));
   CHECK(a.active_write_sessions() == 16);
   CHECK(settles_at(queued, 16));
   // rolling over to the next segment does not change the count
   {
      const uint32_t before = segment_of(a, *writers[0], objects.back());
      uint32_t       now    = before;
      while (now == before)
      {
         objects.push_back(writers[0]->alloc<cs_node>(uint32_t(1 << 20), sal::alloc_hint{}));
         now = segment_of(a, *writers[0], objects.back());
         CHECK(a.active_write_sessions() == 16);
      }
      CHECK(settles_at(queued, 16));
   }
   // a commit (sync) does not give the segment up
   writers[1]->sync(sal::sync_type::none);
   CHECK(a.active_write_sessions() == 16);

   // sessions close: the count comes down with them, to the floor
   for (auto adr : objects)
      writers[0]->release(adr);
   writers.erase(writers.begin() + 3, writers.end());
   CHECK(a.active_write_sessions() == 3);
   CHECK(settles_at(queued, 3));
   writers.clear();
   CHECK(a.active_write_sessions() == 0);
   CHECK(settles_at(queued, 1));

   // (The other queue, for sessions that do not allocate to pinned segments, is kept
   // empty: no session can be made one today, allocator_session::set_alloc_to_pinned is
   // private and unused.)
   CHECK(a.prepared_segment_target(false) == 0);
}

TEST_CASE("a burst of sessions that all need a segment at once makes progress",
          "[sal][provider][settings]")
{
   temp_store     dir("burst");
   sal::allocator a(dir.path, config(255, 255), false);
   a.register_type_ops<cs_node>();
   a.start_background_threads();

   constexpr int            threads = 16, rounds = 2;
   std::atomic<int>         ready{0}, failed{0}, taken{0};
   std::atomic<bool>        go{false}, hold{true};
   std::vector<std::thread> pool;
   for (int t = 0; t < threads; ++t)
      pool.emplace_back([&] {
         try
         {
            auto ses = a.create_session();
            auto adr = ses->alloc<cs_node>(uint32_t(256), sal::alloc_hint{});  // its first segment
            ses->release(adr);
            ready.fetch_add(1);
            while (!go.load())
               std::this_thread::yield();
            // every session's segment is "full" at the same moment, `rounds` times over
            for (int r = 0; r < rounds; ++r)
            {
               ses->next_allocation_segment();
               adr = ses->alloc<cs_node>(uint32_t(256), sal::alloc_hint{});
               ses->release(adr);
               taken.fetch_add(1);
            }
            ses->sync(sal::sync_type::none);
            while (hold.load())
               std::this_thread::sleep_for(std::chrono::milliseconds(1));
         }
         catch (...)
         {
            failed.fetch_add(1);
            ready.fetch_add(1);
         }
      });
   REQUIRE(eventually([&] { return ready.load() == threads; }));
   REQUIRE(failed.load() == 0);
   // one prepared segment each before the burst
   CHECK(settles_at([&] { return a.health().segments_queued; }, threads));
   const auto t0 = std::chrono::steady_clock::now();
   go            = true;
   // twice as many segments are asked for as were prepared: the rest are waited for
   CHECK(eventually([&] { return taken.load() == threads * rounds || failed.load(); }));
   const auto ms = std::chrono::duration_cast<std::chrono::milliseconds>(
                       std::chrono::steady_clock::now() - t0)
                       .count();
   CHECK(failed.load() == 0);
   CHECK(taken.load() == threads * rounds);
   std::printf("[settings] burst: %d sessions took %d segments in %lld ms\n", threads,
               threads * rounds, (long long)ms);
   CHECK(a.active_write_sessions() == threads);
   CHECK(settles_at([&] { return a.health().segments_queued; }, threads));
   hold = false;
   for (auto& th : pool)
      th.join();
   CHECK(settles_at([&] { return a.health().segments_queued; }, 1));
}

TEST_CASE("health: the address space asked for and granted", "[sal][health][settings]")
{
   constexpr uint64_t GiB = 1024 * MiB;
   temp_store         dir("address_space");
   auto               cfg = config(16, 4);
   cfg.max_database_size  = int64_t(1 * GiB);  // a limit: the store asks for 64 GiB
   {
      sal::allocator a(dir.path, cfg);
      const auto     h = a.health();
      CHECK(h.address_space_asked_bytes == 64 * GiB);
      CHECK(h.address_space_granted_bytes == 64 * GiB);
      CHECK(a.address_space_bytes() == 64 * GiB);
   }
   {
      // The system refuses anything above 20 GiB (the test's seam: on this thread a
      // request above it is answered as mmap answers one it cannot grant). The store
      // halves what it asks until it is granted, opens all the same, and says so.
      sal::block_allocator::testing_refuse_address_space_above(20 * GiB);
      sal::allocator a(dir.path, cfg, false);
      sal::block_allocator::testing_refuse_address_space_above(0);
      a.register_type_ops<cs_node>();
      a.start_background_threads();
      const auto h = a.health();
      CHECK(h.address_space_asked_bytes == 64 * GiB);
      CHECK(h.address_space_granted_bytes == 16 * GiB);
      CHECK(h.address_space_granted_bytes < h.address_space_asked_bytes);
      // refused, but not capped below the configured size: 16 GiB hold the 1 GiB limit
      CHECK(h.max_database_size_bytes == 1 * GiB);
      CHECK(h.address_space_granted_bytes >= h.max_database_size_bytes);
      // the usable size is capped by what was granted
      CHECK(a.address_space_bytes() == 16 * GiB);
      CHECK(a.storage().address_space_bytes == 16 * GiB);
      // and the store works
      auto ses = a.create_session();
      ses->release(ses->alloc<cs_node>(uint32_t(256), sal::alloc_hint{}));
   }
   {
      // the record is of this open, not of the last one
      sal::allocator a(dir.path, cfg, false);
      a.register_type_ops<cs_node>();
      CHECK(a.health().address_space_granted_bytes == 64 * GiB);
   }
   {
      // Capped below the configured size: the system grants less than the limit.
      // granted < asked AND granted < max_database_size_bytes is that condition.
      sal::block_allocator::testing_refuse_address_space_above(512 * MiB);
      sal::allocator a(dir.path, cfg, false);
      sal::block_allocator::testing_refuse_address_space_above(0);
      a.register_type_ops<cs_node>();
      const auto h = a.health();
      CHECK(h.address_space_asked_bytes == 64 * GiB);
      CHECK(h.address_space_granted_bytes == 512 * MiB);
      CHECK(h.max_database_size_bytes == 1 * GiB);
      CHECK((h.address_space_granted_bytes < h.address_space_asked_bytes &&
             h.address_space_granted_bytes < h.max_database_size_bytes));
      CHECK(a.storage().address_space_bytes == 512 * MiB);
   }
   {
      // A read-only open reports what the read-write owner recorded (its own
      // reservation is not the store's), and its configuration cannot be changed.
      auto ro      = cfg;
      ro.read_only = true;
      sal::allocator a(dir.path, ro, false);
      const auto     h = a.health();
      CHECK(h.address_space_asked_bytes == 64 * GiB);
      CHECK(h.address_space_granted_bytes == 512 * MiB);
      CHECK_THROWS_AS(a.set_compact_thresholds(8, 8), std::logic_error);
      CHECK(a.get_compact_thresholds().unpinned_mb == 16);
   }
}

// What a sync takes of its segment. A sync type that protects pages (every one but
// none) ends at the next page boundary that leaves its header 64 bytes; sync_type::none
// protects nothing and takes one grain (128 bytes) for its header, wherever in the
// page that is. Either way the header's region is counted as freed.
TEST_CASE("health: syncs and the padding their headers take", "[sal][health][settings]")
{
   const uint32_t page = uint32_t(sal::system_config::os_page_size());
   // The rule: a sync pads to the page boundary if and only if it protects pages, and
   // whether it protects is the store's switch (write_protect_on_commit), whatever
   // its flush level; sync_type::mprotect is "no flush, protected" by itself.
   for (const sal::sync_type st :
        {sal::sync_type::none, sal::sync_type::mprotect, sal::sync_type::msync_async,
         sal::sync_type::msync_sync, sal::sync_type::fsync, sal::sync_type::full})
   {
      CHECK(sal::sync_flushes_pages(st) == (st >= sal::sync_type::msync_async));
      CHECK(sal::sync_protects_pages(st, true));
      CHECK(sal::sync_protects_pages(st, false) == (st == sal::sync_type::mprotect));
      CHECK(sal::sync_pads_to_page(st, true) == sal::sync_protects_pages(st, true));
      CHECK(sal::sync_pads_to_page(st, false) == sal::sync_protects_pages(st, false));
   }
   CHECK(!sal::runtime_config{}.write_protect_on_commit);  // the default: off
   struct pair
   {
      sal::sync_type st;
      bool           protect;
      const char*    name;
   };
   for (const pair& c : {pair{sal::sync_type::none, false, "none"},
                         pair{sal::sync_type::none, true, "none+protect"},
                         pair{sal::sync_type::mprotect, false, "mprotect"},
                         pair{sal::sync_type::msync_sync, false, "msync_sync"},
                         pair{sal::sync_type::msync_sync, true, "msync_sync+protect"},
                         pair{sal::sync_type::fsync, false, "fsync"},
                         pair{sal::sync_type::fsync, true, "fsync+protect"}})
   {
      const sal::sync_type st   = c.st;
      const bool           pads = sal::sync_pads_to_page(st, c.protect);
      const std::string    kind = c.name;
      INFO("sync " << kind);
      auto store_config = config(255, 255);
      store_config.write_protect_on_commit = c.protect;
      temp_store dir(("syncs_" + kind).c_str());
      {
         sal::allocator a(dir.path, store_config, false);
         a.register_type_ops<cs_node>();
         a.start_background_threads();
         CHECK(a.health().syncs == 0);
         CHECK(a.health().sync_padding_bytes == 0);
         auto ses = a.create_session();

         constexpr int                 N = 12;
         uint64_t                      expect_padding = 0, expect_freed = 0;
         std::vector<sal::ptr_address> objects;
         for (int i = 0; i < N; ++i)
         {
            // a small write (100 bytes, which take one grain of 128; more of them each
            // round), then a sync
            uint32_t pos = 0;
            for (int k = 0; k <= i % 3; ++k)
            {
               objects.push_back(ses->alloc<cs_node>(uint32_t(128), sal::alloc_hint{}));
               pos = end_of(a, *ses, objects.back()).first;  // the allocation position
            }
            const uint32_t region =
                pads ? (pos + 64 + page - 1) / page * page - pos : sal::cacheline_size;
            expect_padding += region - 64;
            const uint32_t seg          = segment_of(a, *ses, objects.back());
            const uint32_t freed_before = segments(a)[seg].freed;
            ses->sync(st);
            CHECK(a.health().syncs == uint64_t(i + 1));
            CHECK(a.health().sync_padding_bytes == expect_padding);
            // The header's whole region is counted as freed in the segment, as a
            // released object's bytes are: nothing copies it when the segment is
            // compacted.
            CHECK(segments(a)[seg].freed == freed_before + region);
            expect_freed += region;
            // the next object starts right behind the region
            if (i == 0)
            {
               objects.push_back(ses->alloc<cs_node>(uint32_t(128), sal::alloc_hint{}));
               CHECK(end_of(a, *ses, objects.back()).first == pos + region + 128);
               ses->release(objects.back());
               objects.pop_back();
               std::printf("[settings] %s: a 100-byte write then a sync: the object took %u "
                           "bytes, the sync header's region %u, padding %u (OS page %u)\n",
                           kind.c_str(), 128u, region, region - 64, page);
               // (that probe is freed space too; it is behind the header)
               expect_freed += 128;
               expect_padding += pads ? 0 : 0;
            }
         }
         const uint64_t syncs_now = a.health().syncs;
         // a sync with nothing new writes no header and counts nothing
         ses->sync(st);
         ses->sync(st);
         CHECK(a.health().syncs == syncs_now);
         {
            const uint32_t seg = segment_of(a, *ses, objects.back());
            std::printf("[settings] %s: %d syncs after small writes: %llu bytes of objects, "
                        "freed count %u, padding %llu\n",
                        kind.c_str(), N, (unsigned long long)objects.size() * 128,
                        segments(a)[seg].freed, (unsigned long long)a.health().sync_padding_bytes);
         }
         for (auto adr : objects)
            ses->release(adr);
      }
      {
         // zeroed at open
         sal::allocator a(dir.path, store_config, false);
         a.register_type_ops<cs_node>();
         a.start_background_threads();
         CHECK(a.health().syncs == 0);
         CHECK(a.health().sync_padding_bytes == 0);
         CHECK(a.health().compactor_bytes_copied == 0);
      }
   }
}

// The boundary of what may be modified in place is a position, not a page: under
// sync_type::none a sync header lies mid-page, with committed objects before it and
// new ones after it in the same page.
TEST_CASE("a sync without page protection: the modify boundary is right behind its header",
          "[sal][sync][settings]")
{
   const uint32_t page = uint32_t(sal::system_config::os_page_size());
   temp_store     dir("boundary");
   sal::allocator a(dir.path, config(255, 255), false);
   a.register_type_ops<cs_node>();
   a.start_background_threads();
   auto ses = a.create_session();
   auto loc = [&](sal::ptr_address adr) {
      auto lock = ses->lock();
      return a.resolve(adr).second;
   };
   auto offset = [&](sal::ptr_address adr) { return uint32_t(loc(adr).segment_offset()); };

   const auto before = ses->alloc<cs_node>(uint32_t(128), sal::alloc_hint{});
   CHECK(!ses->is_read_only(before));  // not committed yet: its writer may modify it
   ses->sync(sal::sync_type::none);
   const auto after = ses->alloc<cs_node>(uint32_t(128), sal::alloc_hint{});
   // one grain for the header between them, all in one page
   CHECK(offset(after) == offset(before) + 128 + 128);
   CHECK(offset(before) / page == offset(after) / page);
   // the committed object is not modifiable; the new one behind the header is
   CHECK(ses->is_read_only(before));
   CHECK(!ses->is_read_only(after));
   // the next sync sees the new object (it is not "nothing new") and closes it
   const uint64_t syncs = a.health().syncs;
   ses->sync(sal::sync_type::none);
   CHECK(a.health().syncs == syncs + 1);
   CHECK(ses->is_read_only(after));
   // a sync that protects pages after ones that did not: it pads to the page
   // boundary and protects the page, whose first part was already committed
   const auto third = ses->alloc<cs_node>(uint32_t(128), sal::alloc_hint{});
   CHECK(!ses->is_read_only(third));
   ses->sync(sal::sync_type::mprotect);
   CHECK(ses->is_read_only(third));
   const auto fourth = ses->alloc<cs_node>(uint32_t(128), sal::alloc_hint{});
   CHECK(offset(fourth) % page == 0);
   CHECK(offset(fourth) / page == offset(third) / page + 1);
   CHECK(!ses->is_read_only(fourth));
   // and one that does not, after it: mid-page again
   ses->sync(sal::sync_type::none);
   const auto fifth = ses->alloc<cs_node>(uint32_t(128), sal::alloc_hint{});
   CHECK(offset(fifth) == offset(fourth) + 256);
   CHECK(ses->is_read_only(fourth));
   CHECK(!ses->is_read_only(fifth));
   for (auto adr : {before, after, third, fourth, fifth})
      ses->release(adr);
}

// 10,000 commits of 100 bytes each: what they take of the segment file.
TEST_CASE("ten thousand small commits: the space they take, with and without page protection",
          "[sal][sync][settings]")
{
   const uint32_t page = uint32_t(sal::system_config::os_page_size());
   struct run
   {
      sal::sync_type st;
      bool           protect;
      uint64_t       commits;
      const char*    name;
   };
   for (const run& c : {run{sal::sync_type::none, false, 10'000, "none"},
                        run{sal::sync_type::none, true, 10'000, "none+protect"},
                        run{sal::sync_type::msync_sync, false, 10'000, "msync_sync"},
                        run{sal::sync_type::fsync, false, 1'000, "fsync"},
                        run{sal::sync_type::fsync, true, 1'000, "fsync+protect"}})
   {
      const sal::sync_type st   = c.st;
      const bool           pads = sal::sync_pads_to_page(st, c.protect);
      temp_store           dir((std::string("commits_") + c.name).c_str());
      auto                 store_config = config(255, 255);
      store_config.write_protect_on_commit = c.protect;
      sal::allocator a(dir.path, store_config, false);
      a.register_type_ops<cs_node>();
      a.start_background_threads();
      auto                          ses = a.create_session();
      const uint64_t                N   = c.commits;
      std::vector<sal::ptr_address> objects;
      for (uint64_t i = 0; i < N; ++i)
      {
         objects.push_back(ses->alloc<cs_node>(uint32_t(128), sal::alloc_hint{}));
         ses->sync(st);
      }
      const auto h = a.health();
      CHECK(h.syncs == N);
      // every byte taken: the objects, and what the syncs took (their headers' regions)
      const uint64_t taken = N * 128 + N * 64 + h.sync_padding_bytes;
      if (pads)
      {
         // a page a commit (less the footer of each segment that was filled)
         CHECK(taken <= N * page);
         CHECK(taken >= N * page - 16 * 64);
      }
      else
         CHECK(taken == N * 256);  // the object and one grain of header
      std::printf("[settings] %llu commits of 100 bytes under %s: %llu bytes of segment "
                  "(%llu a commit), %u segments written or being written\n",
                  (unsigned long long)N, c.name, (unsigned long long)taken,
                  (unsigned long long)(taken / N), h.segments_active + h.segments_read_only);
      for (auto adr : objects)
         ses->release(adr);
   }
}

TEST_CASE("health: the compactor's copied bytes are zero after a reopen",
          "[sal][health][settings]")
{
   temp_store dir("copied");
   {
      sal::allocator a(dir.path, config(1, 1), false);
      a.register_type_ops<cs_node>();
      a.start_background_threads();
      auto ses = a.create_session();
      auto f   = fill(a, *ses, 3);
      // half of every whole segment dies
      uint64_t kept = 0;
      for (auto& [seg, objs] : f.by_segment)
      {
         if (seg == f.active)
            continue;
         for (size_t i = objs.size() / 2; i < objs.size(); ++i)
            ses->release(objs[i]);
         objs.resize(objs.size() / 2);
         kept += objs.size() * uint64_t(object_bytes);
      }
      CHECK(eventually([&] { return a.health().compactor_bytes_copied == kept; }));
      // (kept alive: the store is closed with them; a reopen does not need them)
   }
   {
      sal::allocator a(dir.path, config(255, 255), false);
      a.register_type_ops<cs_node>();
      a.start_background_threads();
      CHECK(a.health().compactor_bytes_copied == 0);
   }
}

// The reserve (allocator::spare_segment_level): something else fills the disk under a
// store with one writer. Ordinary writes are refused with the reserve whole; a remove
// can still take a segment; what is freed is compacted without the store growing; and
// writes resume, on a disk that is still full.
TEST_CASE("a disk filled from outside: removes proceed, the compactor frees, writes resume",
          "[sal][provider][full][settings]")
{
   temp_store     dir("disk_full");
   sal::allocator a(dir.path, config(32, 32), false);
   a.register_type_ops<cs_node>();
   a.start_background_threads();
   auto ses = a.create_session();
   auto f   = fill(a, *ses, 6);
   REQUIRE(settles_at([&] { return a.storage().available_segments; }, a.spare_segment_level()));
   REQUIRE(a.spare_segment_level() == sal::allocator::reserve_segments + 1);

   a.testing_set_free_disk_space(0);  // the disk is full, from now on

   // The writer goes on until it needs a segment that would come out of the reserve.
   std::vector<sal::ptr_address> more;
   bool                          refused = false;
   try
   {
      for (int i = 0; i < 4 * 512; ++i)
         more.push_back(ses->alloc<cs_node>(object_bytes, sal::alloc_hint{}));
   }
   catch (const sal::storage_full&)
   {
      refused = true;
   }
   REQUIRE(refused);
   ses->sync(sal::sync_type::none);
   // the reserve is whole: what removes and the compactor need exists
   CHECK(a.storage().available_segments == sal::allocator::reserve_segments);
   CHECK(eventually([&] { return a.health().cannot_grow; }));
   // (nothing was dead: nothing to compact)
   CHECK(a.health().segments_compactable == 0);

   // A remove may take a segment of the reserve (it copies before it frees).
   {
      sal::allocator_session::reserve_use guard(ses.get());
      ses->next_allocation_segment();
      more.push_back(ses->alloc<cs_node>(object_bytes, sal::alloc_hint{}));
   }
   CHECK(a.storage().available_segments == sal::allocator::reserve_segments - 1);
   ses->sync(sal::sync_type::none);

   // Half of every whole segment dies. The store cannot grow: every segment with
   // dead space qualifies, by the one function, for health and for the compactor alike.
   a.stop_compactor_thread();
   uint32_t with_dead = 0;
   for (auto& [seg, objs] : f.by_segment)
   {
      if (seg == f.active)
         continue;
      for (size_t i = objs.size() / 2; i < objs.size(); ++i)
         ses->release(objs[i]);
      objs.resize(objs.size() / 2);
      ++with_dead;
   }
   ses->sync(sal::sync_type::none);
   REQUIRE(eventually([&] { return a.health().reclaimable_bytes >= with_dead * 15 * MiB; }));
   CHECK(a.compact_thresholds_now().cannot_grow_bytes == sal::deadest_min_freed_bytes);
   CHECK(a.health().segments_compactable == count_qualifying(a));
   CHECK(a.health().segments_compactable >= with_dead);
   // (by the thresholds alone, 32 MiB here, none would)
   {
      const auto     t = a.compact_thresholds_now().for_threshold_pass();
      const auto     s = segments(a);
      uint32_t       n = 0;
      for (uint32_t i = 0; i < s.size(); ++i)
         n += sal::qualifies(sal::segment_number(i), s[i].freed, s[i].flags, 0, t);
      CHECK(n == 0);
   }
   const uint64_t size_before = a.health().store_bytes;
   a.start_background_threads();

   // The compactor frees space without the store growing ...
   CHECK(eventually([&] {
      for (auto& [seg, objs] : f.by_segment)
         if (seg != f.active && !all_moved(a, *ses, f, seg))
            return false;
      return true;
   }));
   CHECK(eventually(
       [&] { return a.storage().available_segments > sal::allocator::reserve_segments; }));
   CHECK(a.health().store_bytes == size_before);
   CHECK(a.health().compactor_bytes_copied > 0);
   // ... and ordinary writes resume, on a disk that is still full
   ses->next_allocation_segment();
   more.push_back(ses->alloc<cs_node>(object_bytes, sal::alloc_hint{}));
   CHECK(a.health().store_bytes == size_before);
   CHECK(a.storage().available_segments >= sal::allocator::reserve_segments);

   for (auto adr : more)
      ses->release(adr);
   for (auto& [seg, objs] : f.by_segment)
      for (auto adr : objs)
         ses->release(adr);
}

// A store at its configured limit, the compactor copying, and every writer needing its
// next segment at the same moment: each is given one or refused with storage_full; none
// waits without end, none takes what is kept for the compactor.
TEST_CASE("writers that all roll over at once on a store at its limit, while the compactor copies",
          "[sal][provider][full][settings]")
{
   temp_store dir("limit_burst");
   auto       cfg        = config(1, 1);
   cfg.max_database_size = int64_t(24) * int64_t(sal::segment_size);  // 768 MiB
   sal::allocator a(dir.path, cfg, false);
   a.register_type_ops<cs_node>();
   a.start_background_threads();
   auto main_ses = a.create_session();

   // Fill the store to refusal, then let half of everything die: the compactor has
   // work for the whole of what follows.
   std::vector<sal::ptr_address> objects;
   try
   {
      for (;;)
         objects.push_back(main_ses->alloc<cs_node>(object_bytes, sal::alloc_hint{}));
   }
   catch (const sal::storage_full&)
   {
   }
   main_ses->sync(sal::sync_type::none);
   CHECK(a.health().store_bytes == uint64_t(cfg.max_database_size));
   for (size_t i = 0; i < objects.size(); i += 2)
      main_ses->release(objects[i]);
   main_ses->sync(sal::sync_type::none);

   constexpr int            threads = 8, rounds = 6;
   std::atomic<int>         given{0}, refused{0}, other{0}, done{0};
   std::atomic<bool>        go{false};
   std::atomic<int64_t>     least_available{1 << 20};
   std::vector<std::thread> pool;
   for (int t = 0; t < threads; ++t)
      pool.emplace_back([&] {
         auto ses = a.create_session();
         while (!go.load())
            std::this_thread::yield();
         for (int r = 0; r < rounds; ++r)
         {
            try
            {
               ses->next_allocation_segment();
               ses->release(ses->alloc<cs_node>(uint32_t(256), sal::alloc_hint{}));
               given.fetch_add(1);
            }
            catch (const sal::storage_full&)
            {
               refused.fetch_add(1);
            }
            catch (...)
            {
               other.fetch_add(1);
            }
            int64_t now = a.storage().available_segments, least = least_available.load();
            while (now < least && !least_available.compare_exchange_weak(least, now))
            {
            }
            ses->sync(sal::sync_type::none);
         }
         done.fetch_add(1);
      });
   go = true;
   CHECK(eventually([&] { return done.load() == threads; }, std::chrono::seconds(120)));
   for (auto& th : pool)
      th.join();
   CHECK(other.load() == 0);
   CHECK(given.load() + refused.load() == threads * rounds);
   // The compactor makes room, and a writer is given it (during the burst or, on a slow
   // machine, after it).
   CHECK(eventually([&] {
      try
      {
         main_ses->next_allocation_segment();
         main_ses->release(main_ses->alloc<cs_node>(uint32_t(256), sal::alloc_hint{}));
         return true;
      }
      catch (const sal::storage_full&)
      {
         return false;
      }
   }));
   // ordinary writers never took what is kept for the compactor
   CHECK(least_available.load() >= sal::allocator::compactor_reserve_segments);
   CHECK(a.health().store_bytes <= uint64_t(cfg.max_database_size));
   std::printf("[settings] limit burst: %d given, %d refused, least available %lld, copied "
               "%llu MiB\n",
               given.load(), refused.load(), (long long)least_available.load(),
               (unsigned long long)(a.health().compactor_bytes_copied >> 20));
   for (size_t i = 1; i < objects.size(); i += 2)
      main_ses->release(objects[i]);
}

// The reserve is enforced on what exists, not on what the provider last believed the
// store could still be given. The disk fills (from outside) and, before the provider has
// looked again, one writer rolls over again and again: it is given segments while more
// than the reserve exist, and refused after that; the reserve is never taken.
TEST_CASE("a writer that rolls over repeatedly on a store that has just become unable to grow",
          "[sal][provider][full][settings]")
{
   for (int round = 0; round < 20; ++round)
   {
      temp_store     dir("stale_room");
      sal::allocator a(dir.path, config(255, 255), false);
      a.register_type_ops<cs_node>();
      a.start_background_threads();
      auto ses = a.create_session();
      ses->release(ses->alloc<cs_node>(uint32_t(256), sal::alloc_hint{}));
      REQUIRE(settles_at([&] { return a.storage().available_segments; },
                         sal::allocator::reserve_segments + 1));

      a.testing_set_free_disk_space(0);  // nothing more can be had, as of now
      int     given = 0;
      int64_t least = a.storage().available_segments;
      bool    refused = false;
      for (int i = 0; i < 12 && !refused; ++i)
      {
         try
         {
            ses->next_allocation_segment();
            ses->release(ses->alloc<cs_node>(uint32_t(256), sal::alloc_hint{}));
            ++given;
         }
         catch (const sal::storage_full&)
         {
            refused = true;
         }
         least = std::min(least, a.storage().available_segments);
      }
      INFO("round " << round << ": " << given << " given, least available " << least);
      CHECK(refused);
      CHECK(given <= 1);  // the one segment beyond the reserve
      CHECK(least >= sal::allocator::reserve_segments);
   }
}

// ── gofractally/psitri#69: a stop that finds the compactor inside a segment ─────────
namespace
{
   // Where `objects` lie now, by segment.
   std::map<uint32_t, std::vector<sal::ptr_address>> where_now(
       sal::allocator& a, sal::allocator_session& ses,
       const std::vector<sal::ptr_address>& objects)
   {
      std::map<uint32_t, std::vector<sal::ptr_address>> out;
      for (auto adr : objects)
         out[segment_of(a, ses, adr)].push_back(adr);
      return out;
   }
}  // namespace

// A stop is obeyed between two segments, not inside one. To copy a segment the
// compactor takes a free one, and it gives one back when the segment it copies is
// empty. Stopped in between it had taken one and given none back: the next open found
// a free segment fewer, and the copies made so far held the place until a later pass
// ran to its end. A store with one free segment and no room to grow had no later
// pass: nothing could be compacted there and nothing removed (gofractally/psitri#69).
// The sequence here: one free segment, open, close at once, six times over.
TEST_CASE("a stop right after an open costs no free segment",
          "[sal][compaction][settings][stop]")
{
   temp_store                    dir("stop_inside_a_segment");
   std::vector<sal::ptr_address> objects;
   int64_t                       limit = 0;
   {
      // Nine whole segments of 64 KiB objects and the writer's own, closed with 201
      // in it. The first is emptied and comes back: the one free segment. In each of
      // the other eight 300 objects die. (Thresholds of 32 MiB in this open: only the
      // segment that is wholly freed is taken.)
      sal::allocator a(dir.path, config(32, 32), false);
      a.register_type_ops<cs_node>();
      a.start_background_threads();
      auto ses = a.create_session();
      auto f   = fill(a, *ses, 9);
      for (int i = 0; i < 200; ++i)
      {
         const auto adr = ses->alloc<cs_node>(object_bytes, sal::alloc_hint{});
         REQUIRE(segment_of(a, *ses, adr) == f.active);
         f.by_segment[f.active].push_back(adr);
      }
      uint32_t first = ~0u;
      for (auto& [seg, objs] : f.by_segment)
         if (seg != f.active && first == ~0u)
            first = seg;
      for (auto adr : f.by_segment[first])
         ses->release(adr);
      f.by_segment.erase(first);
      for (auto& [seg, objs] : f.by_segment)
      {
         if (seg == f.active)
            continue;
         REQUIRE(objs.size() > 500);
         for (int i = 0; i < 300; ++i)
         {
            ses->release(objs.back());
            objs.pop_back();
         }
      }
      ses->sync(sal::sync_type::none);
      REQUIRE(eventually([&] {
         const auto s = segments(a);
         for (auto& [seg, objs] : f.by_segment)
            if (seg != f.active && s[seg].freed < 300 * object_bytes)
               return false;
         return (s[first].flags & (meta::read_only | meta::pending)) == 0;
      }));
      CHECK(a.health().compactor_bytes_copied == 0);
      for (auto& [seg, objs] : f.by_segment)
         objects.insert(objects.end(), objs.begin(), objs.end());
      // (the close cuts the free segments behind the last one in use off the file)
      limit = int64_t(f.by_segment.rbegin()->first + 1) * int64_t(sal::segment_size);
   }
   // Opened with the size it has as its limit: it cannot grow. Nine segments qualify
   // (4 MiB), any two of them with a segment's worth of freed space between them.
   auto cfg              = config(4, 4);
   cfg.max_database_size = limit;
   // What the compactor can still be given: the segments that are free or ready (by
   // their state words: with or without storage behind them), the segments it has
   // emptied that wait in the queue for the provider thread (they outlast a close as
   // they are, and come back when that thread runs again), and what the store may
   // grow by (a close cuts free segments off the end of the file).
   auto spare = [](const sal::allocator& a) {
      int64_t n = int64_t(a.storage().growable_segments);
      for (const auto& e : segments(a))
         n += (e.flags & (meta::free | meta::queued | meta::pending)) != 0;
      return n;
   };
   int64_t had = 1;
   for (int round = 0; round < 6; ++round)
   {
      INFO("round " << round);
      sal::allocator a(dir.path, cfg, false);
      a.register_type_ops<cs_node>();
      if (round == 0)
      {
         REQUIRE(a.storage().available_segments == 1);
         REQUIRE(a.storage().growable_segments == 0);
      }
      REQUIRE(spare(a) >= had);  // no free segment was lost
      had            = spare(a);
      auto       ses = a.create_session();
      const auto before = where_now(a, *ses, objects);

      // In every other round the stop comes with the open; in the others as soon as
      // the compactor has copied its first object. (In round 0 it must: nine segments
      // qualify. Later, had the stops come late enough for everything to be compacted
      // already, there is nothing left to copy, and the round is one more of the other
      // kind.) The stop is the one a close makes: all the threads, in its order.
      a.start_background_threads();
      if (round % 2 == 0)
      {
         const auto until = std::chrono::steady_clock::now() +
                            std::chrono::seconds(round == 0 ? 60 : 2);
         while (a.health().compactor_bytes_copied == 0 &&
                std::chrono::steady_clock::now() < until)
         {
         }
      }
      a.stop_background_threads();
      const bool copied = a.health().compactor_bytes_copied > 0;
      CHECK((copied || round != 0));

      // What it had begun it has finished: a segment holds all it held at the open,
      // or nothing of it.
      uint32_t emptied = 0;
      for (auto& [seg, held] : before)
      {
         size_t still = 0;
         for (auto adr : held)
            still += segment_of(a, *ses, adr) == seg;
         INFO("segment " << seg << " is left with " << still << " of its " << held.size()
                         << " objects");
         CHECK((still == 0 || still == held.size()));
         emptied += still == 0;
      }
      CHECK((emptied > 0) == copied);
   }
   // And the compactor goes on from there: the store gains a segment.
   sal::allocator a(dir.path, cfg, false);
   a.register_type_ops<cs_node>();
   CHECK(spare(a) >= had);
   a.start_background_threads();
   CHECK(eventually([&] { return spare(a) >= 2; }));
}

// The compactor goes from header to header by their sizes. At a header whose size is 0
// (a damaged segment) it stood for ever; a stop ended that while the stop flag was read
// before every object, and without that a close would wait without end. The walk ends
// there instead: what lies before the header has been moved, what lies behind stays,
// and the segment is set aside (not walked again, and not handed out until a recovery
// rebuilds the segment states), as the Rust engine does at such a header.
TEST_CASE("a stop is not held up by a segment whose chain of objects is broken",
          "[sal][compaction][settings][stop][corruption]")
{
   temp_store     dir("stop_broken_chain");
   sal::allocator a(dir.path, config(1, 1), false);
   a.register_type_ops<cs_node>();
   a.start_background_threads();
   a.stop_compactor_thread();
   auto ses = a.create_session();

   // Three objects, then the rest of their segment filled, and a second segment
   // filled (one segment with dead space does not hold a segment's worth by itself);
   // a third begun.
   const auto     first  = ses->alloc<cs_node>(object_bytes, sal::alloc_hint{});
   const auto     broken = ses->alloc<cs_node>(object_bytes, sal::alloc_hint{});
   const auto     last   = ses->alloc<cs_node>(object_bytes, sal::alloc_hint{});
   const uint32_t seg    = segment_of(a, *ses, first);
   REQUIRE(segment_of(a, *ses, broken) == seg);
   REQUIRE(segment_of(a, *ses, last) == seg);
   std::vector<sal::ptr_address> fill;
   sal::ptr_address              in_second{}, in_third{};
   uint32_t                      second = ~0u;
   for (;;)
   {
      const auto     adr = ses->alloc<cs_node>(object_bytes, sal::alloc_hint{});
      const uint32_t at  = segment_of(a, *ses, adr);
      if (at != seg && second == ~0u)
      {
         second    = at;
         in_second = adr;  // stays
      }
      else if (at != seg && at != second)
      {
         in_third = adr;
         break;
      }
      else
         fill.push_back(adr);
   }
   REQUIRE(fill.size() > 900);
   // The header of the second object is zeroed: its size reads 0.
   {
      auto lock = ses->lock();
      std::memset(const_cast<sal::alloc_header*>(a.resolve(broken).first), 0,
                  sizeof(sal::alloc_header));
   }
   ses->sync(sal::sync_type::none);
   for (auto adr : fill)
      ses->release(adr);
   // (both closed and the compactor's to take, with the fill counted as freed)
   REQUIRE(eventually([&] {
      const auto s    = segments(a);
      auto       mine = [&](uint32_t n) {
         return (s[n].flags & ~uint32_t(meta::pinned)) == meta::read_only;
      };
      return mine(seg) && mine(second) &&
             uint64_t(s[seg].freed) + s[second].freed >= fill.size() * uint64_t(object_bytes);
   }));

   // The compactor takes both (1 MiB is enough). Of the first it moves the first
   // object and sets the segment aside at the second; the other it empties.
   a.start_background_threads();
   REQUIRE(eventually([&] {
      return (segments(a)[seg].flags & meta::pending) != 0 &&
             segment_of(a, *ses, in_second) != second &&
             a.health().compactor_bytes_copied >= 2 * uint64_t(object_bytes);
   }));
   CHECK(segment_of(a, *ses, first) != seg);
   CHECK(segment_of(a, *ses, last) == seg);
   CHECK(a.health().compactor_bytes_copied == 2 * uint64_t(object_bytes));

   // The stop a close makes returns. (It is the thread's join that waited for ever.)
   a.stop_background_threads();
   CHECK((segments(a)[seg].flags & ~uint32_t(meta::pinned)) ==
         (meta::read_only | meta::pending));
   CHECK(segment_of(a, *ses, last) == seg);

   ses->release(first);
   ses->release(last);
   ses->release(in_second);
   ses->release(in_third);
}

// ── gofractally/psitri#68: what the compactor's own copies leave unused ─────────────
namespace
{
   // Large objects, three to a segment: 5 MiB at the end of each segment hold
   // nothing, because a fourth does not fit.
   constexpr uint32_t large_bytes = 9u << 20;
   using by_segment_t = std::map<uint32_t, std::vector<sal::ptr_address>>;
   struct large
   {
      by_segment_t whole;         // the objects of the segments that are full
      uint32_t     active = ~0u;  // the writer's own segment, with one object in it
      sal::ptr_address in_active{};
      uint64_t     one = 0;       // what one object takes in a segment
   };
   // Fills `whole` segments with objects of 9 MiB and starts one more.
   large fill_large(sal::allocator& a, sal::allocator_session& ses, uint32_t whole)
   {
      large out;
      for (;;)
      {
         const sal::ptr_address adr = ses.alloc<cs_node>(large_bytes, sal::alloc_hint{});
         const uint32_t         seg = segment_of(a, ses, adr);
         out.whole[seg].push_back(adr);
         if (out.whole.size() == whole + 1)
         {
            out.active    = seg;
            out.in_active = adr;
            break;
         }
      }
      out.one = end_of(a, ses, out.whole.begin()->second.front()).second;
      ses.sync(sal::sync_type::none);
      out.whole.erase(out.active);
      for (auto& [seg, objs] : out.whole)
         REQUIRE(objs.size() == 3);
      return out;
   }
   // The compactor has copied `bytes` in all, and half a second later it has not
   // copied one more.
   bool copied_and_no_more(const sal::allocator& a, uint64_t bytes)
   {
      if (eventually([&] { return a.health().compactor_bytes_copied >= bytes; }))
         std::this_thread::sleep_for(std::chrono::milliseconds(500));
      const uint64_t copied = a.health().compactor_bytes_copied;
      if (copied == bytes)
         return true;
      // (A pass that is refused a segment for its copies leaves its source for a
      // later pass, and what is left need not hold a segment's worth by itself: the
      // counts of these cases assume that no pass was refused one.)
      UNSCOPED_INFO("copied " << copied << " of " << bytes
                              << "; passes that were refused a segment since the open: "
                              << a.storage().background_deferrals);
      return false;
   }
   bool compactors_to_take(const sal::allocator& a, uint32_t seg)
   {
      return (segments(a)[seg].flags & ~uint32_t(meta::pinned)) == meta::read_only;
   }
}  // namespace

// A segment the compactor has filled holds freed space of the compactor's own making:
// the header that ends each pass, and the end no object fitted in. Moving the segment
// leaves the same in the next one. Counted as dead space it sent the pass round again
// for as long as the store was open: eight segments of three 9 MiB objects, with a
// threshold of 4 MiB, were copied over and over, 12 GiB a second in the Rust engine.
TEST_CASE("what its own copies left unused does not send the compactor round again",
          "[sal][compaction][settings][left]")
{
   temp_store     dir("left_by_copies");
   sal::allocator a(dir.path, config(4, 4), false);
   a.register_type_ops<cs_node>();
   a.start_background_threads();
   a.stop_compactor_thread();
   auto ses = a.create_session();
   auto f   = fill_large(a, *ses, 8);

   const uint64_t one  = f.one;
   const uint32_t tail = uint32_t(sal::wholly_freed_bytes - 3 * one);
   REQUIRE(tail >= 4 * MiB);
   REQUIRE(tail < 6 * MiB);
   // What the writer left at the end of its segments counts, as it did: all eight
   // qualify, and they hold more than a segment between them.
   std::vector<sal::ptr_address> objects;
   for (auto& [seg, objs] : f.whole)
   {
      REQUIRE(eventually([&] { return compactors_to_take(a, seg); }));
      CHECK(segments(a)[seg].freed == tail);
      CHECK(a.segment_freed_to_gain(sal::segment_number(seg)) == tail);
      objects.insert(objects.end(), objs.begin(), objs.end());
   }
   CHECK(a.health().segments_compactable == 8);

   // The compactor moves them, once: 24 objects.
   a.start_background_threads();
   REQUIRE(copied_and_no_more(a, 24 * one));
   auto moved = where_now(a, *ses, objects);
   // The segments it filled and closed (some of them the very segments it had
   // emptied a moment before): their freed space is what it was when the writer had
   // filled them, to the byte, and none of it is to be gained.
   std::vector<uint32_t> closed;
   for (auto& [seg, objs] : moved)
      if (compactors_to_take(a, seg))
         closed.push_back(seg);
   REQUIRE(closed.size() >= 7);
   for (auto seg : closed)
   {
      INFO("segment " << seg);
      CHECK(moved[seg].size() == 3);
      CHECK(segments(a)[seg].freed == tail);
      CHECK(a.segment_freed_to_gain(sal::segment_number(seg)) == 0);
   }
   CHECK(a.health().segments_compactable == 0);
   CHECK(a.health().reclaimable_bytes >= closed.size() * uint64_t(tail));

   // What dies in such a segment counts as it always did. One object of each of
   // four of them: 9 MiB each, a segment and more between them. The four are moved:
   // the eight objects left in them, and no more.
   for (uint32_t i = 0; i < 4; ++i)
   {
      ses->release(moved[closed[i]].back());
      moved[closed[i]].pop_back();
   }
   REQUIRE(copied_and_no_more(a, (24 + 8) * one));

   // And a segment of the compactor's in which everything has died comes back
   // whole, by itself, with nothing copied: its freed space is the whole segment
   // again, the end no object fitted in with it.
   const uint32_t whole = closed[4];
   for (auto adr : moved[whole])
      ses->release(adr);
   moved.erase(whole);
   REQUIRE(eventually([&] { return !compactors_to_take(a, whole); }));
   a.stop_compactor_thread();
   CHECK(a.health().compactor_bytes_copied == (24 + 8) * one);

   // The end of the segment the compactor's session was filling when it ended is
   // not what a copy leaves again: nothing was refused there, and moving the little
   // the segment holds gives the rest back. It is to be gained (but for the headers
   // that ended the session's passes: a grain each, or with page protection the
   // rest of their page). Two of the eight objects are in it.
   std::vector<sal::ptr_address> left;
   for (auto& [seg, objs] : moved)
      left.insert(left.end(), objs.begin(), objs.end());
   uint32_t ended_in = ~0u;
   for (auto& [seg, objs] : where_now(a, *ses, left))
      if (objs.size() == 2)
         ended_in = seg;
   REQUIRE(ended_in != ~0u);
   REQUIRE(eventually([&] { return compactors_to_take(a, ended_in); }));
   {
      const uint32_t freed   = segments(a)[ended_in].freed;
      const uint32_t to_gain = a.segment_freed_to_gain(sal::segment_number(ended_in));
      INFO(to_gain << " of " << freed);
      CHECK(freed == sal::wholly_freed_bytes - 2 * one);
      CHECK(to_gain < freed);
      CHECK(freed - to_gain <= 64 * 1024);
   }

   // A segment that comes back is nobody's: the next to fill it starts a new count.
   // The writer fills one the compactor had filled; what it leaves at the end is the
   // writer's, and counts.
   const std::vector<uint32_t>   was_the_compactors(closed.begin(), closed.begin() + 5);
   std::map<uint32_t, uint32_t>  mine;
   std::vector<sal::ptr_address> more;
   uint32_t                      again = ~0u;
   for (int i = 0; i < 80 && again == ~0u; ++i)
   {
      more.push_back(ses->alloc<cs_node>(large_bytes, sal::alloc_hint{}));
      const uint32_t seg = segment_of(a, *ses, more.back());
      ++mine[seg];
      // (closed by the object that did not fit in it)
      for (auto c : was_the_compactors)
         if (c != seg && mine.count(c) && mine[c] == 3)
            again = c;
   }
   REQUIRE(again != ~0u);
   ses->sync(sal::sync_type::none);
   REQUIRE(eventually([&] { return compactors_to_take(a, again); }));
   CHECK(segments(a)[again].freed == tail);
   CHECK(a.segment_freed_to_gain(sal::segment_number(again)) == tail);

   for (auto adr : more)
      ses->release(adr);
   for (auto adr : left)
      ses->release(adr);
   ses->release(f.in_active);
}

// The same on a store that cannot grow, where the thresholds do not apply and a
// segment's worth of freed space between the 64 deadest segments is enough: every
// segment the compactor had filled was among them at the next pass, and the pass never
// ended (up to 15 GiB a second on a store of 4 GiB).
TEST_CASE("on a store that cannot grow the pass over the deadest ends",
          "[sal][compaction][settings][full][left]")
{
   temp_store     dir("left_by_copies_full");
   sal::allocator a(dir.path, config(32, 32), false);
   a.register_type_ops<cs_node>();
   a.start_background_threads();
   a.stop_compactor_thread();
   auto ses = a.create_session();
   auto f   = fill_large(a, *ses, 8);
   REQUIRE(settles_at([&] { return a.storage().available_segments; }, a.spare_segment_level()));

   a.testing_set_free_disk_space(0);  // the disk is full, from now on

   // The writer goes on until it needs a segment that would come out of the reserve.
   std::vector<sal::ptr_address> objects;
   for (auto& [seg, objs] : f.whole)
      objects.insert(objects.end(), objs.begin(), objs.end());
   objects.push_back(f.in_active);
   bool refused = false;
   try
   {
      for (int i = 0; i < 64; ++i)
         objects.push_back(ses->alloc<cs_node>(large_bytes, sal::alloc_hint{}));
   }
   catch (const sal::storage_full&)
   {
      refused = true;
   }
   REQUIRE(refused);
   ses->sync(sal::sync_type::none);
   REQUIRE(eventually([&] { return a.health().cannot_grow; }));
   const uint64_t one  = f.one;
   const uint32_t tail = uint32_t(sal::wholly_freed_bytes - 3 * one);

   // No segment qualifies by the thresholds (32 MiB). Every segment the writer has
   // filled holds the 5 MiB at its end: they are among the deadest, with more than a
   // segment between them.
   uint64_t in_closed = 0;
   uint32_t closed_before = 0;
   {
      const auto at = where_now(a, *ses, objects);
      REQUIRE(eventually([&] {
         uint32_t n = 0;
         for (auto& [seg, objs] : at)
            n += compactors_to_take(a, seg);
         return n + 1 == at.size();  // all but the one the writer is in
      }));
      for (auto& [seg, objs] : at)
         if (compactors_to_take(a, seg))
         {
            CHECK(segments(a)[seg].freed == tail);
            in_closed += objs.size();
            ++closed_before;
         }
   }
   REQUIRE(closed_before >= 8);
   CHECK(a.health().segments_compactable == closed_before);
   const uint64_t size = a.health().store_bytes;

   // The compactor moves them, once. Nothing is gained, and it stops.
   a.start_background_threads();
   REQUIRE(copied_and_no_more(a, in_closed * one));
   CHECK(a.health().segments_compactable == 0);
   CHECK(a.health().store_bytes == size);
   auto                  moved = where_now(a, *ses, objects);
   std::vector<uint32_t> closed;
   for (auto& [seg, objs] : moved)
      if (compactors_to_take(a, seg) && objs.size() == 3)
         closed.push_back(seg);
   REQUIRE(closed.size() >= 4);
   for (auto seg : closed)
   {
      INFO("segment " << seg);
      CHECK(segments(a)[seg].freed == tail);
      CHECK(a.segment_freed_to_gain(sal::segment_number(seg)) == 0);
   }

   // A writer that frees something is served as before: one object of each of four
   // segments, a segment and more between them. The eight objects left in those four
   // are moved, and no more.
   std::vector<sal::ptr_address> released;
   for (uint32_t i = 0; i < 4; ++i)
   {
      released.push_back(moved[closed[i]].back());
      ses->release(released.back());
   }
   REQUIRE(copied_and_no_more(a, (in_closed + 8) * one));
   a.stop_compactor_thread();
   CHECK(a.health().store_bytes == size);

   for (auto adr : objects)
      if (std::find(released.begin(), released.end(), adr) == released.end())
         ses->release(adr);
}

// And what a copy would not leave again is not recorded. An end of half a segment or
// more is of that kind: an object of more than half a segment was refused there, and
// the little that lies before the end fits into the room another segment has.
// Recorded, the end was kept for as long as anything before it lived: 14 MiB of small
// objects, closed by one of 20 MiB, held 18 MiB that a copy of 14 gives back.
TEST_CASE("an end larger than what lies before it is to be gained",
          "[sal][compaction][settings][left]")
{
   temp_store     dir("left_by_copies_large_end");
   sal::allocator a(dir.path, config(4, 4), false);
   a.register_type_ops<cs_node>();
   a.start_background_threads();
   a.stop_compactor_thread();
   auto ses = a.create_session();

   // Five segments of the writer's with 31 MiB in each: what is to stay, and last a
   // filler that dies when the segment is to be moved. A sixth is open. (MiB)
   const std::vector<std::vector<uint32_t>> sizes = {{12, 19}, {1, 30}, {1, 20, 10},
                                                     {1, 30},  {1, 30}, {1}};
   std::vector<std::vector<sal::ptr_address>> written;
   for (auto& segment : sizes)
   {
      written.emplace_back();
      for (auto mib : segment)
         written.back().push_back(ses->alloc<cs_node>(mib << 20, sal::alloc_hint{}));
   }
   ses->sync(sal::sync_type::none);
   std::vector<uint32_t> at;
   for (auto& objs : written)
   {
      const uint32_t seg = segment_of(a, *ses, objs.front());
      for (auto adr : objs)
         REQUIRE(segment_of(a, *ses, adr) == seg);
      REQUIRE(std::find(at.begin(), at.end(), seg) == at.end());
      at.push_back(seg);
   }
   auto takes = [&](sal::ptr_address adr) { return uint64_t(end_of(a, *ses, adr).second); };
   const sal::ptr_address small = written[0][0], filler_1 = written[0][1];
   const sal::ptr_address tiny_2 = written[1][0], filler_2 = written[1][1];
   const sal::ptr_address tiny_3 = written[2][0], big = written[2][1], filler_3 = written[2][2];
   const sal::ptr_address tiny_4 = written[3][0], filler_4 = written[3][1];
   const sal::ptr_address tiny_5 = written[4][0], filler_5 = written[4][1];
   // (what the writer left at the end of each, 1 MiB, is under the threshold)
   for (uint32_t i = 0; i < 5; ++i)
      REQUIRE(eventually([&] { return compactors_to_take(a, at[i]); }));
   CHECK(a.health().segments_compactable == 0);
   a.start_background_threads();

   // The first two are moved: the compactor's segment holds 13 MiB.
   uint64_t copied = takes(small) + takes(tiny_2);
   ses->release(filler_1);
   ses->release(filler_2);
   REQUIRE(copied_and_no_more(a, copied));
   const uint32_t filling = segment_of(a, *ses, small);
   CHECK(segment_of(a, *ses, tiny_2) == filling);

   // The next two, in whichever order: the small object of the third still fits, the
   // large one behind it does not, and closes the segment on an end of 17 MiB or more.
   copied += takes(tiny_3) + takes(big) + takes(tiny_4);
   ses->release(filler_3);
   ses->release(filler_4);
   REQUIRE(copied_and_no_more(a, copied));
   CHECK(segment_of(a, *ses, small) == filling);
   CHECK(segment_of(a, *ses, tiny_3) == filling);
   const uint32_t big_in = segment_of(a, *ses, big);
   CHECK(big_in != filling);
   uint64_t holds = 0;
   for (auto adr : {small, tiny_2, tiny_3, tiny_4})
      if (segment_of(a, *ses, adr) == filling)
         holds += takes(adr);
   REQUIRE(eventually([&] { return compactors_to_take(a, filling); }));
   // The end is freed space like any other: to be gained, all of it (the segment's
   // freed space but for the headers that ended the passes: a grain each, or with
   // page protection the rest of their page).
   {
      const uint32_t freed   = segments(a)[filling].freed;
      const uint32_t to_gain = a.segment_freed_to_gain(sal::segment_number(filling));
      INFO(to_gain << " of " << freed << ", " << holds << " before the end");
      CHECK(freed >= sal::segment_size / 2);
      CHECK(holds < sal::segment_size / 2);
      CHECK(to_gain < freed);
      CHECK(freed - to_gain <= 64 * 1024);
   }
   // One such segment does not give a segment back, and waits.
   CHECK(a.health().segments_compactable == 1);

   // With a second that qualifies it is moved, and its end comes back.
   copied += takes(tiny_5) + holds;
   ses->release(filler_5);
   REQUIRE(copied_and_no_more(a, copied));
   CHECK(segment_of(a, *ses, small) != filling);
   // (the large object was not brought past a second time)
   CHECK(segment_of(a, *ses, big) == big_in);
   a.stop_compactor_thread();

   for (auto adr : {small, tiny_2, tiny_3, big, tiny_4, tiny_5, written[5][0]})
      ses->release(adr);
}
