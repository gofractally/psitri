// Keys that branch at every byte.
//
// The set a^i b for every i < n, with a^n, has a key of every length up to n
// and is n levels deep wherever keys are kept by their bytes: among the
// changes a transaction keeps aside, and in a tree. Each case here holds one
// of the two, or one through the other, against a std::map: by point reads, by
// both bounds at every key and at the keys between (with a step each way from
// the bound), and by a walk each way.
//
// n is 128, 129 and 1,024. At 129 levels the changes kept aside once ran out
// of room for the path to a key and wrote on past it (gofractally/psitri#59);
// 1,024 bytes is the longest key there is. The Rust side holds the same cases
// (rust/psitri/tests/deep_keys.rs).
//
// Each case is one test for an engine and a depth, so that one can be run or
// timed alone.

#include <psitri/api.hpp>
#include <psitri/transactions.hpp>

#include <catch2/catch_template_test_macros.hpp>
#include <catch2/catch_test_macros.hpp>
#include <catch2/generators/catch_generators.hpp>

#include <algorithm>
#include <cstdlib>
#include <filesystem>
#include <iterator>
#include <map>
#include <optional>
#include <random>
#include <string>
#include <vector>

namespace
{
   struct temporary_directory
   {
      std::filesystem::path path;
      temporary_directory()
      {
         std::string pattern =
             (std::filesystem::temp_directory_path() / "psitri-deep-XXXXXX").string();
         auto* result = ::mkdtemp(pattern.data());
         if (!result)
            throw std::runtime_error("mkdtemp failed");
         path = result;
      }
      ~temporary_directory()
      {
         std::error_code ignored;
         std::filesystem::remove_all(path, ignored);
      }
   };

   template <psitri::engine E>
   typename E::config config()
   {
      typename E::config cfg;
      cfg.sync_mode = psitri::sync_mode::none;
      if constexpr (std::same_as<E, psitri::small_engine>)
         cfg.max_segments = 32;
      else
         cfg.max_pinned_cache_size_mb = 128;
      return cfg;
   }

   using model = std::map<std::string, std::string, std::less<>>;

   // b, ab, aab, ..., a^(n-1) b, and a^n: in the order asked for
   // (0: the shortest first, 1: the deepest first, 2: shuffled)
   std::vector<std::string> branching_keys(std::size_t n, int order = 0)
   {
      std::vector<std::string> keys;
      for (std::size_t i = 0; i < n; ++i)
         keys.push_back(std::string(i, 'a') + 'b');
      keys.push_back(std::string(n, 'a'));
      if (order == 1)
         std::reverse(keys.begin(), keys.end());
      else if (order == 2)
         std::shuffle(keys.begin(), keys.end(), std::mt19937(unsigned(n)));
      return keys;
   }

   // Every key of the set and every key between two of them (a^i, which is in
   // the set for i = n alone), with one that parts from the set half way down
   // and one above them all
   std::vector<std::string> probes_of(std::size_t n)
   {
      auto probes = branching_keys(n);
      for (std::size_t i = 0; i < n; ++i)
         probes.push_back(std::string(i, 'a'));
      probes.push_back(std::string(n / 2, 'a') + "ab");
      probes.push_back("c");
      return probes;
   }

   std::string value_of(std::string_view key, int round)
   {
      return std::to_string(round) + "/" + std::to_string(key.size());
   }

   std::string name_of(std::string_view key)
   {
      const auto as = key.find_first_not_of('a');
      return "a^" + std::to_string(as == key.npos ? key.size() : as) +
             std::string(as == key.npos ? "" : key.substr(as));
   }

