// transaction::commit(sal::sync_type) (the sync of one commit given by the caller)
// and transaction::commit_tree() (the commit hands back the tree it published).
//
// The shape these are for: a chain root written block after block with no flush,
// the tree each commit published stored under a key of a snapshot root, and a
// switch back to an earlier block by setting the chain root to its saved tree.
// The cases are those of the Rust port (rust/psitri/tests/sub_transactions.rs).
#include <psitri_test/scratch.hpp>
#include <catch2/catch_test_macros.hpp>

#include <atomic>
#include <chrono>
#include <cstdio>
#include <filesystem>
#include <map>
#include <optional>
#include <random>
#include <string>
#include <thread>
#include <vector>

#include <unistd.h>

#include <sal_art_ref/engine.hpp>

namespace
{
   using engine = sal_art_ref::radix::engine;
   using tree_t = sal_art_ref::radix::radix_tree::tree;
   using tx_t   = sal_art_ref::radix::radix_tree::transaction;

   struct temp_dir
   {
      std::filesystem::path path;
      explicit temp_dir(const char* name)
          : path(psitri_test::scratch() /
                 (std::string("psitri-commit-") + name + "-" + std::to_string(::getpid())))
      {
         std::filesystem::remove_all(path);
      }
      ~temp_dir() { std::filesystem::remove_all(path); }
   };

   using model_t = std::map<std::string, std::string>;

   std::shared_ptr<engine::database> open(const temp_dir& dir,
                                          sal::open_mode  mode,
                                          sal::sync_type  sync)
   {
      engine::config cfg;
      cfg.sync_mode = sync;
      return engine::database::open(dir.path, mode, cfg);
   }
   std::string key(uint64_t i)
   {
      char buf[16];
      std::snprintf(buf, sizeof(buf), "key-%05llu", static_cast<unsigned long long>(i));
      return buf;
   }
   // some in the page, some outside it
   std::string value(std::mt19937_64& rng)
   {
      const uint64_t len  = rng() % 8 == 0 ? 3000 : 1 + rng() % 40;
      const uint64_t salt = rng();
      std::string    v(len, '\0');
      for (uint64_t i = 0; i < len; ++i)
         v[i] = char(uint8_t((i * 31) ^ salt));
      return v;
   }
   template <class Cursor>
   model_t walk(Cursor c)
   {
      model_t out;
      for (bool ok = c.seek_begin(); ok; ok = c.next())
         out[std::string(c.key())] = c.template value<std::string>().value();
      return out;
   }
   model_t contents(tx_t& tx) { return walk(tx.snapshot_cursor()); }
   // what a reader sees of root `idx`
   model_t committed(engine::database& db, uint32_t idx = 0)
   {
      auto rs = db.start_read_session();
      return walk(rs->create_cursor(idx));
   }
   // Some writes and removes, to the transaction and to the model alike.
   void write_some(tx_t& tx, model_t& model, std::mt19937_64& rng, uint64_t keys)
   {
      const uint64_t n = 1 + rng() % 40;
      for (uint64_t i = 0; i < n; ++i)
      {
         const std::string k = key(rng() % keys);
         if (rng() % 4 == 0)
         {
            const bool was = model.erase(k) != 0;
            REQUIRE(tx.remove(k) == (was ? 0 : -1));
         }
         else
         {
            const std::string v = value(rng);
            tx.upsert(k, v);
            model[k] = v;
         }
      }
   }
   // Wait until a writer is asleep behind the holder of root `idx`.
   bool wait_for_waiter(engine::database& db, uint32_t idx)
   {
      auto&      gate = db.engine_for_testing().root_writer(idx);
      const auto end  = std::chrono::steady_clock::now() + std::chrono::seconds(20);
      while (gate.state.load(std::memory_order_relaxed) != 2)
      {
         if (std::chrono::steady_clock::now() > end)
            return false;
         std::this_thread::sleep_for(std::chrono::milliseconds(1));
      }
      return true;
   }
}  // namespace

