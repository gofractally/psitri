// Blocks built on detached trees and appended to a fork database: no root's
// writer is held while a block is built, so forks are built at the same time;
// the only top-root transaction is the short append. The C++ form of
// rust/psitri/tests/detached_blocks.rs, and the test of
// write_transaction::sub_transaction().
//
// * The fork database is a top root: `<height>/<fork>/objective` and
//   `<height>/<fork>/history` hold a block's trees, `head` names the head.
// * A block is built by a thread with its own session: it takes its parent's
//   two trees out of the fork database and edits copy-on-write clones of them
//   with detached editors (a frame for each of the block's transactions, kept
//   or given up). Nobody else edits those clones: a tree with one writer is a
//   temporary tree set whole as a value, and only a tree that several writers
//   read, modify and write is a top root.
// * The builder itself then appends its block: one short transaction on the
//   fork database that stores its two trees under the block's key. There is
//   no separate sync and no hand-over to another session.
// * A head-state top root is a read cache: set to the head's objective tree
//   when the head moves, so a reader finds the head in one lookup.
//
//   PSITRI_FORK_HEIGHTS  heights built in the two-fork case (default 25)
#include <catch2/catch_test_macros.hpp>

#include <atomic>
#include <barrier>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <filesystem>
#include <map>
#include <mutex>
#include <optional>
#include <random>
#include <string>
#include <string_view>
#include <thread>
#include <utility>
#include <vector>

#include <unistd.h>

#include <psitri/engines/big.hpp>

namespace
{
   using engine = psitri::big_engine;
   using tree   = sal_art_ref::radix::tree;
   using model  = std::map<std::string, std::string, std::less<>>;
   using models = std::pair<model, model>;  // objective state, history

   constexpr uint32_t forks_root = 0;  // the fork database
   constexpr uint32_t head_cache = 1;  // the head's objective state, for readers

   struct scratch
   {
      std::filesystem::path path;
      explicit scratch(const char* name)
          : path(std::filesystem::temp_directory_path() /
                 ("psitri_" + std::string(name) + "_" + std::to_string(::getpid())))
      {
         std::filesystem::remove_all(path);
      }
      ~scratch()
      {
         std::error_code ignored;
         std::filesystem::remove_all(path, ignored);
      }
   };

   auto open(const scratch& s, psitri::open_mode mode)
   {
      engine::config cfg;
      cfg.sync_mode = psitri::sync_mode::none;
      return engine::database::open(s.path, mode, cfg);
   }
   std::string block_key(uint32_t height, char fork, std::string_view what)
   {
      char number[16];
      std::snprintf(number, sizeof(number), "%08u", height);
      std::string key = number;
      key += '/';
      key += fork;
      key += '/';
      key += what;
      return key;
   }
   model contents(engine::cursor c)
   {
      model out;
      for (bool more = c.seek_begin(); more; more = c.next())
         out.emplace(std::string(c.key()), c.value<std::string>().value());
      return out;
   }
   // Catch2's assertions are for the test's own thread: builders and readers count
   // what went wrong here and the test requires it to be zero.
   std::atomic<uint64_t> failures{0};
   void need(bool ok, const char* what)
   {
      if (!ok)
      {
         ++failures;
         std::fprintf(stderr, "detached_blocks: %s\n", what);
      }
   }
   tree subtree_of(const tree& t, std::string_view key)
   {
      // (an empty tree stored under a key reads back as an empty handle too)
      need(t.is_subtree(key), "a block's tree is missing from the fork database");
      return t.get_subtree(key);
   }
   // Objects allocated in the store once every queued release has been carried out.
   uint64_t settled_objects(engine::database& db)
   {
      auto&      alloc    = db.underlying_allocator();
      const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(30);
      while (alloc.total_pending_releases() != 0 && std::chrono::steady_clock::now() < deadline)
         std::this_thread::yield();
      return alloc.total_allocated_objects();
   }