   // `reads` is anything with get<std::string>(key) and snapshot_cursor(): a
   // transaction of any kind, or a root.
   template <class Reads>
   void require_same(Reads&& reads, const model& expected, const std::vector<std::string>& probes)
   {
      std::string wrong;  // the first read that differs
      const auto  differs = [&](bool it_does, const char* what, const std::string& probe)
      {
         if (it_does && wrong.empty())
            wrong = std::string(what) + " at " + name_of(probe);
      };
      auto cursor = reads.snapshot_cursor();
      for (const auto& probe : probes)
      {
         const auto found = expected.find(probe);
         differs(reads.template get<std::string>(probe) !=
                     (found == expected.end() ? std::nullopt : std::optional<std::string>{found->second}),
                 "a point read", probe);

         // The first key at or after, and a step each way from it
         const auto at = expected.lower_bound(probe);
         if (cursor.lower_bound(probe) != (at != expected.end()))
            differs(true, "whether a key is at or after", probe);
         else if (at != expected.end())
         {
            differs(cursor.key() != at->first, "the key at or after", probe);
            differs(cursor.template value<std::string>() != std::optional<std::string>{at->second},
                    "the value at or after", probe);
            const auto after = std::next(at);
            if (cursor.next() != (after != expected.end()))
               differs(true, "whether a key follows the one at or after", probe);
            else if (after != expected.end())
               differs(cursor.key() != after->first, "the key that follows the one at or after", probe);
            if (cursor.lower_bound(probe))
            {
               if (cursor.prev() != (at != expected.begin()))
                  differs(true, "whether a key is before the one at or after", probe);
               else if (at != expected.begin())
                  differs(cursor.key() != std::prev(at)->first, "the key before the one at or after", probe);
            }
         }

         // The last key at or before
         const auto above = expected.upper_bound(probe);
         if (cursor.upper_bound(probe) != (above != expected.begin()))
            differs(true, "whether a key is at or before", probe);
         else if (above != expected.begin())
         {
            differs(cursor.key() != std::prev(above)->first, "the key at or before", probe);
            const auto before = std::prev(above);
            if (cursor.prev() != (before != expected.begin()))
               differs(true, "whether a key is before the one at or before", probe);
            else if (before != expected.begin())
               differs(cursor.key() != std::prev(before)->first, "the key before the one at or before",
                       probe);
         }
      }
      REQUIRE(wrong == "");

      auto it = expected.begin();
      for (bool more = cursor.seek_begin(); more; more = cursor.next(), ++it)
      {
         REQUIRE(it != expected.end());
         REQUIRE(cursor.key() == it->first);
         REQUIRE(cursor.template value<std::string>() == std::optional<std::string>{it->second});
      }
      REQUIRE(it == expected.end());
      auto rit = expected.rbegin();
      for (bool more = cursor.seek_last(); more; more = cursor.prev(), ++rit)
      {
         REQUIRE(rit != expected.rend());
         REQUIRE(cursor.key() == rit->first);
         REQUIRE(cursor.template value<std::string>() == std::optional<std::string>{rit->second});
      }
      REQUIRE(rit == expected.rend());
   }

   template <class Tx>
   void put_keys(Tx& tx, model& expected, const std::vector<std::string>& keys, int round,
                 std::size_t step = 1, std::size_t from = 0)
   {
      for (std::size_t i = from; i < keys.size(); i += step)
      {
         const auto value = value_of(keys[i], round);
         tx.upsert(keys[i], value);
         expected[keys[i]] = value;
      }
   }

   template <class Tx>
   void remove_keys(Tx& tx, model& expected, const std::vector<std::string>& keys, std::size_t step,
                    std::size_t from = 0)
   {
      for (std::size_t i = from; i < keys.size(); i += step)
         REQUIRE(tx.remove(keys[i]) == (expected.erase(keys[i]) ? 0 : -1));
   }

   // Put, put again, removal over it (the deepest key, and every third), put
   // back: with every read held to the model after each.
   template <class Tx>
   void put_and_remove(Tx& tx, model& expected, std::size_t n, int order)
   {
      const auto        keys   = branching_keys(n, order);
      const auto        probes = probes_of(n);
      const std::string deepest(n, 'a');

      put_keys(tx, expected, keys, 1);
      require_same(tx, expected, probes);
      put_keys(tx, expected, keys, 2);
      require_same(tx, expected, probes);
      REQUIRE(tx.remove(deepest) == 0);
      REQUIRE(tx.remove(deepest) == -1);
      expected.erase(deepest);
      require_same(tx, expected, probes);
      remove_keys(tx, expected, keys, 3);
      require_same(tx, expected, probes);
      put_keys(tx, expected, keys, 3, 2);
      require_same(tx, expected, probes);
   }
}  // namespace