// A store that flushes every commit: the caller of one commit says none, and that
// commit is published without a flush. What is observed is the store's count of
// flushing syncs (database::commit_flushes).
TEST_CASE("commit: the sync of one commit is the caller's", "[commit]")
{
   temp_dir dir("sync");
   {
      auto db       = open(dir, sal::open_mode::create_only, sal::sync_type::fsync);
      auto ws       = db->start_write_session();
      auto at_start = db->commit_flushes();
      {
         auto tx = ws->start_transaction(0);
         tx.upsert("flushed", "1");
         tx.commit();
      }
      auto after_one = db->commit_flushes();
      CHECK(after_one > at_start);  // the database's mode: the commit flushed
      // the caller says none: published, not flushed
      {
         auto tx = ws->start_transaction(0);
         tx.upsert("not-flushed", "2");
         tx.commit(sal::sync_type::none);
      }
      auto after_two = db->commit_flushes();
      CHECK(after_two == after_one);        // no flush was made
      CHECK(committed(*db).size() == 2);    // and the commit is seen
      // a mode given for one commit again
      {
         auto tx = ws->start_transaction(0);
         tx.upsert("flushed-again", "3");
         tx.commit(sal::sync_type::fsync);
      }
      auto after_three = db->commit_flushes();
      CHECK(after_three > after_two);
      // the same two for the commit that hands back its tree
      {
         auto tx = ws->start_transaction(0);
         tx.upsert("tree-not-flushed", "4");
         tree_t published = tx.commit_tree(sal::sync_type::none);
         CHECK(db->commit_flushes() == after_three);
         CHECK(published.count_keys() == 4);
      }
      {
         auto tx = ws->start_transaction(0);
         tx.upsert("tree-flushed", "5");
         tree_t published = tx.commit_tree();
         CHECK(db->commit_flushes() > after_three);
         CHECK(published.count_keys() == 5);
      }
      // every further root of the transaction is published with the caller's sync too
      {
         auto before = db->commit_flushes();
         auto tx     = ws->start_transaction(0);
         tx.upsert("two-roots", "6");
         tx.open_root(1).upsert("other-root", "1");
         tx.commit(sal::sync_type::none);
         CHECK(db->commit_flushes() == before);
         CHECK(committed(*db, 1).size() == 1);
      }
      // and the database's mode is what a plain commit goes by, as before
      {
         auto before = db->commit_flushes();
         auto tx     = ws->start_transaction(0);
         tx.upsert("plain", "7");
         tx.commit();
         CHECK(db->commit_flushes() > before);
      }
   }
   auto db = open(dir, sal::open_mode::open_existing, sal::sync_type::fsync);
   CHECK(committed(*db).size() == 7);
   CHECK(committed(*db, 1).size() == 1);
}

// A store whose commits do not flush: one commit asks for fsync, and it flushes.
TEST_CASE("commit: a commit of a store that does not flush can ask for a flush", "[commit]")
{
   temp_dir dir("sync-up");
   auto     db = open(dir, sal::open_mode::create_only, sal::sync_type::none);
   auto     ws = db->start_write_session();
   {
      auto tx = ws->start_transaction(0);
      tx.upsert("a", "1");
      tx.commit();
   }
   CHECK(db->commit_flushes() == 0);
   {
      auto tx = ws->start_transaction(0);
      tx.upsert("b", "2");
      tx.commit(sal::sync_type::fsync);
   }
   CHECK(db->commit_flushes() > 0);
   CHECK(committed(*db).size() == 2);
}