   // What a block does to its parent's state and history, to the trees and to
   // the models alike: twelve transactions, each a frame, a third given up.
   std::pair<tree, tree> build_block(engine::write_session& ws,
                                     std::pair<tree, tree>  parent,
                                     models&                m,
                                     uint32_t               height,
                                     char                   fork,
                                     uint64_t               seed)
   {
      std::mt19937_64 rng(seed);
      auto            below   = [&](uint64_t n) { return rng() % n; };
      auto            state   = ws.start_write_transaction(std::move(parent.first));
      auto            history = ws.start_write_transaction(std::move(parent.second));
      for (uint32_t t = 0; t < 12; ++t)
      {
         const model before = m.first;
         auto        frame  = state.sub_transaction();
         for (uint64_t n = 1 + below(25); n > 0; --n)
         {
            char name[16];
            std::snprintf(name, sizeof(name), "acct%04u", unsigned(below(500)));
            const std::string k = name;
            if (below(5) == 0)
            {
               const bool was = m.first.erase(k) != 0;
               need(frame.remove(k) == (was ? 0 : -1), "remove disagrees with the model");
            }
            else
            {
               const size_t      len = below(12) == 0 ? 2600 : 8 + below(40);
               const std::string v(len, char(uint8_t(height) ^ uint8_t(fork) ^ uint8_t(t)));
               frame.upsert(k, v);
               m.first[k] = v;
            }
         }
         // a frame inside the frame, always given up
         {
            auto inner = frame.sub_transaction();
            inner.upsert("never", "kept");
            need(inner.get("never") == std::optional<std::string>{"kept"}, "a frame does not read its own write");
            inner.abort();
         }
         need(!frame.get("never"), "an aborted inner frame left its write");
         if (below(3) == 0)
         {
            // the transaction failed: nothing of it stays (here by the destructor on
            // every other one, by abort() on the rest)
            if (t % 2)
               frame.abort();
            m.first = before;
         }
         else
         {
            frame.commit();
            // only a transaction that stays is recorded in the history
            char name[24];
            std::snprintf(name, sizeof(name), "%08u/%03u", height, t);
            const std::string v(30, fork);
            history.upsert(name, v);
            m.second[name] = v;
         }
      }
      return {state.get_tree(), history.get_tree()};
   }
}  // namespace

TEST_CASE("Detached blocks: a frame of a detached editor keeps or gives up what was written in it",
          "[detached][frame]")
{
   scratch s("detached_frame");
   auto    db = open(s, psitri::open_mode::create_only);
   auto    ws = db->start_write_session();
   auto    edit = ws->start_write_transaction(ws->create_temporary_tree());
   edit.upsert("base", "1");
   {
      auto f = edit.sub_transaction();
      f.upsert("kept", "2");
      f.remove("base");
      f.commit();
   }
   REQUIRE(edit.get("kept") == std::optional<std::string>{"2"});
   REQUIRE_FALSE(edit.get("base"));
   {
      auto f = edit.sub_transaction();
      f.upsert("gone", "3");
      f.upsert("kept", "changed");
      REQUIRE(f.remove_range_counted("a", "z") == 2);
      REQUIRE_FALSE(edit.snapshot_cursor().seek_begin());
      // dropped: aborts
   }
   REQUIRE(contents(edit.snapshot_cursor()) == model{{"kept", "2"}});
   {
      // an outer frame given up takes an inner frame that was kept with it
      auto outer = edit.sub_transaction();
      outer.upsert("outer", "o");
      {
         auto inner = outer.sub_transaction();
         inner.upsert("inner", "i");
         inner.commit();
      }
      REQUIRE(outer.get("inner") == std::optional<std::string>{"i"});
      outer.abort();
   }
   REQUIRE(contents(edit.snapshot_cursor()) == model{{"kept", "2"}});
   {
      // a frame of an editor of an empty tree
      auto empty = ws->start_write_transaction(ws->create_temporary_tree());
      auto f     = empty.sub_transaction();
      f.upsert("x", "y");
      f.abort();
      REQUIRE_FALSE(empty.snapshot_cursor().seek_begin());
      REQUIRE_FALSE(bool(empty.get_tree()));
   }
   // the tree handed off is the one the frames left
   auto built = edit.get_tree();
   REQUIRE(contents(built.snapshot_cursor()) == model{{"kept", "2"}});
   built = {};
   REQUIRE(settled_objects(*db) == 0);
}

