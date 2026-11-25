// A second root with its own writer thread, the way an embedder keeps
// rebuildable data beside the chain's root (gofractally/psibase#2268): every
// change continues from the published root (get_root), edits ONE key in a
// detached write transaction and publishes the result (set_root), with no
// flush; now and then the root is replaced by an empty tree. Other threads
// hand the writer their changes and read the root through their own read
// sessions while it runs. Because the writer's handle and the root table both
// own the tree, every edit takes the engine's shared (copy-on-write) path.
//
// Sizes by environment, for long runs:
//   PSITRI_ROOT_STRESS_ROUNDS   repetitions of the whole case   (default 1)
//   PSITRI_ROOT_STRESS_THREADS  storing threads                 (default 12)
//   PSITRI_ROOT_STRESS_OWN      keys each thread stores         (default 40)
//   PSITRI_ROOT_STRESS_BIG_MB   size of the occasional large value, MiB (default 3)
//   PSITRI_ROOT_STRESS_CHAIN    1 = root 0 is written at the same time (default 1)
#include <catch2/catch_test_macros.hpp>

#include <atomic>
#include <array>
#include <condition_variable>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <filesystem>
#include <functional>
#include <mutex>
#include <optional>
#include <string>
#include <string_view>
#include <thread>
#include <vector>

#include <unistd.h>

#include <psitri/engines/big.hpp>
#include <sal/allocator_session_impl.hpp>

namespace
{
   using engine = psitri::big_engine;
   constexpr uint32_t cache_root = 2;

   unsigned env(const char* name, unsigned fallback)
   {
      const char* text = std::getenv(name);
      return text && *text ? unsigned(std::strtoul(text, nullptr, 10)) : fallback;
   }

   std::string key(uint32_t value)
   {
      std::string result(32, '\0');
      result[0] = char(uint8_t(value * 37));
      std::memcpy(result.data() + 1, &value, sizeof(value));
      return result;
   }
   std::string artifact(uint32_t value, size_t size)
   {
      std::string result(size, '\0');
      for (size_t i = 0; i < size; ++i)
         result[i] = char(value * 131 + i * 7 + (i >> 8));
      return result;
   }

   // The one thread that writes the root: it creates the write session, uses
   // it and destroys it. Callers hand over a change and wait for it.
   class root_writer
   {
     public:
      using change = std::function<sal_art_ref::radix::tree(engine::write_session&)>;
      explicit root_writer(engine::database& db) : _db(db), _thread([this] { run(); }) {}
      ~root_writer()
      {
         {
            std::lock_guard lock(_mutex);
            _stopping = true;
         }
         _ready.notify_all();
         _thread.join();
      }
      void apply(const change& c)
      {
         request          r{&c};
         std::unique_lock lock(_mutex);
         _queue.push_back(&r);
         _ready.notify_one();
         _finished.wait(lock, [&] { return r.done; });
      }
      void put(std::string_view k, std::string_view v)
      {
         apply([&](engine::write_session& w)
               {
                  auto edit = w.start_write_transaction(w.get_root(cache_root));
                  edit.upsert(k, v);
                  return edit.get_tree();
               });
      }
      void erase(std::string_view k)
      {
         apply([&](engine::write_session& w)
               {
                  auto edit = w.start_write_transaction(w.get_root(cache_root));
                  edit.remove(k);
                  return edit.get_tree();
               });
      }
      void clear()
      {
         apply([&](engine::write_session& w) { return w.create_temporary_tree(); });
      }

     private:
      struct request
      {
         const change* c;
         bool          done = false;
      };
      void run()
      {
         auto             session = _db.start_write_session();
         std::unique_lock lock(_mutex);
         for (;;)
         {
            _ready.wait(lock, [&] { return _stopping || !_queue.empty(); });
            if (_queue.empty())
               break;
            request* r = _queue.front();
            _queue.pop_front();
            lock.unlock();
            session->set_root(cache_root, (*r->c)(*session));
            lock.lock();
            r->done = true;
            _finished.notify_all();
         }
         lock.unlock();
         session.reset();
      }
      engine::database&       _db;
      std::mutex              _mutex;
      std::condition_variable _ready, _finished;
      std::deque<request*>    _queue;
      bool                    _stopping = false;
      std::thread             _thread;
   };

   std::optional<std::string> load(engine::read_session& reader, std::string_view k)
   {
      std::optional<std::string> result;
      auto                       cursor = reader.create_cursor(cache_root);
      cursor.get(k, [&](std::string_view v) { result.emplace(v); });
      return result;
   }
}  // namespace

