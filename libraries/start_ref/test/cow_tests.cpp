// COW correctness: privatize-then-mutate over the verbatim hkv tree (SPEC §2.7,
// §7, §9). Generational snapshots must stay bit-stable while the live tree
// mutates; releasing snapshots cascades old versions back to the arena; at the
// end the arena drains to exactly empty (no leak, no double free).
#include <psitri_test/scratch.hpp>
#include <catch2/catch_test_macros.hpp>

#include <cstdint>
#include <filesystem>
#include <map>
#include <random>
#include <string>

#include <start_ref/hkv/tree.hpp>
#include <start_ref/tree_alloc.hpp>

using namespace start_ref;
namespace fs = std::filesystem;

using tree_t =
    start_ref::hkv::kv_tree<std::string_view, uint64_t, start_ref::hkv::mode::none, part_alloc<uint64_t>>;
using oracle_t = std::map<std::string, uint64_t>;

namespace
{
   fs::path tmp_dir(const char* tag)
   {
      static std::mt19937_64 rng(std::random_device{}());
      auto p = psitri_test::scratch() /
               (std::string("part_cow_") + tag + "_" + std::to_string(rng()));
      fs::remove_all(p);
      return p;
   }

   void verify_exact(tree_t& t, const oracle_t& o)
   {
      uint64_t out = 0;
      for (auto& [k, v] : o)
      {
         REQUIRE(t.find(std::string_view(k), out));
         REQUIRE(out == v);
      }
      auto oit = o.begin();
      for (auto it = t.begin(); it != t.end(); ++it, ++oit)
      {
         REQUIRE(oit != o.end());
         REQUIRE((*it).first == oit->first);
         REQUIRE((*it).second == oit->second);
      }
      REQUIRE(oit == o.end());
   }

}  // namespace

TEST_CASE("snapshots stay stable across COW mutation; releases drain exactly")
{
   arena_config c;
   c.dir = tmp_dir("gen");
   arena a(c);
   {
      auto   ses = a.start_session();
      auto   tx  = ses.start_transaction(0);
      tree_t t{part_alloc<uint64_t>(&ses)};

      std::mt19937_64          rng(123);
      std::vector<std::string> keys;
      for (int i = 0; i < 8000; ++i)
      {
         const uint64_t r = rng();
         keys.emplace_back(reinterpret_cast<const char*>(&r), 8);
      }
      for (int i = 0; i < 8000; ++i)
         keys.push_back("acct/" + std::to_string(rng() % 50000));

      // gen 0
      oracle_t o0;
      uint64_t v = 1;
      for (auto& k : keys)
      {
         t.cow_insert(std::string_view(k), v);
         o0[k] = v;
         ++v;
      }
      auto r0 = t.root_handle();
      REQUIRE(t.cow_retain(r0));  // snapshot 0 pinned

      // gen 1: overwrite half, add fresh keys
      oracle_t o1 = o0;
      size_t   n  = 0;
      for (auto& k : keys)
      {
         if (++n % 2)
            continue;
         t.cow_insert(std::string_view(k), v);
         o1[k] = v;
         ++v;
      }
      for (int i = 0; i < 2000; ++i)
      {
         std::string k = "fresh/" + std::to_string(i);
         t.cow_insert(std::string_view(k), v);
         o1[k] = v;
         ++v;
      }
      auto r1 = t.root_handle();
      REQUIRE(r1.raw() != r0.raw());  // the root was path-copied
      REQUIRE(t.cow_retain(r1));      // snapshot 1 pinned

      // gen 2: more churn on top
      oracle_t o2 = o1;
      for (int i = 0; i < 2000; ++i)
      {
         std::string k = "acct/" + std::to_string(i * 7 % 50000);
         t.cow_insert(std::string_view(k), v);
         o2[k] = v;
         ++v;
      }

      // Live tree sees gen 2; snapshots see their exact generations.
      verify_exact(t, o2);
      {
         tree_t s0{part_alloc<uint64_t>(&ses)};
         s0.adopt_root(r0);
         verify_exact(s0, o0);
         s0.adopt_root(decltype(r0)::null());
      }
      {
         tree_t s1{part_alloc<uint64_t>(&ses)};
         s1.adopt_root(r1);
         verify_exact(s1, o1);
         s1.adopt_root(decltype(r1)::null());
      }

      // Release snapshot 0: snapshot 1 and live stay intact.
      t.cow_release(r0);
      {
         tree_t s1{part_alloc<uint64_t>(&ses)};
         s1.adopt_root(r1);
         verify_exact(s1, o1);
         s1.adopt_root(decltype(r1)::null());
      }
      verify_exact(t, o2);

      t.cow_release(r1);
      verify_exact(t, o2);
      // tree dtor releases the live root's exclusive nodes via deallocate...
      // but the live root itself carries refcounts now: release it the COW way
      // and hand the dtor an empty tree.
      t.cow_release(t.root_handle());
      t.adopt_root(decltype(r0)::null());
   }
   // Every line came back: no leak, no double free, across all generations.
   uint64_t free_total = 0;
   for (uint32_t s = 0; s < a.num_segments(); ++s)
      free_total += a.freeset_of(s).free_lines();
   REQUIRE(free_total == uint64_t(a.num_segments()) * lines_per_segment);
}