TEST_CASE("Detached blocks: two forks are built at once and each appended in one short transaction",
          "[detached][forks]")
{
   const char*    text    = std::getenv("PSITRI_FORK_HEIGHTS");
   const uint32_t heights = text && *text ? uint32_t(std::strtoul(text, nullptr, 10)) : 25;
   scratch        s("detached_forks");
   auto           db = open(s, psitri::open_mode::create_only);
   std::map<std::pair<uint32_t, char>, models> all;
   // genesis: an empty state and history under height 0 of both forks
   {
      auto ws = db->start_write_session();
      auto tx = ws->start_transaction(forks_root);
      for (char fork : {'a', 'b'})
      {
         tx.upsert_subtree(block_key(0, fork, "objective"), ws->create_temporary_tree());
         tx.upsert_subtree(block_key(0, fork, "history"), ws->create_temporary_tree());
         all[{0, fork}] = {};
      }
      tx.upsert("head", block_key(0, 'a', ""));
      tx.commit();
   }
   // readers of saved blocks, throughout
   std::atomic<bool>     stop{false};
   std::atomic<uint64_t> checked{0}, wrong{0};
   std::mutex            published_mutex;
   auto                  published = all;
   std::vector<std::thread> readers;
   for (uint64_t n = 0; n < 2; ++n)
      readers.emplace_back(
          [&, n]
          {
             auto            rs = db->start_read_session();
             std::mt19937_64 rng(70 + n);
             while (!stop)
             {
                // The model first, the key and its content under one lock: what was
                // published by then is in the root read after it, unless it has been
                // pruned meanwhile (then it is skipped).
                std::pair<uint32_t, char> at;
                models                    expect;
                {
                   std::lock_guard lock(published_mutex);
                   auto            it = published.begin();
                   std::advance(it, rng() % published.size());
                   at     = it->first;
                   expect = it->second;
                }
                auto forks = rs->create_cursor(forks_root);
                auto part  = [&](std::string_view what) -> std::optional<model>
                {
                   const auto key = block_key(at.first, at.second, what);
                   if (!forks.lower_bound(key) || forks.key() != key || !forks.is_subtree())
                      return std::nullopt;  // pruned between the two reads
                   return contents(rs->create_cursor(forks.subtree_shared()));
                };
                auto state = part("objective");
                if (!state)
                   continue;
                auto history = part("history");
                if (!history)
                   continue;
                wrong += *state != expect.first;
                wrong += *history != expect.second;
                ++checked;
             }
          });

   auto collector = db->start_write_session();
   for (uint32_t height = 1; height <= heights; ++height)
   {
      // both forks' builders start together, each from its own parent, and each
      // appends its own block: two short transactions on the fork database, one
      // after the other, in whichever order they arrive
      std::barrier go(2);
      struct built_block
      {
         char                fork;
         engine::shared_tree state;
         models              m;
      };
      std::vector<built_block> built(2);
      std::vector<std::thread> builders;
      for (int i = 0; i < 2; ++i)
         builders.emplace_back(
             [&, i]
             {
                const char fork = char('a' + i);
                models     m    = all.at({height - 1, fork});
                auto       ws   = db->start_write_session();
                std::pair<tree, tree> parent;
                {
                   auto forks    = ws->get_root(forks_root);
                   parent.first  = subtree_of(forks, block_key(height - 1, fork, "objective"));
                   parent.second = subtree_of(forks, block_key(height - 1, fork, "history"));
                }
                go.arrive_and_wait();
                auto [state, history] =
                    build_block(*ws, std::move(parent), m, height, fork, uint64_t(height) << 8 | fork);
                // the append: the only time a root's writer is held
                {
                   auto tx = ws->start_transaction(forks_root);
                   tx.upsert_subtree(block_key(height, fork, "objective"), state);
                   tx.upsert_subtree(block_key(height, fork, "history"), history);
                   {
                      // (the model first: a reader that sees the commit finds its model)
                      std::lock_guard lock(published_mutex);
                      published[{height, fork}] = m;
                   }
                   tx.commit();
                }
                // the builder goes on writing in the same session afterwards: the
                // stored tree is not changed by it
                auto shared  = ws->share(state);
                auto scribble = ws->start_write_transaction(ws->adopt(shared));
                for (unsigned k = 0; k < 200; ++k)
                {
                   char name[16];
                   std::snprintf(name, sizeof(name), "acct%04u", k);
                   scribble.upsert(name, "scribbled over");
                }
                built[i] = {fork, std::move(shared), std::move(m)};
             });
      for (auto& b : builders)
         b.join();
      // the head alternates between the forks; old blocks are pruned
      const char head_fork = height % 2 == 0 ? 'a' : 'b';
      {
         auto tx = collector->start_transaction(forks_root);
         tx.upsert("head", block_key(height, head_fork, ""));
         if (height > 4)
         {
            for (char fork : {'a', 'b'})
               for (const char* what : {"objective", "history"})
                  REQUIRE(tx.remove(block_key(height - 5, fork, what)) == 0);
            std::lock_guard lock(published_mutex);
            published.erase({height - 5, 'a'});
            published.erase({height - 5, 'b'});
         }
         tx.commit();
      }
      // the head cache: the head's objective tree, as a top root of its own
      for (auto& b : built)
      {
         if (b.fork == head_fork)
            collector->set_root(head_cache, collector->adopt(b.state));
         all[{height, b.fork}] = std::move(b.m);
      }
      built.clear();
      REQUIRE(contents(collector->get_root(head_cache).snapshot_cursor()) ==
              all.at({height, head_fork}).first);
   }
   stop = true;
   for (auto& r : readers)
      r.join();
   REQUIRE(wrong == 0);
   REQUIRE(failures == 0);
   REQUIRE(checked > 0);

   // what is left: the last five heights of both forks, exact; `head` names one
   {
      auto forks = collector->get_root(forks_root);
      for (uint32_t height = heights > 4 ? heights - 4 : 0; height <= heights; ++height)
         for (char fork : {'a', 'b'})
         {
            const auto& m = all.at({height, fork});
            REQUIRE(contents(subtree_of(forks, block_key(height, fork, "objective")).snapshot_cursor()) == m.first);
            REQUIRE(contents(subtree_of(forks, block_key(height, fork, "history")).snapshot_cursor()) == m.second);
            REQUIRE_FALSE(m.first.contains("never"));
         }
      if (heights > 5)
         REQUIRE_FALSE(forks.is_subtree(block_key(1, 'a', "objective")));
   }
   // everything given up: nothing left, no release went wrong
   collector->set_root(head_cache, collector->create_temporary_tree());
   REQUIRE(settled_objects(*db) > 0);
   collector->set_root(forks_root, collector->create_temporary_tree());
   REQUIRE(settled_objects(*db) == 0);
}