TEST_CASE("commit: a commit hands back the tree it published, whatever is committed next",
          "[commit]")
{
   temp_dir       dir("tree");
   auto           db        = open(dir, sal::open_mode::create_only, sal::sync_type::none);
   const uint32_t chain     = 0;
   const uint32_t snapshots = 1;
   auto           ws        = db->start_write_session();
   {
      auto tx = ws->start_transaction(chain);
      tx.upsert("height", "0");
      tx.commit();
   }
   // Another thread is waiting for the root while this one holds it: its commit
   // follows this one's at once, before this thread does anything else. The tree this
   // commit hands back is this commit's all the same.
   tree_t block_1;
   {
      auto        tx = ws->start_transaction(chain);
      std::thread other([&] {
         auto ws2 = db->start_write_session();
         auto tx2 = ws2->start_transaction(chain);  // waits
         tx2.upsert("height", "2");
         tx2.upsert("late", "x");
         tx2.commit();
      });
      const bool waiting = wait_for_waiter(*db, chain);
      tx.upsert("height", "1");
      block_1 = tx.commit_tree();
      other.join();
      REQUIRE(waiting);
   }
   // the root has moved on
   CHECK(committed(*db)["height"] == "2");
   // the tree has not
   CHECK(block_1.get<std::string>("height") == std::optional<std::string>("1"));
   CHECK_FALSE(block_1.get<std::string>("late").has_value());
   // stored as block 1's snapshot under another root, and read back from there
   {
      auto snap = ws->start_transaction(snapshots);
      snap.upsert_subtree("00000001/aa", block_1);
      snap.commit();
   }
   block_1 = tree_t{};
   auto rs = db->start_read_session();
   auto c  = rs->create_cursor(snapshots);
   REQUIRE(c.lower_bound("00000001/"));
   REQUIRE(c.is_subtree());
   auto state = c.subtree_cursor();
   CHECK(state.get<std::string>("height") == std::optional<std::string>("1"));
   CHECK_FALSE(state.get<std::string>("late").has_value());
}

// The same many times over, with a writer that takes the root again as soon as it is
// free: every tree handed back holds what its own commit wrote and nothing of the
// commit that followed. (The root read from the session after the commit does not:
// the other writer's commit can come first.)
TEST_CASE("commit: the tree handed back is never a later writer's", "[commit][contention]")
{
   temp_dir          dir("tree-race");
   auto              db = open(dir, sal::open_mode::create_only, sal::sync_type::none);
   auto              ws = db->start_write_session();
   std::atomic<bool> stop{false};
   std::thread       other([&] {
      auto     ws2 = db->start_write_session();
      uint64_t n   = 0;
      while (!stop.load(std::memory_order_relaxed))
      {
         auto tx = ws2->start_transaction(0);
         tx.upsert("writer", "other");
         tx.upsert("other-count", std::to_string(++n));
         tx.commit();
      }
   });
   const int rounds  = 2000;
   int       exact   = 0;
   for (int round = 0; round < rounds; ++round)
   {
      const std::string mine = std::to_string(round);
      auto              tx   = ws->start_transaction(0);
      tx.upsert("writer", "mine");
      tx.upsert("round", mine);
      tree_t published = tx.commit_tree(sal::sync_type::none);
      exact += published.get<std::string>("writer") == std::optional<std::string>("mine") &&
               published.get<std::string>("round") == std::optional<std::string>(mine);
   }
   stop = true;
   other.join();
   CHECK(exact == rounds);
}

TEST_CASE("commit: a commit of nothing, and of a transaction already ended", "[commit]")
{
   temp_dir dir("tree-empty");
   auto     db = open(dir, sal::open_mode::create_only, sal::sync_type::none);
   auto     ws = db->start_write_session();
   {
      auto   tx        = ws->start_transaction(0);
      tree_t published = tx.commit_tree();  // an empty root
      CHECK_FALSE(bool(published));
      CHECK(published.count_keys() == 0);
      CHECK_FALSE(bool(tx.commit_tree()));  // ended: nothing is published twice
   }
   {
      auto tx = ws->start_transaction(0);
      tx.upsert("a", "1");
      tx.abort();
      CHECK_FALSE(bool(tx.commit_tree()));
      tx.commit(sal::sync_type::none);
   }
   CHECK(committed(*db).empty());
   // the root is free again
   auto tx = ws->start_transaction(0);
   tx.upsert("b", "2");
   tree_t published = tx.commit_tree();
   CHECK(published.get<std::string>("b") == std::optional<std::string>("2"));
   CHECK(committed(*db).size() == 1);
}