TEST_CASE("cow on an unshared tree degenerates to in-place (no clones)")
{
   arena_config c;
   c.dir = tmp_dir("inplace");
   arena a(c);
   {
      auto   ses = a.start_session();
      auto   tx  = ses.start_transaction(0);
      tree_t t{part_alloc<uint64_t>(&ses)};
      for (int i = 0; i < 5000; ++i)
         t.cow_insert(std::string_view("k" + std::to_string(i)), uint64_t(i));
      const auto allocated_before = a.stats().bytes_allocated.load() + 0;
      const auto root_before      = t.root_handle().raw();
      // Overwrites on a ref-1 path: no privatization, root identity unchanged.
      for (int i = 0; i < 5000; ++i)
         t.cow_insert(std::string_view("k" + std::to_string(i)), uint64_t(i) + 9'000'000);
      REQUIRE(t.root_handle().raw() == root_before);
      (void)allocated_before;
      uint64_t out = 0;
      REQUIRE(t.find(std::string_view("k123"), out));
      REQUIRE(out == 9'000'123);
      t.cow_release(t.root_handle());
      t.adopt_root(decltype(t.root_handle())::null());
   }
   uint64_t free_total = 0;
   for (uint32_t s = 0; s < a.num_segments(); ++s)
      free_total += a.freeset_of(s).free_lines();
   REQUIRE(free_total == uint64_t(a.num_segments()) * lines_per_segment);
}

// gofractally/psitri#31, at the tree itself. A wide router is "implicit": its
// branch lines follow its head. When a later version copies it, the copy is
// "explicit" and retains those very lines, so the original's head count no
// longer says whether its lines are shared. A working tree handed the
// original with one reference to its head must still not write into them.
TEST_CASE("an implicit router whose lines a newer version retains is not written in place")
{
   arena_config c;
   c.dir = tmp_dir("implicit");
   arena a(c);
   {
      auto   ses = a.start_session();
      auto   tx  = ses.start_transaction(0);
      tree_t live{part_alloc<uint64_t>(&ses)};
      auto key = [](int first, int n) {
         std::string k;
         k.push_back(char(first));
         return k + "key" + std::to_string(n);
      };
      for (int n = 0; n < 3; ++n)
         for (int i = 0; i <= 255; ++i)
            live.cow_insert(key((i * 97) % 256, n), uint64_t(1000 + n));
      const auto v1 = live.root_handle();
      REQUIRE(v1.tag() == hkv::detail::K::node_full);  // an implicit 256-way router
      REQUIRE(live.cow_retain(v1));                    // a snapshot of version 1

      // version 2: the root is copied; the copy shares version 1's lines
      live.cow_insert(key(5, 0), uint64_t(2000));
      REQUIRE(live.root_handle().raw() != v1.raw());
      REQUIRE(a.ref(uint32_t(v1.raw() >> 4)) == 1);  // only the snapshot holds version 1's head

      // a second working tree takes over the snapshot's reference and writes
      tree_t old{part_alloc<uint64_t>(&ses)};
      old.adopt_root(v1, 0);
      old.cow_insert(key(150, 1), uint64_t(9999));  // overwrite an existing value
      old.cow_insert(key(150, 7), uint64_t(7777));  // and add a key under the same branch
      uint64_t out = 0;
      REQUIRE(old.find(std::string_view(key(150, 1)), out));
      REQUIRE(out == 9999);

      // version 2 has seen none of it
      REQUIRE(live.find(std::string_view(key(150, 1)), out));
      REQUIRE(out == 1001);
      REQUIRE_FALSE(live.find(std::string_view(key(150, 7)), out));
      REQUIRE(live.find(std::string_view(key(5, 0)), out));
      REQUIRE(out == 2000);
      // and removing through the old version leaves version 2 whole as well
      REQUIRE(old.cow_remove(key(151, 1)));
      REQUIRE(live.find(std::string_view(key(151, 1)), out));
      REQUIRE(out == 1001);

      for (tree_t* t : {&old, &live})
      {
         t->cow_release(t->root_handle());
         t->adopt_root(decltype(v1)::null());
      }
      tx.commit();
   }
   REQUIRE(a.used_bytes() == 0);  // nothing leaked, nothing freed twice
}

// A node of several lines that dies by its last reference going away is
// freed as one run, not as its head and its tail apart. Seen here through the
// reserve, which only takes back a run as long as the one it lent: an
// eight-line key prefix dies, and the eight-line run the reserve was owed is
// repaid by it.
TEST_CASE("a dead node of several lines comes back as one run")
{
   arena_config c;
   c.dir           = tmp_dir("onerun");
   c.max_segments  = 1;
   c.reserve_lines = 1024;
   c.grow_batch    = 1;
   arena a(c);
   {
      auto   ses = a.start_session();
      auto   tx  = ses.start_transaction(0);
      tree_t t{part_alloc<uint64_t>(&ses)};
      const std::string prefix(900, 'p');  // 907 bytes of prefix node: eight lines
      t.cow_insert(prefix + "a", uint64_t(1));
      t.cow_insert(prefix + "b", uint64_t(2));
      // everything else in the arena is taken, one line at a time
      try
      {
         for (;;)
            ses.alloc_lines(1);
      }
      catch (const arena_full&)
      {
      }
      uint32_t before[max_alloc_lines + 1], after[max_alloc_lines + 1];
      {
         auto use = ses.use_reserve();
         try  // every eight-line run the reserve has, flexible and guaranteed
         {
            for (;;)
               ses.alloc_lines(8);
         }
         catch (const arena_full&)
         {
         }
      }
      a.reserve_histogram(before);
      REQUIRE(before[8] == 0);
      REQUIRE(a.reserve_quota(8) >= 1);
      t.cow_release(t.root_handle());  // the tree dies: its prefix node with it
      t.adopt_root(decltype(t.root_handle())::null());
      a.reserve_histogram(after);
      REQUIRE(after[8] == 1);  // repaid with the eight lines, as one run
      tx.commit();
   }
}