TEST_CASE("A second root is written key by key by its own thread while others read it",
          "[root_writer]")
{
   const unsigned rounds  = env("PSITRI_ROOT_STRESS_ROUNDS", 1);
   const unsigned threads = env("PSITRI_ROOT_STRESS_THREADS", 12);
   const unsigned own     = env("PSITRI_ROOT_STRESS_OWN", 40);
   const unsigned big_mb  = env("PSITRI_ROOT_STRESS_BIG_MB", 3);
   const bool     chain   = env("PSITRI_ROOT_STRESS_CHAIN", 1) != 0;
   constexpr unsigned shared = 16;

   for (unsigned round = 0; round < rounds; ++round)
   {
      const auto dir = std::filesystem::temp_directory_path() /
                       ("psitri_root_writer_stress_" + std::to_string(::getpid()));
      std::filesystem::remove_all(dir);
      std::atomic<uint32_t> wrong{0}, missing{0};
      {
         engine::config cfg;
         cfg.enable_read_cache        = false;
         cfg.max_pinned_cache_size_mb = 0;
         auto db = engine::database::open(dir, psitri::open_mode::create_only, cfg);
         // The chain's writer: its own session, root 0.
         auto chain_session = db->start_write_session();
         {
            auto tx = chain_session->start_transaction(0);
            tx.upsert("identity", "root-writer-stress");
            tx.commit();
         }
         root_writer              writer(*db);
         std::atomic<bool>        go{false}, done{false};
         std::vector<std::thread> workers;
         for (uint32_t t = 0; t < threads; ++t)
            workers.emplace_back(
                [&, t]
                {
                   auto reader = db->start_read_session();
                   while (!go)
                      std::this_thread::yield();
                   for (uint32_t i = 0; i < own; ++i)
                   {
                      const auto mine = 1000 * (t + 1) + i;
                      writer.put(key(mine), artifact(mine, 2000 + 997 * i));
                      const auto common = i % shared;
                      writer.put(key(common), artifact(common, 300000));
                      if (auto loaded = load(*reader, key(mine)))
                         wrong += *loaded != artifact(mine, 2000 + 997 * i);
                      else
                         ++missing;
                      if (auto loaded = load(*reader, key(common)))
                         wrong += *loaded != artifact(common, 300000);
                      else
                         ++missing;
                      const auto other = 1000 * ((t + 1) % threads + 1) + i;
                      if (auto loaded = load(*reader, key(other)))
                         wrong += *loaded != artifact(other, 2000 + 997 * i);
                      // Now and then: a large value, a removal of it, a key
                      // that is replaced by a value of another size.
                      if (big_mb && i % 13 == t % 13)
                      {
                         const auto large = 500000 + t;
                         writer.put(key(large), artifact(large, (size_t(big_mb) << 20) + 17 * t));
                         if (auto loaded = load(*reader, key(large)))
                            wrong += *loaded != artifact(large, (size_t(big_mb) << 20) + 17 * t);
                         else
                            ++missing;
                         writer.erase(key(large));
                      }
                      if (i % 7 == 3)
                         writer.put(key(mine), artifact(mine, 2000 + 997 * i));
                   }
                });
         std::thread chain_thread;
         if (chain)
            chain_thread = std::thread(
                [&]
                {
                   // Root 0 is written and published by another session the
                   // whole time, as the chain is.
                   for (uint32_t n = 0; !done; ++n)
                   {
                      auto edit = chain_session->start_write_transaction(chain_session->get_root(0));
                      edit.upsert("block-" + std::to_string(n % 64), artifact(n, 100 + n % 4000));
                      chain_session->set_root(0, edit.get_tree());
                   }
                });
         go = true;
         for (auto& worker : workers)
            worker.join();
         done = true;
         if (chain_thread.joinable())
            chain_thread.join();
         CHECK(wrong == 0);
         CHECK(missing == 0);
         // Everything stored is there; then the root is emptied and filled again.
         {
            auto     reader = db->start_read_session();
            uint32_t found  = 0;
            for (uint32_t t = 0; t < threads; ++t)
               for (uint32_t i = 0; i < own; ++i)
                  found += load(*reader, key(1000 * (t + 1) + i)) ==
                           artifact(1000 * (t + 1) + i, 2000 + 997 * i);
            CHECK(found == threads * own);
            writer.clear();
            CHECK(!load(*reader, key(1001)));
            for (uint32_t i = 0; i < shared; ++i)
               writer.put(key(i), artifact(i, 300000));
            for (uint32_t i = 0; i < shared; ++i)
               CHECK(load(*reader, key(i)) == artifact(i, 300000));
         }
      }
      std::filesystem::remove_all(dir);
   }
}