// (engine, levels)
#define DEEP_KEYS_ENGINES_AND_LEVELS                                                           \
   (psitri::small_engine, 128), (psitri::small_engine, 129), (psitri::small_engine, 1024),     \
       (psitri::big_engine, 128), (psitri::big_engine, 129), (psitri::big_engine, 1024)
// The cases that read a tree leave the small engine out at 1,024 levels: its
// step back from a key costs from a tenth of a millisecond to milliseconds
// there (microseconds for its other reads, and for every read of the big
// engine), and with a step back at every key one such test takes minutes.
#define DEEP_KEYS_ENGINES_AND_LEVELS_IN_A_TREE                                                 \
   (psitri::small_engine, 128), (psitri::small_engine, 129), (psitri::big_engine, 128),        \
       (psitri::big_engine, 129), (psitri::big_engine, 1024)

TEMPLATE_TEST_CASE_SIG("Deep keys: among the changes a transaction keeps aside",
                       "[api][transactions][deep-keys]",
                       ((typename E, std::size_t n), E, n),
                       DEEP_KEYS_ENGINES_AND_LEVELS)
{
   using DB = psitri::database_for<E>;
   const int order = GENERATE(0, 1, 2);
   CAPTURE(order);

   temporary_directory temp;
   auto                db = DB::open(temp.path / "db", psitri::open_mode::create_only, config<E>());
   auto                writer = db->start_write_session();

   // Over a root with nothing in it: every key is one of the changes
   psitri::transient_transaction tx(writer->get_root(1));
   model                         expected;
   put_and_remove(tx, expected, n, order);
   require_same(writer->get_root(1), model{}, probes_of(n));
}

TEMPLATE_TEST_CASE_SIG("Deep keys: in a tree",
                       "[api][transactions][deep-keys]",
                       ((typename E, std::size_t n), E, n),
                       DEEP_KEYS_ENGINES_AND_LEVELS_IN_A_TREE)
{
   using DB = psitri::database_for<E>;
   const int order = GENERATE(0, 1, 2);
   CAPTURE(order);

   temporary_directory temp;
   auto                db = DB::open(temp.path / "db", psitri::open_mode::create_only, config<E>());
   auto                writer = db->start_write_session();
   const auto          probes = probes_of(n);
   model               expected;
   {
      // The engine's own transaction, which writes into the tree as it goes
      auto tx = writer->start_transaction(1);
      put_and_remove(tx, expected, n, order);
      tx.commit();
   }
   require_same(writer->get_root(1), expected, probes);
   {
      auto tx = writer->start_transaction(1);
      put_keys(tx, expected, branching_keys(n, order), 4);
      require_same(tx, expected, probes);
      tx.commit();
   }
   require_same(writer->get_root(1), expected, probes);
   {
      auto       tx       = writer->start_transaction(1);
      auto       emptied  = expected;
      const auto all_keys = branching_keys(n, order);
      remove_keys(tx, emptied, all_keys, 1);
      REQUIRE(emptied.empty());
      require_same(tx, emptied, probes);
      tx.abort();
   }
   require_same(writer->get_root(1), expected, probes);
}