// The fork/snapshot shape: a chain root written block after block with no flush, the
// tree each commit hands back stored under "blocknum/objective" of a snapshot root,
// and, at the end, a switch back to an earlier block by setting the chain root to its
// saved tree.
TEST_CASE("commit: every block's tree saved under another root stays that block's state",
          "[commit]")
{
   temp_dir             dir("snapshots");
   const uint32_t       chain     = 0;
   const uint32_t       snapshots = 3;
   const uint64_t       blocks    = 60;
   std::mt19937_64      rng(77);
   model_t              model;
   std::vector<model_t> states;
   auto                 name = [](uint64_t block) {
      char buf[32];
      std::snprintf(buf, sizeof(buf), "%08llu/objective", static_cast<unsigned long long>(block));
      return std::string(buf);
   };
   auto saved = [&](engine::database& db, uint64_t block) {
      auto rs = db.start_read_session();
      auto c  = rs->create_cursor(snapshots);
      REQUIRE(c.lower_bound(name(block)));
      REQUIRE(std::string(c.key()) == name(block));
      REQUIRE(c.is_subtree());
      return walk(c.subtree_cursor());
   };
   {
      auto db = open(dir, sal::open_mode::create_only, sal::sync_type::none);
      auto ws = db->start_write_session();
      for (uint64_t block = 0; block < blocks; ++block)
      {
         auto tx = ws->start_transaction(chain);
         write_some(tx, model, rng, 400);
         tree_t tree = tx.commit_tree(sal::sync_type::none);
         auto   snap = ws->start_transaction(snapshots);
         snap.upsert_subtree(name(block), tree);
         snap.commit(sal::sync_type::none);
         states.push_back(model);
      }
      CHECK(db->commit_flushes() == 0);
      // every saved tree is its own block's state, after all the later writes
      for (uint64_t block = 0; block < blocks; ++block)
      {
         INFO("block " << block);
         REQUIRE(saved(*db, block) == states[block]);
      }
      // switch back to block 20 and build on it
      model_t fork = states[20];
      {
         tree_t ancestor = ws->get_root(snapshots).get_subtree(name(20));
         REQUIRE(bool(ancestor));
         auto tx = ws->start_transaction(chain);
         tx.primary().set_root(std::move(ancestor));
         REQUIRE(contents(tx) == fork);
         write_some(tx, fork, rng, 400);
         tx.commit();
      }
      CHECK(committed(*db) == fork);
      // the saved trees are untouched by the fork's writes, block 20's included
      for (uint64_t block : {uint64_t(0), uint64_t(19), uint64_t(20), uint64_t(21), blocks - 1})
      {
         INFO("block " << block << " after the switch");
         REQUIRE(saved(*db, block) == states[block]);
      }
      // and the session's own set_root: the chain root put at block 40's saved tree
      ws->set_root(chain, ws->get_root(snapshots).get_subtree(name(40)));
      CHECK(committed(*db) == states[40]);
      {
         auto tx = ws->start_transaction(chain);
         tx.primary().set_root(ws->get_root(snapshots).get_subtree(name(20)));
         model_t again = states[20];
         write_some(tx, again, rng, 400);
         tx.commit(sal::sync_type::none);
         model = again;
      }
      CHECK(committed(*db) == model);
      CHECK(saved(*db, 40) == states[40]);
   }
   auto db = open(dir, sal::open_mode::open_existing, sal::sync_type::none);
   CHECK(committed(*db) == model);
   for (uint64_t block : {uint64_t(0), uint64_t(20), uint64_t(40), blocks - 1})
   {
      INFO("block " << block << " after a reopen");
      REQUIRE(saved(*db, block) == states[block]);
   }
}