// The shape that fails fastest (gofractally/psibase#2268): one write session
// stores values of about a megabyte, one key per publication of root 2; another
// write session publishes small changes of root 0 the whole time.
//   PSITRI_TWO_ROOTS_ROUNDS   repetitions            (default 1)
//   PSITRI_TWO_ROOTS_STORES   stores per storer      (default 50)
//   PSITRI_TWO_ROOTS_STORERS  storing threads        (default 4)
//   PSITRI_TWO_ROOTS_BYTES    size of a stored value (default 1 MiB)
//   PSITRI_TWO_ROOTS_READ     1 = read back each store (default 1)
//   PSITRI_TWO_ROOTS_RELEASE  experiment: 1 = never spill a release, 2 = spill all
TEST_CASE("Two write sessions publish two roots at the same time", "[two_roots]")
{
   const unsigned rounds  = env("PSITRI_TWO_ROOTS_ROUNDS", 1);
   const unsigned stores  = env("PSITRI_TWO_ROOTS_STORES", 50);
   const unsigned storers = env("PSITRI_TWO_ROOTS_STORERS", 4);
   const unsigned bytes   = env("PSITRI_TWO_ROOTS_BYTES", 1u << 20);
   const bool     read    = env("PSITRI_TWO_ROOTS_READ", 1) != 0;
   const bool     shared_chain = env("PSITRI_TWO_ROOTS_SHARED", 1) != 0;
   sal::g_sal_experiment_release_mode = int(env("PSITRI_TWO_ROOTS_RELEASE", 0));

   for (unsigned round = 0; round < rounds; ++round)
   {
      const auto dir = std::filesystem::temp_directory_path() /
                       ("psitri_two_roots_" + std::to_string(::getpid()));
      std::filesystem::remove_all(dir);
      std::atomic<uint32_t> wrong{0};
      const auto            module = artifact(1, bytes);
      {
         engine::config cfg;
         cfg.enable_read_cache        = false;
         cfg.max_pinned_cache_size_mb = 0;
         auto db            = engine::database::open(dir, psitri::open_mode::create_only, cfg);
         auto chain_session = db->start_write_session();
         root_writer       writer(*db);
         std::atomic<bool> done{false};
         std::thread       chain(
             [&]
             {
                // What an embedder's chain does for a block: build the block's trees
                // detached, hand them around as shared references, store them as
                // subtrees of the top tree, publish that in a transaction of root 0,
                // and let go of the references to the previous ones (which the
                // engine's release thread finishes).
                auto&               cs = *chain_session;
                engine::shared_tree top;
                for (uint32_t n = 0; !done; ++n)
                {
                   if (!shared_chain)
                   {
                      auto edit = cs.start_write_transaction(cs.get_root(0));
                      edit.upsert("contract", "block");
                      edit.upsert("status-" + std::to_string(n % 256), artifact(n, 200));
                      cs.set_root(0, edit.get_tree());
                      continue;
                   }
                   auto service = cs.start_write_transaction(cs.create_temporary_tree());
                   service.upsert("contract", "block");
                   auto service_root = cs.share(service.get_tree());
                   auto native = cs.start_write_transaction(cs.create_temporary_tree());
                   native.upsert("status", artifact(n, 200));
                   auto native_root = cs.share(native.get_tree());
                   auto list = cs.start_write_transaction(cs.create_temporary_tree());
                   list.upsert("count", "2");
                   list.upsert_subtree("0", cs.adopt(service_root));
                   list.upsert_subtree("1", cs.adopt(native_root));
                   auto edit = cs.start_write_transaction(top ? cs.adopt(top)
                                                              : cs.create_temporary_tree());
                   edit.upsert_subtree("revision-" + std::to_string(n), list.get_tree());
                   edit.upsert("head", std::to_string(n));
                   if (n >= 8)
                      edit.remove("revision-" + std::to_string(n - 8));
                   auto updated = cs.share(edit.get_tree());
                   {
                      auto tx = cs.start_transaction(0);
                      tx.primary().set_root(cs.adopt(updated));
                      tx.commit();
                   }
                   top = std::move(updated);
                }
             });
         std::vector<std::thread> workers;
         for (uint32_t t = 0; t < storers; ++t)
            workers.emplace_back(
                [&, t]
                {
                   auto reader = db->start_read_session();
                   for (uint32_t i = 0; i < stores; ++i)
                   {
                      const auto id = 200000 + 1000 * t + i;
                      writer.put(key(id), module);
                      if (read)
                         wrong += load(*reader, key(id)) != module;
                   }
                });
         for (auto& worker : workers)
            worker.join();
         done = true;
         chain.join();
         CHECK(wrong == 0);
         auto     reader = db->start_read_session();
         uint32_t found  = 0;
         for (uint32_t t = 0; t < storers; ++t)
            for (uint32_t i = 0; i < stores; ++i)
               found += load(*reader, key(200000 + 1000 * t + i)) == module;
         CHECK(found == storers * stores);
      }
      std::filesystem::remove_all(dir);
   }
   sal::g_sal_experiment_release_mode = 0;
}