TEST_CASE("Detached blocks: a fork database built this way reopens as it was", "[detached][reopen]")
{
   scratch s("detached_reopen");
   models  m;
   {
      auto db = open(s, psitri::open_mode::create_only);
      auto ws = db->start_write_session();
      std::pair<tree, tree> parent{ws->create_temporary_tree(), ws->create_temporary_tree()};
      for (uint32_t height = 1; height <= 10; ++height)
      {
         auto built = build_block(*ws, std::move(parent), m, height, 'a', height);
         auto tx    = ws->start_transaction(forks_root);
         tx.upsert_subtree(block_key(height, 'a', "objective"), built.first);
         tx.upsert_subtree(block_key(height, 'a', "history"), built.second);
         tx.upsert("head", block_key(height, 'a', ""));
         tx.commit();
         parent = std::move(built);
      }
   }
   auto db    = open(s, psitri::open_mode::open_existing);
   auto ws    = db->start_write_session();
   auto forks = ws->get_root(forks_root);
   REQUIRE(failures == 0);
   auto head  = forks.get("head");
   REQUIRE(head == std::optional<std::string>{block_key(10, 'a', "")});
   REQUIRE(contents(subtree_of(forks, *head + "objective").snapshot_cursor()) == m.first);
   REQUIRE(contents(subtree_of(forks, *head + "history").snapshot_cursor()) == m.second);
}

TEST_CASE("Detached blocks: a speculative block is the same path abandoned", "[detached][speculative]")
{
   // validation of a block that is not kept: built exactly as a kept one is, on
   // clones of the parent's trees, and then dropped where the kept one is
   // appended. Nothing of it is left, and the parent is as it was.
   scratch s("detached_speculative");
   auto    db = open(s, psitri::open_mode::create_only);
   auto    ws = db->start_write_session();
   models  m;
   {
      auto parent = build_block(*ws, {ws->create_temporary_tree(), ws->create_temporary_tree()}, m, 1, 'a', 1);
      auto tx     = ws->start_transaction(forks_root);
      tx.upsert_subtree(block_key(1, 'a', "objective"), parent.first);
      tx.upsert_subtree(block_key(1, 'a', "history"), parent.second);
      tx.commit();
   }
   const uint64_t baseline = settled_objects(*db);
   // several at once, on other threads, while this one appends nothing
   std::atomic<unsigned>    differed{0};
   std::vector<std::thread> runs;
   for (uint64_t n = 0; n < 4; ++n)
      runs.emplace_back(
          [&, n]
          {
             models mine = m;
             auto   mine_ws = db->start_write_session();
             std::pair<tree, tree> parent;
             {
                auto forks    = mine_ws->get_root(forks_root);
                parent.first  = forks.get_subtree(block_key(1, 'a', "objective"));
                parent.second = forks.get_subtree(block_key(1, 'a', "history"));
             }
             auto built = build_block(*mine_ws, std::move(parent), mine, 2, 'a', 100 + n);
             // read back as built, then abandoned
             differed += contents(built.first.snapshot_cursor()) != mine.first;
          });
   for (auto& r : runs)
      r.join();
   REQUIRE(differed == 0);
   REQUIRE(failures == 0);
   REQUIRE(settled_objects(*db) == baseline);
   auto forks = ws->get_root(forks_root);
   REQUIRE(contents(subtree_of(forks, block_key(1, 'a', "objective")).snapshot_cursor()) == m.first);
   REQUIRE(contents(subtree_of(forks, block_key(1, 'a', "history")).snapshot_cursor()) == m.second);
}