TEMPLATE_TEST_CASE_SIG("Deep keys: in a tree and through the changes a transaction keeps aside",
                       "[api][transactions][deep-keys]",
                       ((typename E, std::size_t n), E, n),
                       DEEP_KEYS_ENGINES_AND_LEVELS_IN_A_TREE)
{
   using DB = psitri::database_for<E>;
   const int order = GENERATE(0, 1, 2);
   CAPTURE(order);

   temporary_directory temp;
   auto                db = DB::open(temp.path / "db", psitri::open_mode::create_only, config<E>());
   auto                writer = db->start_write_session();
   const auto          keys   = branching_keys(n, order);
   const auto          probes = probes_of(n);
   const std::string   deepest(n, 'a');
   model               committed;
   {
      // Every other key is in the tree
      auto tx = writer->start_transaction(1);
      put_keys(tx, committed, keys, 1, 2);
      tx.upsert(deepest, "the deepest");
      committed[deepest] = "the deepest";
      tx.commit();
   }
   {
      // Over it: the other keys put, the tree's put again, removals of both
      psitri::delta_transaction<E> tx(*writer, 1);
      auto                         expected = committed;
      require_same(tx, expected, probes);
      put_keys(tx, expected, keys, 2, 2, 1);
      require_same(tx, expected, probes);
      put_keys(tx, expected, keys, 3, 4);
      REQUIRE(tx.remove(deepest) == 0);
      expected.erase(deepest);
      require_same(tx, expected, probes);
      remove_keys(tx, expected, keys, 3);
      require_same(tx, expected, probes);

      // A savepoint: everything removed, and that taken back
      const auto point   = tx.save();
      auto       emptied = expected;
      remove_keys(tx, emptied, keys, 1);
      REQUIRE(emptied.empty());
      require_same(tx, emptied, probes);
      tx.rollback(point);
      require_same(tx, expected, probes);

      // The tree is as it was until the changes are written into it...
      require_same(writer->get_root(1), committed, probes);
      tx.commit();
      committed = std::move(expected);
   }
   // ...and has all of them after: what was read is what was written
   require_same(writer->get_root(1), committed, probes);
   {
      // A transaction that is dropped leaves nothing
      psitri::delta_transaction<E> tx(*writer, 1);
      auto                         expected = committed;
      put_keys(tx, expected, keys, 5);
      require_same(tx, expected, probes);
      tx.abort();
   }
   require_same(writer->get_root(1), committed, probes);
}

TEMPLATE_TEST_CASE_SIG("Deep keys: one transaction of a block after another and each folded into the block",
                       "[api][transactions][deep-keys]",
                       ((typename E, std::size_t n), E, n),
                       DEEP_KEYS_ENGINES_AND_LEVELS_IN_A_TREE)
{
   using DB = psitri::database_for<E>;
   const int order = GENERATE(0, 1, 2);
   CAPTURE(order);

   temporary_directory temp;
   auto                db = DB::open(temp.path / "db", psitri::open_mode::create_only, config<E>());
   auto                writer = db->start_write_session();
   const auto          keys   = branching_keys(n, order);
   const auto          probes = probes_of(n);
   const std::string   deepest(n, 'a');
   model               committed;
   {
      // A third of the keys are in the tree
      auto tx = writer->start_transaction(1);
      put_keys(tx, committed, keys, 1, 3);
      tx.commit();
   }

   // The block keeps its changes aside over the tree; a transaction keeps its
   // own aside over the block so far, and they are folded into the block's
   // or dropped. No one transaction of the block makes the set as deep as it
   // gets: the block does.
   psitri::delta_transaction<E> block(*writer, 1);
   struct block_so_far
   {
      psitri::delta_transaction<E>* block;
      auto snapshot_cursor() const { return block->snapshot_cursor(); }
   };
   model expected = committed;
   for (int part = 1; part <= 4; ++part)
   {
      psitri::transient_transaction tx(block_so_far{&block});
      model                         inner = expected;
      if (part == 1)
         put_keys(tx, inner, keys, 2, 3, 1);  // another third
      else if (part == 2)
      {
         put_keys(tx, inner, keys, 3, 3, 2);  // the last third, and the deepest
         tx.upsert(deepest, "the deepest");
         inner[deepest] = "the deepest";
      }
      else if (part == 3)
         remove_keys(tx, inner, keys, 1);  // a transaction that fails: nothing of it remains
      else
      {
         put_keys(tx, inner, keys, 4, 5);  // put again, and removal over it
         REQUIRE(tx.remove(deepest) == 0);
         inner.erase(deepest);
         remove_keys(tx, inner, keys, 7, 3);
      }
      require_same(tx, inner, probes);
      if (part == 3)
         continue;
      tx.apply_to(block);
      expected = std::move(inner);
      require_same(block, expected, probes);
   }
   require_same(writer->get_root(1), committed, probes);  // nothing of the block is in the tree yet
   block.commit();
   require_same(writer->get_root(1), expected, probes);
}
