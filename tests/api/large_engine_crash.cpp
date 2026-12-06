// Large Engine: death of the process at chosen points (gofractally/psitri#44).
//
// The failure model is that the PROCESS can stop at any instruction, in any
// thread (killed, aborted), while the operating system keeps running and keeps
// every byte the process wrote to its shared mappings. A root publication (a
// transaction commit, or a session-level set_root) is acknowledged when the
// call returns. Power loss and operating-system failure are not defended
// against and are not tested here. The store runs in sync_mode::none.
//
// This file is compiled with SAL_CRASH_POINTS, which turns the
// SAL_CRASH_POINT("area:step") markers in the allocator and the engine into
// calls of a hook; the test binary compiles the allocator's sources itself so
// that every translation unit agrees. A forked child opens the store, checks
// it against a model and audits every reference count, then runs writers on
// several roots with readers holding snapshots, and kills itself with SIGKILL
// the n-th time a chosen marker is passed (or the parent kills it at a random
// moment). (The audit walks the trees with the engine's own node decoding and
// the allocator's resolve(): it is independent of the reference counts, the
// free map and the space accounting it checks, not of how nodes are laid out.) The next child does the same on the same store: it recovers,
// verifies, audits, and carries on writing.
//
// Environment (all optional):
//   LGE_CRASH_SEED       seed of the campaign (default 1)
//   LGE_CRASH_ROUNDS     deaths attempted per crash point (default 3)
//   LGE_CRASH_RANDOM     random-time kills (default 30)
//   LGE_CRASH_TXNS       transactions per writer per life (default 60; 120 for random kills)
//   LGE_CRASH_POINT      only this crash point (default: all)
//   LGE_CRASH_VERBOSE    1: one line per life
//   LGE_CRASH_DB_MB      max_database_size of the stores, in MiB (default 1024)
#include <psitri/engines/big.hpp>
#include <sal/allocator_impl.hpp>
#include <sal/allocator_session_impl.hpp>
#include <sal/smart_ptr_impl.hpp>

#include <catch2/catch_test_macros.hpp>

#include <execinfo.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <sys/file.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <filesystem>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <random>
#include <set>
#include <string>
#include <system_error>
#include <thread>
#include <unordered_map>
#include <vector>

#ifndef SAL_CRASH_POINTS
#error "this file must be compiled with SAL_CRASH_POINTS"
#endif

namespace
{
   using engine   = psitri::big_engine;
   using database = psitri::database_for<engine>;
   namespace fs   = std::filesystem;

   // Every SAL_CRASH_POINT name in the sources, collected by CMake.
   const char* const all_points[] = {
#include "large_engine_crash_points.inc"
   };

   // A store for one test, removed by the destructor. A test process that is killed (the
   // ctest TIMEOUT of this binary, an interrupt) runs no destructor, and would leave the
   // store, some hundreds of MiB, in the temporary directory. So each directory has a
   // watcher: a process in a session of its own that holds the read end of a pipe whose
   // write end is open in this process and in the children it forks. The destructor
   // tells it that the directory is gone; when instead the write end is closed without a
   // word, by the death of the last process that had it, the watcher removes the
   // directory.
   struct temporary_directory
   {
      fs::path path;
      int      watcher = -1;  // the write end
      temporary_directory()
      {
         std::string pattern = (fs::temp_directory_path() / "psitri-large-crash-XXXXXX").string();
         auto*       result  = ::mkdtemp(pattern.data());
         if (!result)
            throw std::runtime_error("mkdtemp failed");
         path = result;
         int fds[2];
         if (::pipe(fds) != 0)
            return;
         std::fflush(stdout);
         std::fflush(stderr);
         const pid_t pid = ::fork();
         if (pid == 0)
         {
            if (::fork() != 0)  // the watcher is nobody's child: nothing waits for it
               ::_exit(0);
            ::setsid();
            // nothing of the test stays open in it (its output, other watchers' pipes)
            for (int fd = 0, end = ::getdtablesize(); fd < end; ++fd)
               if (fd != fds[0])
                  ::close(fd);
            char    word;
            ssize_t n;
            while ((n = ::read(fds[0], &word, 1)) < 0 && errno == EINTR)
            {
            }
            if (n == 0)
            {
               std::error_code ignored;
               fs::remove_all(path, ignored);
            }
            ::_exit(0);
         }
         ::close(fds[0]);
         if (pid < 0)
         {
            ::close(fds[1]);
            return;
         }
         int status = 0;
         ::waitpid(pid, &status, 0);
         watcher = fds[1];
      }
      temporary_directory(const temporary_directory&)            = delete;
      temporary_directory& operator=(const temporary_directory&) = delete;
      ~temporary_directory()
      {
         std::error_code ignored;
         fs::remove_all(path, ignored);
         if (watcher >= 0)
         {
            const char done = 1;
            (void)!::write(watcher, &done, 1);
            ::close(watcher);
         }
      }
   };

   uint64_t env_u64(const char* name, uint64_t fallback)
   {
      const char* v = std::getenv(name);
      return v && *v ? std::strtoull(v, nullptr, 10) : fallback;
   }
   std::string env_str(const char* name)
   {
      const char* v = std::getenv(name);
      return v ? v : "";
   }

   uint64_t mix(uint64_t a, uint64_t b, uint64_t c = 0)
   {
      uint64_t x = a * 0x9E3779B97F4A7C15ull ^ (b + 0xBF58476D1CE4E5B9ull) * 0x94D049BB133111EBull ^
                   (c + 0x2545F4914F6CDD1Dull) * 0xD6E8FEB86659FD93ull;
      x ^= x >> 31;
      x *= 0x9E3779B97F4A7C15ull;
      return x ^ (x >> 29);
   }
   uint64_t hash_bytes(std::string_view s)
   {
      uint64_t h = 0x243F6A8885A308D3ull ^ s.size();
      size_t   i = 0;
      for (; i + 8 <= s.size(); i += 8)
      {
         uint64_t w;
         std::memcpy(&w, s.data() + i, 8);
         h = (h ^ w) * 0x9E3779B97F4A7C15ull;
         h ^= h >> 32;
      }
      uint64_t tail = 0;
      std::memcpy(&tail, s.data() + i, s.size() - i);
      h = (h ^ tail) * 0xD6E8FEB86659FD93ull;
      return h ^ (h >> 29);
   }

   // The node's configuration (psibase: read cache off, nothing pinned, never synced), on
   // a store capped small.
   engine::config store_config()
   {
      engine::config cfg;
      cfg.sync_mode                = psitri::sync_mode::none;
      cfg.enable_read_cache        = false;
      cfg.max_pinned_cache_size_mb = 0;
      cfg.max_database_size        = int64_t(env_u64("LGE_CRASH_DB_MB", 1024)) << 20;
      return cfg;
   }
   constexpr uint32_t segment_limit_for_writers = 24;  // of 32: writers wait for the compactor

   // ── messages from a child to the parent ─────────────────────────────────
   enum msg_type : uint32_t
   {
      m_opened = 1,    // a: recovery performed, b: prior shutdown state
      m_root,          // root, a: version found and verified
      m_stash,         // root (data root), a: version of its stash
      m_audit,         // a: objects, b: segments with data
      m_ready,         // the workload is about to start
      m_ack,           // root (data root or stash), a: version; sent AFTER the call returned
      m_dying,         // text: crash point, a: pass
      m_count,         // text: crash point, a: passes in this life
      m_fail,          // text: what
      m_done,          // the workload finished (a clean close follows unless armed)
      m_closed,        // the store was closed
      m_note,          // text: informational
   };
   struct message
   {
      uint32_t type = 0;
      uint32_t root = 0;
      uint64_t a    = 0;
      uint64_t b    = 0;
      char     text[104]{};
   };
   static_assert(sizeof(message) == 128);

   int g_out = -1;  // the child's end of the pipe
   void send(msg_type type, uint32_t root = 0, uint64_t a = 0, uint64_t b = 0,
             std::string_view text = {})
   {
      message m;
      m.type = type;
      m.root = root;
      m.a    = a;
      m.b    = b;
      std::memcpy(m.text, text.data(), std::min(text.size(), sizeof(m.text) - 1));
      if (::write(g_out, &m, sizeof(m)) != ssize_t(sizeof(m)))  // atomic: smaller than PIPE_BUF
         ::_exit(90);
   }
   [[noreturn]] void child_fail(const std::string& what)
   {
      std::fprintf(stderr, "large-engine crash child (pid %d): %s\n", int(::getpid()), what.c_str());
      send(m_fail, 0, 0, 0, what);
      ::_exit(2);
   }

   // ── the crash hook ──────────────────────────────────────────────────────
   namespace crash
   {
      char                  point[64] = "";
      std::atomic<uint64_t> countdown{0};
      std::atomic<bool>     armed{false};
      std::atomic<bool>     counting{false};
      // Called with the armed point's pass instead of dying (the tests that make the next
      // store of an operation the library offers no marker inside, then die).
      std::atomic<bool (*)()> special{nullptr};

      struct counter
      {
         std::atomic<const char*> name{nullptr};
         std::atomic<uint64_t>    passes{0};
      };
      std::array<counter, 512> counters;

      void count(const char* name)
      {
         for (size_t i = (reinterpret_cast<uintptr_t>(name) >> 3) % counters.size();;
              i        = (i + 1) % counters.size())
         {
            const char* cur = counters[i].name.load(std::memory_order_relaxed);
            if (cur == nullptr &&
                !counters[i].name.compare_exchange_strong(cur, name, std::memory_order_relaxed))
               cur = counters[i].name.load(std::memory_order_relaxed);
            if (cur == nullptr || cur == name)
            {
               counters[i].passes.fetch_add(1, std::memory_order_relaxed);
               return;
            }
         }
      }
      [[noreturn]] void die(const char* name, uint64_t pass)
      {
         send(m_dying, 0, pass, 0, name);
         // SIGKILL: no handlers, no destructors, no flushing; the other threads are
         // wherever they are.
         ::kill(::getpid(), SIGKILL);
         for (;;)
            ::pause();
      }
      void hook(const char* name)
      {
         if (counting.load(std::memory_order_relaxed))
            count(name);
         if (!armed.load(std::memory_order_relaxed) || std::strcmp(name, point) != 0)
            return;
         if (auto fn = special.load(std::memory_order_relaxed))
         {
            if (fn())
               die(name, 0);
            return;
         }
         if (countdown.fetch_sub(1, std::memory_order_relaxed) == 1)
            die(name, 0);
      }
      void install() { sal::testing::crash_hook.store(&hook, std::memory_order_release); }
      void arm(const std::string& name, uint64_t at)
      {
         std::snprintf(point, sizeof(point), "%s", name.c_str());
         countdown.store(at, std::memory_order_relaxed);
         armed.store(!name.empty(), std::memory_order_release);
      }
      std::map<std::string, uint64_t> counts()
      {
         std::map<std::string, uint64_t> out;
         for (auto& c : counters)
            if (const char* n = c.name.load())
               out[n] += c.passes.load();
         return out;
      }
   }  // namespace crash

   // ── the model ───────────────────────────────────────────────────────────
   // Each data root has its own sequence of publications. Publication k of root r is a pure
   // function of (seed, r, k) and of the root's contents before it, so a child that finds the
   // root at version k continues with k + 1, and the parent can say what any version holds.
   using value_ptr = std::shared_ptr<const std::string>;
   using submap    = std::map<std::string, std::string>;
   struct entry
   {
      value_ptr                     value;  // or
      std::shared_ptr<const submap> sub;    // a subtree
   };
   using model_map = std::map<std::string, entry>;

   constexpr uint32_t data_roots   = 8;
   constexpr uint32_t stash_base   = 8;  // root 8 + r: a snapshot of data root r
   constexpr uint32_t pair_a       = 4, pair_b = 5;
   constexpr uint32_t keep_root    = 6;  // session-level set_root of a tree the session keeps
   constexpr uint32_t replace_root = 7;  // a tree built outside, swapped in by a transaction
   constexpr uint64_t stash_every  = 16, stash_phase = 5;
   constexpr uint64_t revert_every = 37, revert_phase = 11;
   constexpr const char* seq_key   = "~m/seq";
   constexpr const char* sum_key   = "~m/sum";

   bool stash_scheduled(uint64_t k) { return k % stash_every == stash_phase; }
   bool reverts(uint32_t root, uint64_t k)
   {
      return root != pair_a && root != pair_b && k > stash_phase && k % revert_every == revert_phase;
   }
   bool has_subtrees(uint32_t root) { return root == 1 || root == replace_root || root == pair_b; }

   struct root_state
   {
      model_map model;
      uint64_t  version = 0;
      uint64_t  sum     = 0;  // xor of entry hashes of the data entries
      // The model at the latest version at which a stash is scheduled, and the one before:
      // a death between a commit and the stash that follows it leaves the older stash.
      model_map stash, prev_stash;
      uint64_t  stash_version = 0, prev_stash_version = 0;
      uint64_t  acked = 0, stash_acked = 0;  // parent: acknowledged publications
   };
   using campaign_state = std::array<root_state, data_roots>;

   uint64_t entry_hash(const std::string& key, const entry& e)
   {
      // A subtree counts as a marker only: readers check this sum without descending.
      return mix(hash_bytes(key), e.sub ? 0x5B7EEull : hash_bytes(*e.value), key.size());
   }

   std::string key_of(uint32_t i)
   {
      char num[16];
      std::snprintf(num, sizeof(num), "%05u", i);
      if (i % 9 == 0)
      {
         // long keys with long shared prefixes: fragments, external keys
         std::string k = "L/";
         k.append(100 + (i % 4) * 190, char('p' + i % 3));
         if (i % 27 == 0)
            k.append(260, 'z');
         return k + num;
      }
      const uint32_t h = uint32_t(i * 2654435761u) >> 16;  // two scrambled bytes: every fan-out
      std::string    k = "k/";
      k.push_back(char(h >> 8));
      k.push_back(char(h));
      return k + num;
   }
   value_ptr make_value(uint32_t root, uint64_t k, uint32_t op, size_t size)
   {
      auto           v        = std::make_shared<std::string>(size, char('a' + (k + op) % 26));
      const uint64_t stamp[2] = {k, (uint64_t(root) << 32) | op};
      std::memcpy(v->data(), stamp, std::min<size_t>(size, sizeof(stamp)));
      for (size_t at = 4096; at + 8 <= size; at += 65536)  // something all along a big value
         std::memcpy(v->data() + at, &at, 8);
      return v;
   }

   // LGE_CRASH_SHORT_SUBTREE_KEYS=1 keeps subtrees at short keys (to run a campaign past
   // the defect the long ones found; see the subtree test at the end of this file).
   bool long_subtree_keys()
   {
      static const bool on = env_u64("LGE_CRASH_SHORT_SUBTREE_KEYS", 0) == 0;
      return on;
   }

   struct profile
   {
      uint32_t keyspace = 900;
      uint32_t max_ops  = 20;
      uint32_t removes  = 55;  // percent of the remove operations drawn that are carried out
   };
   // Root 3 grows wide: thousands of keys, so its routers reach the dense kinds whose
   // versions share branch sets through counters.
   profile profile_of(uint32_t root)
   {
      return root == 3 ? profile{20000, 90, 25} : profile{};
   }

   // The operations of one phase of one publication, on the store through `h` (null: on the
   // model only) and on the model `m`. `fixed` holds keys this publication must not touch
   // again (a subtree opened for editing is written back at commit).
   template <class H, class WS>
   void run_ops(H* h, WS* ws, model_map& m, uint64_t& sum, std::mt19937_64& rng, uint32_t root,
                uint64_t k, uint32_t ops, uint32_t first_op, std::set<std::string>& fixed,
                bool may_open, const profile& p)
   {
      auto put = [&](const std::string& key, entry e) {
         auto it = m.find(key);
         if (it != m.end())
            sum ^= entry_hash(key, it->second);
         sum ^= entry_hash(key, e);
         m[key] = std::move(e);
      };
      auto drop = [&](model_map::iterator it) {
         sum ^= entry_hash(it->first, it->second);
         return m.erase(it);
      };
      auto is_book  = [](const std::string& key) { return key[0] == '~'; };
      auto data_key = [&](uint64_t r) -> model_map::iterator {
         auto it = m.lower_bound(key_of(uint32_t(r % p.keyspace)));
         if (it == m.end() || is_book(it->first))
            it = m.begin();
         if (it == m.end() || is_book(it->first))
            return m.end();
         return it;
      };
      auto build_subtree = [&](const submap& s) {
         auto wt = ws->start_write_transaction(ws->create_temporary_tree());
         for (auto& [sk, sv] : s)
            wt.upsert(sk, sv);
         return wt.get_tree();
      };
      for (uint32_t op = first_op; op < first_op + ops; ++op)
      {
         const uint32_t pick = uint32_t(rng() % 100);
         const uint64_t r    = rng();
         if (pick < 52)  // insert or replace
         {
            size_t size;
            if (pick < 30 || (root == 3 && pick < 50))
               size = r % 97;  // inline in the page
            else if (pick < 44)
               size = 120 + r % 5000;  // an external record
            else if (pick < 48 || root != 0)
               size = 9000 + r % 150000;
            else if (pick < 51)
               size = 300000 + r % 1700000;  // split in two when it meets the end of a segment
            else
               size = (2u << 20) + 200000 + r % (2u << 20);  // above the split threshold
            std::string key = size > (2u << 20) ? std::string("k/BIG")
                                                : key_of(uint32_t((r >> 20) % p.keyspace));
            if (fixed.count(key))
               continue;
            auto v = make_value(root, k, op, size);
            if (h)
               h->upsert(key, std::string_view(*v));
            put(key, entry{std::move(v), nullptr});
         }
         else if (pick < 60)  // replace an existing value: same size, then another size
         {
            auto it = data_key(r);
            if (it == m.end() || it->second.sub || fixed.count(it->first))
               continue;
            const std::string key  = it->first;
            const size_t      size = pick < 56 ? it->second.value->size()
                                               : (it->second.value->size() * 3 + 5) % 7000;
            auto v = make_value(root, k, op, size);
            if (h)
               h->upsert(key, std::string_view(*v));
            put(key, entry{std::move(v), nullptr});
         }
         else if (pick < 89 && (r >> 40) % 100 >= p.removes)
            continue;  // (what keeps a root at its size)
         else if (pick < 84)  // remove
         {
            auto it = data_key(r);
            if (it == m.end() || fixed.count(it->first))
               continue;
            if (h && h->remove(it->first) != 0)
               throw std::runtime_error("model: a key the model holds is not in the store");
            drop(it);
         }
         else if (pick < 89)  // a short range
         {
            auto it = data_key(r);
            if (it == m.end() || !fixed.empty())
               continue;
            const std::string low = it->first;
            uint32_t          n   = 0;
            auto              end = it;
            while (end != m.end() && n < 6 && !is_book(end->first))
               ++end, ++n;
            const std::string high = end == m.end() || is_book(end->first) ? "~" : end->first;
            if (h && h->remove_range_counted(low, high) != n)
               throw std::runtime_error("model: range remove count differs");
            while (it != end)
               it = drop(it);
         }
         else if (!has_subtrees(root))
            continue;
         else if (pick < 94)  // a new subtree, sometimes at a long key
         {
            char name[24];
            std::snprintf(name, sizeof(name), "s/%03u", uint32_t(r % 40));
            std::string key = name;
            if (r % 5 == 0 && long_subtree_keys())
               key.append(150 + r % 200, 'q');  // more than a page record's suffix can hold
            if (fixed.count(key))
               continue;
            auto           s = std::make_shared<submap>();
            const uint32_t n = 1 + uint32_t((r >> 8) % 12);
            for (uint32_t j = 0; j < n; ++j)
               (*s)["sub/" + std::to_string((r >> 16) % 50 + j)] =
                   std::string(size_t((r >> 24) % 300), char('A' + j));
            if (h)
               h->upsert_subtree(key, build_subtree(*s));
            put(key, entry{nullptr, std::move(s)});
         }
         else  // edit a subtree
         {
            auto it = m.lower_bound("s/");
            if (it == m.end() || !it->second.sub)
               continue;
            for (uint32_t skip = uint32_t(r % 7); skip && std::next(it) != m.end() &&
                                                  std::next(it)->second.sub;
                 --skip)
               ++it;
            const std::string key     = it->first;
            const bool        open_it = may_open && r % 2 == 0;  // edit it in place
            if (!open_it && fixed.count(key))
               continue;
            auto              s  = std::make_shared<submap>(*it->second.sub);
            const std::string sk = "sub/" + std::to_string((r >> 16) % 60);
            const std::string sv(size_t((r >> 24) % 900), 'e');
            (*s)[sk] = sv;
            if (h)
            {
               if (!open_it)
                  h->upsert_subtree(key, build_subtree(*s));
               else if constexpr (requires { h->open_subtree(key); })
                  h->open_subtree(key).upsert(sk, sv);  // written back when the handle is flushed
               else
                  throw std::logic_error("this handle cannot open a subtree");
            }
            if (open_it)
               fixed.insert(key);
            put(key, entry{nullptr, std::move(s)});
         }
      }
   }

   // Whether handles of root r can open a subtree in place (a transaction or a root handle
   // of one): decides the same thing in the parent, which has no handle.
   bool opens_subtrees(uint32_t root) { return root == 1 || root == pair_b; }

   // Publication k of `root`: the operations on the store through `h` and on the model.
   template <class H, class WS>
   void apply_publication(H* h, WS* ws, root_state& rs, uint64_t seed, uint32_t root, uint64_t k,
                          const profile&)
   {
      const profile p = profile_of(root);
      if (reverts(root, k))  // the caller has put the stash in place of the root
      {
         rs.model = rs.stash;
         rs.sum   = 0;
         for (auto& [key, e] : rs.model)
            if (key[0] != '~')
               rs.sum ^= entry_hash(key, e);
      }
      std::mt19937_64       rng(mix(seed, root, k));
      std::set<std::string> fixed;
      const uint32_t        ops     = 1 + uint32_t(rng() % p.max_ops);
      const uint32_t        first   = ops / 2;
      const bool            savept  = rng() % 3 == 0;
      const bool            discard = rng() % 2 == 0;
      const bool            opens   = opens_subtrees(root);
      // (in a model-only replay `h` is null and run_ops takes the same decisions)
      run_ops(h, ws, rs.model, rs.sum, rng, root, k, first, 0, fixed, opens, p);
      if (savept)
      {
         // A savepoint: the operations inside are kept or thrown away as a whole.
         model_map scratch;
         uint64_t  scratch_sum = rs.sum;
         model_map& target     = discard ? (scratch = rs.model) : rs.model;
         uint64_t&  tsum       = discard ? scratch_sum : rs.sum;
         bool       done       = false;
         if (h)
         {
            if constexpr (requires { h->sub_transaction(); })
            {
               auto frame = h->sub_transaction();
               run_ops(h, ws, target, tsum, rng, root, k, 4, 1000, fixed, false, p);
               if (discard)
                  frame.abort();
               else
                  frame.commit();
               done = true;
            }
         }
         if (!done)  // no savepoints on this kind of handle: thrown-away work is not done
            run_ops(discard ? static_cast<H*>(nullptr) : h, ws, target, tsum, rng, root, k, 4, 1000,
                    fixed, false, p);
      }
      run_ops(h, ws, rs.model, rs.sum, rng, root, k, ops - first, 2000, fixed, false, p);

      auto book = [&](const char* key, uint64_t v) {
         auto s = std::make_shared<std::string>(reinterpret_cast<const char*>(&v), 8);
         if (h)
            h->upsert(key, std::string_view(*s));
         rs.model[key] = entry{std::move(s), nullptr};
      };
      book(seq_key, k);
      book(sum_key, rs.sum);
      rs.version = k;
      if (stash_scheduled(k))
      {
         rs.prev_stash         = std::move(rs.stash);
         rs.prev_stash_version = rs.stash_version;
         rs.stash              = rs.model;
         rs.stash_version      = k;
      }
   }
   struct no_handle
   {
      // the shape run_ops needs of a handle, for the parent's model-only replay
      void     upsert(std::string_view, std::string_view) {}
      int      remove(std::string_view) { return 0; }
      uint64_t remove_range_counted(std::string_view, std::string_view) { return 0; }
      struct sub
      {
         void upsert(std::string_view, std::string_view) {}
      };
      sub& open_subtree(std::string_view)
      {
         static sub s;
         return s;
      }
      template <class T>
      void upsert_subtree(std::string_view, T&&) {}
   };
   struct no_session
   {
      struct wt_t
      {
         void upsert(std::string_view, std::string_view) {}
         int  get_tree() { return 0; }
      };
      int  create_temporary_tree() { return 0; }
      wt_t start_write_transaction(int) { return {}; }
   };
   void replay(root_state& rs, uint64_t seed, uint32_t root, uint64_t to, const profile& p)
   {
      while (rs.version < to)
         apply_publication(static_cast<no_handle*>(nullptr), static_cast<no_session*>(nullptr), rs,
                           seed, root, rs.version + 1, p);
   }

   // ── reading the store ───────────────────────────────────────────────────
   template <class Cursor>
   submap scan_subtree(Cursor& c)
   {
      submap out;
      auto   sub = c.subtree().snapshot_cursor();
      for (bool ok = sub.seek_begin(); ok; ok = sub.next())
      {
         auto v = sub.template value<std::string>();
         if (!v)
            throw std::runtime_error("a subtree key without a readable value");
         out.emplace(std::string(sub.key()), std::move(*v));
      }
      return out;
   }
   // The cursor's position against the model entry it should be on.
   template <class Cursor>
   std::string differs(Cursor& c, const model_map::value_type& want)
   {
      if (c.key() != want.first)
         return "key differs: found " + std::to_string(c.key().size()) + " bytes '" +
                std::string(c.key().substr(0, 24)) + "', model '" + want.first.substr(0, 24) + "'";
      if (want.second.sub)
      {
         if (!c.is_subtree())
            return "model has a subtree at '" + want.first.substr(0, 24) + "', store a value";
         if (scan_subtree(c) != *want.second.sub)
            return "subtree at '" + want.first.substr(0, 24) + "' differs";
         return {};
      }
      if (c.is_subtree())
         return "store has a subtree at '" + want.first.substr(0, 24) + "', model a value";
      auto v = c.template value<std::string>();
      if (!v)
         return "no readable value at '" + want.first.substr(0, 24) + "'";
      if (*v != *want.second.value)
         return "value at '" + want.first.substr(0, 24) + "' differs (" + std::to_string(v->size()) +
                " bytes, model " + std::to_string(want.second.value->size()) + ")";
      return {};
   }
   // Forward scan, reverse scan and point lookups of one tree against a model.
   template <class Cursor>
   std::string compare_tree(Cursor& c, const model_map& m, uint64_t seed)
   {
      auto it = m.begin();
      for (bool ok = c.seek_begin(); ok; ok = c.next(), ++it)
      {
         if (it == m.end())
            return "forward scan: the store has keys the model does not ('" +
                   std::string(c.key().substr(0, 24)) + "')";
         if (auto d = differs(c, *it); !d.empty())
            return "forward scan: " + d;
      }
      if (it != m.end())
         return "forward scan: the model has keys the store does not ('" + it->first.substr(0, 24) +
                "'), " + std::to_string(std::distance(it, m.end())) + " missing";
      auto rit = m.rbegin();
      for (bool ok = c.seek_last(); ok; ok = c.prev(), ++rit)
      {
         if (rit == m.rend())
            return "reverse scan: the store has keys the model does not";
         if (auto d = differs(c, *rit); !d.empty())
            return "reverse scan: " + d;
      }
      if (rit != m.rend())
         return "reverse scan: the model has keys the store does not";
      for (auto& [key, e] : m)
      {
         if (e.sub)
         {
            if (!c.find(key) || !c.is_subtree())
               return "lookup: no subtree at '" + key.substr(0, 24) + "'";
            continue;
         }
         auto v = c.template get<std::string>(key);
         if (!v || *v != *e.value)
            return "lookup of '" + key.substr(0, 24) + "' differs";
      }
      std::mt19937_64 rng(seed);
      for (int i = 0; i < 64; ++i)
      {
         std::string key = key_of(uint32_t(rng() % 4000)) + (i % 2 ? "x" : "");
         if (!m.count(key) && c.template get<std::string>(key))
            return "lookup: the store has '" + key.substr(0, 24) + "', the model does not";
      }
      return {};
   }
   template <class Cursor>
   uint64_t stored_u64(Cursor& c, const char* key)
   {
      auto v = c.template get<std::string>(key);
      if (!v)
         return 0;
      if (v->size() != 8)
         throw std::runtime_error(std::string("bookkeeping key ") + key + " is not 8 bytes");
      uint64_t out;
      std::memcpy(&out, v->data(), 8);
      return out;
   }

   // ── the audit ───────────────────────────────────────────────────────────
   // Every control block's count against the references found by walking all root slots; no
   // reachable object freed or outside its segment's allocated part; nothing allocated that
   // no root reaches; the shared branch-set counters; the segments' free-space accounting.
   struct audit_result
   {
      uint64_t    objects = 0, data_segments = 0, bytes = 0, shared_counters = 0;
      std::string error;
   };
   template <class N>
   bool walk_dense(sal::allocator& alloc, const sal::alloc_header* obj,
                   std::unordered_map<uint32_t, uint32_t>& counters,
                   const std::function<void(sal::ptr_address)>& ref)
   {
      using namespace sal_art_ref;
      if (obj->type() != N::type_id)
         return false;
      const N* n = reinterpret_cast<const N*>(obj);
      if (!n->rc_has_ctrs())
         return false;
      if (const auto tv = n->term_value(); tv.is_pointer())
         ref(tv.as_pointer());
      bool first[range_count];
      for (int r = 0; r < range_count; ++r)
         first[r] = counters[*n->rc_ctr(r)]++ == 0;
      n->for_each_entry([&](uint8_t byte, smart_address sa) {
         if (sa.is_pointer() && first[range_of(byte)])
            ref(sa.as_pointer());
      });
      (void)alloc;
      return true;
   }
   // expect_no_leak false: the store was opened with deferred cleanup, which keeps the dead
   // owner's counts. Then a count may be higher than the references found, never lower, and
   // nothing is said about leaks or segment space.
   audit_result audit(database& db, bool expect_no_leak)
   {
      using namespace sal_art_ref;
      using namespace sal_art_ref::radix;
      audit_result out;
      auto&        alloc = db.underlying_allocator();
      db.wait_for_compactor(std::chrono::milliseconds(20000));
      alloc.stop_background_threads();
      struct restart
      {
         sal::allocator& a;
         ~restart() { a.start_background_threads(); }
      } restart_threads{alloc};

      std::unordered_map<uint32_t, uint32_t> expected, counters;
      std::vector<sal::ptr_address>          todo;
      std::string                            error;
      const std::function<void(sal::ptr_address)> ref = [&](sal::ptr_address a) {
         if (a == sal::null_ptr_address)
            return;
         if (expected[*a]++ == 0)
            todo.push_back(a);
      };
      auto& roots = alloc.root_objects();
      for (uint32_t i = 0; i < roots.size(); ++i)
         ref(roots[i].load(std::memory_order_relaxed).root);
      const auto                                 dump = alloc.dump();
      std::vector<uint64_t>                      live(dump.segments.size(), 0);
      const uint32_t usable = sal::segment_size - sal::mapped_memory::segment_footer_size;
      while (!todo.empty() && error.empty())
      {
         const auto a = todo.back();
         todo.pop_back();
         auto [obj, loc] = alloc.resolve(a);
         if (!obj)
         {
            error = "reachable address " + std::to_string(*a) +
                    " does not resolve to an object (freed, zero count, or another object there)";
            break;
         }
         const uint32_t seg = *loc.segment();
         if (seg >= dump.segments.size())
         {
            error = "reachable object " + std::to_string(*a) + " lies in segment " +
                    std::to_string(seg) + ", beyond the store";
            break;
         }
         const auto& info = dump.segments[seg];
         if (info.is_free)
            error = "reachable object " + std::to_string(*a) + " lies in FREE segment " +
                    std::to_string(seg);
         else if (loc.segment_offset() + obj->size() > info.alloc_pos || obj->size() == 0 ||
                  obj->size() > usable)
            error = "reachable object " + std::to_string(*a) + " (offset " +
                    std::to_string(loc.segment_offset()) + ", size " + std::to_string(obj->size()) +
                    ") is outside the allocated part of segment " + std::to_string(seg) +
                    " (alloc_pos " + std::to_string(info.alloc_pos) + ")";
         live[seg] += obj->size();
         out.bytes += obj->size();
         if (!walk_dense<bitset_r2_node>(alloc, obj, counters, ref) &&
             !walk_dense<bitset_r4_node>(alloc, obj, counters, ref) &&
             !walk_dense<full_radix_node>(alloc, obj, counters, ref))
            alloc.type_ops(obj).visit_children(obj, ref);
      }
      out.objects = expected.size();
      if (!error.empty())
      {
         out.error = error;
         return out;
      }
      // every allocated control block against the walk
      uint64_t seen = 0, leaked = 0, zero = 0, wrong = 0;
      std::string first_wrong;
      {
         auto ses = alloc.create_session();
         ses->for_each_live_object(
             [&](sal::ptr_address adr, uint32_t refs, const sal::alloc_header*) {
                auto it = expected.find(*adr);
                if (it == expected.end())
                {
                   refs == 0 ? ++zero : ++leaked;
                   return;
                }
                ++seen;
                if (expect_no_leak ? refs != it->second : refs < it->second)
                {
                   if (wrong++ == 0)
                      first_wrong = "object " + std::to_string(*adr) + " has count " +
                                    std::to_string(refs) + ", the roots hold " +
                                    std::to_string(it->second) + " references";
                }
             });
      }
      if (wrong)
         out.error = std::to_string(wrong) + " reference counts differ from the walk; " + first_wrong;
      else if (seen != expected.size())
         out.error = std::to_string(expected.size() - seen) +
                     " reachable objects have no allocated control block";
      else if (expect_no_leak && (leaked || zero))
         out.error = std::to_string(leaked) + " objects are allocated that no root reaches, " +
                     std::to_string(zero) + " control blocks are allocated with a zero count";
      else if (expect_no_leak && alloc.total_allocated_objects() != expected.size())
         out.error = "the allocator counts " + std::to_string(alloc.total_allocated_objects()) +
                     " objects, the roots reach " + std::to_string(expected.size());
      if (!out.error.empty())
         return out;
      // the shared branch-set counters
      for (auto& [ctr, n] : counters)
         if (const auto have = alloc.iref().count(sal::ptr_address(ctr));
             expect_no_leak ? have != n : have < n)
         {
            out.error = "branch-set counter " + std::to_string(ctr) + " is " +
                        std::to_string(alloc.iref().count(sal::ptr_address(ctr))) + ", " +
                        std::to_string(n) + " nodes share it";
            return out;
         }
      if (expect_no_leak && alloc.iref().used() != counters.size())
      {
         out.error = "the branch-set counter pool has " + std::to_string(alloc.iref().used()) +
                     " counters in use, the roots reach " + std::to_string(counters.size());
         return out;
      }
      out.shared_counters = counters.size();
      // segments
      uint32_t orphans = 0;
      for (size_t s = 0; s < dump.segments.size(); ++s)
      {
         const auto& info = dump.segments[s];
         if (live[s])
            ++out.data_segments;
         if (info.is_free)
            continue;  // (a reachable object in a free segment was reported above)
         if (info.is_read_only)
         {
            // What a frozen segment holds that is not live is what the compactor may reclaim.
            if (expect_no_leak && uint64_t(info.freed_bytes) + live[s] != usable)
            {
               out.error = "segment " + std::to_string(s) + ": freed " +
                           std::to_string(info.freed_bytes) + " + live " + std::to_string(live[s]) +
                           " is not its size " + std::to_string(usable);
               return out;
            }
         }
         else if (info.alloc_pos != 0)
            ++orphans;  // written by a session; no session of this process has written yet
      }
      if (expect_no_leak && orphans)
         out.error = std::to_string(orphans) +
                     " segments hold data but belong to no session and are not compactable";
      return out;
   }

   // ── one life ────────────────────────────────────────────────────────────
   struct life_plan
   {
      uint64_t           seed = 1;
      profile            prof;
      uint32_t           txns    = 40;
      uint32_t           readers = 2;
      std::string        point;  // empty: not armed
      uint64_t           at        = 0;
      bool               counting  = false;
      bool               workload  = true;
      bool               clean_end = true;  // close the store when the workload ends
      sal::recovery_mode recovery  = sal::recovery_mode::none;  // none: the engine decides
      bool               expect_clean = false;                  // the store was closed cleanly
      bool               leaks_allowed = false;                 // after a deferred-cleanup open
      uint32_t           writers = 0x7f;  // which of the seven writers run (bit per writer)
      bool               arm_early = false;  // arm before the open, whatever the point
      uint32_t           hold_versions = 0;  // root 3's writer keeps this many versions alive
      bool (*special)()            = nullptr;
   };

   bool arms_before_open(const std::string& point)
   {
      return point.starts_with("recover:") || point.starts_with("open:") ||
             point.starts_with("repair:");
   }

   // Writers pause while the store's file is near its ceiling, so that the compactor and
   // the provider turn freed segments around before the file would have to grow past it.
   // (The file's size is asked of the file system: the allocator's own dump() reads
   // segment headers that other threads are writing.)
   fs::path g_segment_file;
   void throttle(database&)
   {
      for (int i = 0; i < 2000; ++i)
      {
         struct stat st;
         if (::stat(g_segment_file.c_str(), &st) != 0 ||
             uint64_t(st.st_size) < uint64_t(segment_limit_for_writers) * sal::segment_size)
            return;
         std::this_thread::sleep_for(std::chrono::milliseconds(1));
         if (i > 60)
            return;  // the file never shrinks while open: a pause is all there is
      }
   }

   // Open, verify every root against the campaign state inherited from the parent, audit.
   // Reports what it found; `state` is advanced to it.
   std::shared_ptr<database> open_and_verify(const fs::path& dir, const life_plan& plan,
                                             campaign_state& state)
   {
      auto db = database::open(dir, psitri::open_mode::create_or_open, store_config(),
                               plan.recovery);
      send(m_opened, 0, uint64_t(db->recovery_performed()), uint64_t(db->prior_shutdown()));
      {
         auto rs = db->start_read_session();
         for (uint32_t r = 0; r < data_roots; ++r)
         {
            auto&          st    = state[r];
            auto           c     = rs->create_cursor(r);
            const uint64_t found = stored_u64(c, seq_key);
            // Every acknowledged publication is present; the one in flight is wholly there
            // or wholly absent; nothing else.
            if (found != st.acked && found != st.acked + 1)
               child_fail("root " + std::to_string(r) + " is at version " + std::to_string(found) +
                          ", the last acknowledged publication is " + std::to_string(st.acked));
            replay(st, plan.seed, r, found, plan.prof);
            if (auto d = compare_tree(c, st.model, mix(plan.seed, r, found)); !d.empty())
               child_fail("root " + std::to_string(r) + " at version " + std::to_string(found) +
                          ": " + d);
            st.acked = found;
            send(m_root, r, found);
         }
         if (state[pair_b].version > state[pair_a].version)
            child_fail("the second root of a two-root commit is ahead of the first");
         for (uint32_t r = 0; r < data_roots; ++r)
         {
            auto&          st    = state[r];
            auto           c     = rs->create_cursor(stash_base + r);
            const uint64_t found = stored_u64(c, seq_key);
            const model_map* want = nullptr;
            if (found == st.stash_version)
               want = &st.stash;
            else if (found == st.prev_stash_version && st.version == st.stash_version &&
                     st.stash_acked < st.stash_version)
               want = &st.prev_stash;  // died between the commit and its stash
            if (!want)
               child_fail("stash of root " + std::to_string(r) + " is at version " +
                          std::to_string(found) + ", expected " + std::to_string(st.stash_version) +
                          " (acknowledged " + std::to_string(st.stash_acked) + ")");
            if (auto d = compare_tree(c, *want, mix(plan.seed, r, found)); !d.empty())
               child_fail("stash of root " + std::to_string(r) + " at version " +
                          std::to_string(found) + ": " + d);
            send(m_stash, r, found);
         }
      }
      const auto a = audit(*db, !plan.leaks_allowed);
      if (!a.error.empty())
         child_fail("audit: " + a.error);
      send(m_audit, uint32_t(a.shared_counters), a.objects, a.data_segments);
      return db;
   }

   template <class Session>
   void stash_now(Session& ws, uint32_t r, uint64_t version)
   {
      ws.set_root(stash_base + r, ws.get_root(r));  // two roots now share one tree
      send(m_ack, stash_base + r, version);
   }

   void transaction_writer(database& db, const life_plan& plan, uint32_t r, root_state& st,
                           std::atomic<bool>& stop)
   {
      auto ws = db.start_write_session();
      // Versions of the root kept alive while it is written on: every version of a dense
      // router shares its branch sets with the others through one-byte counters, so more
      // than 255 live versions take the counters to their limit, and dropping them in
      // bursts has the release thread giving shares back while the writer takes them.
      std::deque<decltype(ws->get_root(r))> versions;
      const uint32_t hold = r == 3 ? plan.hold_versions : 0;
      for (uint32_t n = 0; n < plan.txns && !stop.load(std::memory_order_relaxed); ++n)
      {
         if (hold)
         {
            versions.push_back(ws->get_root(r));
            if (versions.size() > hold)
               versions.erase(versions.begin(), versions.begin() + (n % 7 == 0 ? hold / 2 : 1));
         }
         const uint64_t k = st.version + 1;
         if (mix(plan.seed ^ 0xD00D, r, k) % 5 == 0 && !reverts(r, k))
         {
            // work that is thrown away: nothing of it may reach the root
            root_state scratch = st;
            auto       tx      = ws->start_transaction(r);
            apply_publication(&tx, ws.get(), scratch, plan.seed ^ 0xD00D, r, k, plan.prof);
            if (k % 2)
               tx.abort();
         }
         {
            auto tx = ws->start_transaction(r);
            if (reverts(r, k))
               (void)tx.primary().set_root(ws->get_root(stash_base + r));
            apply_publication(&tx, ws.get(), st, plan.seed, r, k, plan.prof);
            tx.commit();
         }
         send(m_ack, r, k);  // after commit() returned
         if (stash_scheduled(k))
            stash_now(*ws, r, k);
         if (n % 8 == 7)
            throttle(db);
      }
   }
   void pair_writer(database& db, const life_plan& plan, root_state& a, root_state& b,
                    std::atomic<bool>& stop)
   {
      auto ws = db.start_write_session();
      if (b.version < a.version)
      {
         // The last life died between the two root stores of one commit, which is allowed:
         // roots are published one after another. Bring the second root level.
         auto tx = ws->start_transaction(pair_b);
         apply_publication(&tx, ws.get(), b, plan.seed, pair_b, b.version + 1, plan.prof);
         tx.commit();
         send(m_ack, pair_b, b.version);
         if (stash_scheduled(b.version))
            stash_now(*ws, pair_b, b.version);
      }
      for (uint32_t n = 0; n < plan.txns && !stop.load(std::memory_order_relaxed); ++n)
      {
         const uint64_t k = a.version + 1;
         {
            auto  tx    = ws->start_transaction(pair_a);
            auto& other = tx.open_root(pair_b);
            apply_publication(&tx, ws.get(), a, plan.seed, pair_a, k, plan.prof);
            apply_publication(&other, ws.get(), b, plan.seed, pair_b, k, plan.prof);
            tx.commit();  // publishes pair_a, then pair_b
         }
         send(m_ack, pair_a, k);
         send(m_ack, pair_b, k);
         if (stash_scheduled(k))
         {
            stash_now(*ws, pair_a, k);
            stash_now(*ws, pair_b, k);
         }
         if (n % 8 == 7)
            throttle(db);
      }
   }
   // The node-local root: the session builds a tree outside any transaction, publishes it
   // with set_root, and goes on editing the tree it holds.
   void keep_writer(database& db, const life_plan& plan, root_state& st, std::atomic<bool>& stop)
   {
      auto ws   = db.start_write_session();
      auto mine = ws->get_root(keep_root);
      // A tree of the session's own that is never published and is edited across the
      // session's publications: what it wrote before a publication is frozen by it, so the
      // next edit of a node only this tree owns has to move the node.
      auto                               side = ws->create_temporary_tree();
      std::map<std::string, std::string> side_model;
      std::mt19937_64                    side_rng(mix(plan.seed, 0x51DE, st.version));
      for (uint32_t n = 0; n < plan.txns && !stop.load(std::memory_order_relaxed); ++n)
      {
         const uint64_t k = st.version + 1;
         {
            auto wt = ws->start_write_transaction(std::move(side));
            for (int i = 0; i < 6; ++i)
            {
               const std::string key = key_of(uint32_t(side_rng() % 300));
               if (side_rng() % 4 == 0)
               {
                  wt.remove(key);
                  side_model.erase(key);
               }
               else
               {
                  const std::string v(size_t(side_rng() % 400), char('a' + i));
                  wt.upsert(key, v);
                  side_model[key] = v;
               }
            }
            side = wt.get_tree();
         }
         if (mix(plan.seed ^ 0xD00D, keep_root, k) % 5 == 0 && !reverts(keep_root, k))
         {
            root_state scratch = st;
            auto       wt      = ws->start_write_transaction(mine);  // a copy: edits are dropped
            apply_publication(&wt, ws.get(), scratch, plan.seed ^ 0xD00D, keep_root, k, plan.prof);
         }
         auto wt = reverts(keep_root, k)
                       ? ws->start_write_transaction(ws->get_root(stash_base + keep_root))
                       : k % 2 ? ws->start_write_transaction(std::move(mine))
                               : ws->start_write_transaction(mine);
         apply_publication(&wt, ws.get(), st, plan.seed, keep_root, k, plan.prof);
         mine = wt.get_tree();
         ws->set_root(keep_root, mine);  // the session keeps `mine`
         send(m_ack, keep_root, k);
         if (stash_scheduled(k))
            stash_now(*ws, keep_root, k);
         if (n % 8 == 7)
            throttle(db);
      }
      auto     c = side.snapshot_cursor();
      auto     it = side_model.begin();
      for (bool ok = c.seek_begin(); ok; ok = c.next(), ++it)
         if (it == side_model.end() || c.key() != it->first ||
             c.template value<std::string>() != it->second)
            child_fail("the session's unpublished tree differs from what was written to it");
      if (it != side_model.end())
         child_fail("the session's unpublished tree lost keys");
   }
   // The node's main root: a tree built outside, put in place of the root by a transaction.
   void replace_writer(database& db, const life_plan& plan, root_state& st, std::atomic<bool>& stop)
   {
      auto ws = db.start_write_session();
      for (uint32_t n = 0; n < plan.txns && !stop.load(std::memory_order_relaxed); ++n)
      {
         const uint64_t k  = st.version + 1;
         auto           wt = ws->start_write_transaction(
             ws->get_root(reverts(replace_root, k) ? stash_base + replace_root : replace_root));
         apply_publication(&wt, ws.get(), st, plan.seed, replace_root, k, plan.prof);
         {
            auto tx = ws->start_transaction(replace_root);
            (void)tx.primary().set_root(wt.get_tree());
            tx.commit();
         }
         send(m_ack, replace_root, k);
         if (stash_scheduled(k))
            stash_now(*ws, replace_root, k);
         if (n % 8 == 7)
            throttle(db);
      }
   }
   // A reader: snapshots of any root, some held while the writers move on. A snapshot is
   // checked against the sum its own publication stored in it.
   void reader(database& db, uint64_t seed, std::atomic<bool>& stop)
   {
      auto            rs = db.start_read_session();
      std::mt19937_64 rng(seed);
      std::deque<engine::shared_tree> held;
      auto check = [&](auto& c, const char* what) {
         uint64_t sum = 0, n = 0;
         const bool backwards = rng() % 4 == 0;
         for (bool ok = backwards ? c.seek_last() : c.seek_begin(); ok;
              ok      = backwards ? c.prev() : c.next())
         {
            const std::string key(c.key());
            if (key[0] == '~')
               continue;
            ++n;
            if (c.is_subtree())
               sum ^= entry_hash(key, entry{nullptr, std::make_shared<submap>()});
            else
            {
               auto v = c.template value<std::string>();
               if (!v)
                  child_fail(std::string(what) + ": a key without a readable value");
               sum ^= entry_hash(key, entry{std::make_shared<std::string>(std::move(*v)), nullptr});
            }
         }
         if (sum != stored_u64(c, sum_key))
            child_fail(std::string(what) + ": a snapshot of " + std::to_string(n) +
                       " keys does not match the sum its publication stored");
      };
      while (!stop.load(std::memory_order_relaxed))
      {
         const uint32_t root = uint32_t(rng() % (2 * data_roots));
         {
            auto c = rs->create_cursor(root);
            check(c, "reader");
         }
         held.push_back(rs->get_root(root));
         if (held.size() > 3)
         {
            auto c = rs->create_cursor(held.front());
            check(c, "reader of a held snapshot");
            held.pop_front();
         }
         std::this_thread::sleep_for(std::chrono::microseconds(200 + rng() % 2000));
      }
   }

   void run_child(const fs::path& dir, const life_plan& plan, campaign_state state)
   {
      crash::install();
      g_segment_file = dir / "segs";
      crash::counting.store(plan.counting);
      crash::special.store(plan.special);
      const bool early = arms_before_open(plan.point) || plan.arm_early;
      if (early)
         crash::arm(plan.point, plan.at);
      {
         auto db = open_and_verify(dir, plan, state);
         if (plan.workload)
         {
            {
               // a stash whose commit was the last thing the previous life did
               auto ws = db->start_write_session();
               auto rs = db->start_read_session();
               for (uint32_t r = 0; r < data_roots; ++r)
               {
                  auto c = rs->create_cursor(stash_base + r);
                  if (stored_u64(c, seq_key) != state[r].stash_version)
                     stash_now(*ws, r, state[r].stash_version);
               }
            }
            if (!early)
               crash::arm(plan.point, plan.at);
            send(m_ready);
            std::atomic<bool>        stop{false};
            std::vector<std::thread> writers, readers;
            auto guard = [](auto fn) {
               return [fn]() {
                  try
                  {
                     fn();
                  }
                  catch (const std::exception& e)
                  {
                     child_fail(std::string("exception in the workload: ") + e.what());
                  }
               };
            };
            for (uint32_t r = 0; r < 4; ++r)
               if (plan.writers >> r & 1)
                  writers.emplace_back(
                      guard([&, r] { transaction_writer(*db, plan, r, state[r], stop); }));
            if (plan.writers >> 4 & 1)
               writers.emplace_back(
                   guard([&] { pair_writer(*db, plan, state[pair_a], state[pair_b], stop); }));
            if (plan.writers >> 5 & 1)
               writers.emplace_back(
                   guard([&] { keep_writer(*db, plan, state[keep_root], stop); }));
            if (plan.writers >> 6 & 1)
               writers.emplace_back(
                   guard([&] { replace_writer(*db, plan, state[replace_root], stop); }));
            for (uint32_t i = 0; i < plan.readers; ++i)
               readers.emplace_back(guard([&, i] { reader(*db, mix(plan.seed, 77, i), stop); }));
            for (auto& t : writers)
               t.join();
            stop.store(true);
            for (auto& t : readers)
               t.join();
            send(m_done);
         }
         if (!plan.clean_end)
         {
            // the workload is over and the process just stops, as a killed node does
            send(m_dying, 0, 0, 0, "(end of life)");
            ::kill(::getpid(), SIGKILL);
            for (;;)
               ::pause();
         }
      }
      if (const uint64_t n = sal::testing::writes_failed_inside.load())
         child_fail(std::to_string(n) + " writes failed after they had begun (refusals_inside_writes)");
      send(m_closed);
      if (plan.counting)
         for (auto& [name, n] : crash::counts())
            send(m_count, 0, n, 0, name);
      ::_exit(0);
   }

   // ── the parent ──────────────────────────────────────────────────────────
   void wait_for_store_lock(const fs::path& dir)
   {
      // A killed process's descriptors are closed as part of its exit, which need not be
      // complete when waitpid returns; the store's files are locked without waiting.
      const auto file = dir / "ptrs" / "header.bin";
      if (!fs::exists(file))
         return;
      for (int attempt = 0; attempt < 10000; ++attempt)
      {
         const int fd = ::open(file.c_str(), O_RDONLY);
         if (fd < 0)
            return;
         const bool unlocked = ::flock(fd, LOCK_EX | LOCK_NB) == 0;
         if (unlocked)
            ::flock(fd, LOCK_UN);
         ::close(fd);
         if (unlocked)
            return;
         std::this_thread::sleep_for(std::chrono::milliseconds(1));
      }
      throw std::runtime_error("the dead child's lock on the store was never released");
   }

   struct life_result
   {
      bool                            opened = false, ready = false, done = false, closed = false;
      bool                            killed_by_parent = false, timed_out = false;
      int                             exit_code   = -1;  // -1: died of a signal
      int                             term_signal = 0;
      uint64_t                        recovery = 0, prior = 0;
      std::string                     died_at;  // the crash point the child reported dying at
      std::string                     failure;  // from the child, or about the child
      std::map<std::string, uint64_t> counts;
      uint64_t                        acks = 0, roots_verified = 0, audited_objects = 0;
      uint64_t                        audited_counters = 0;
      bool                            audited = false;
   };

   // Run one life. `state` follows what the child reports: verified versions, then acks.
   // kill_after_ready_us >= 0: the parent kills the child that long after it reports ready.
   life_result run_life(const fs::path& dir, const life_plan& plan, campaign_state& state,
                        int64_t kill_after_ready_us = -1, int timeout_s = 120)
   {
      wait_for_store_lock(dir);
      int fds[2];
      if (::pipe(fds) != 0)
         throw std::runtime_error("pipe failed");
      std::fflush(stdout);
      std::fflush(stderr);
      const pid_t pid = ::fork();
      if (pid < 0)
         throw std::runtime_error("fork failed");
      if (pid == 0)
      {
         ::close(fds[0]);
         g_out = fds[1];
         try
         {
            run_child(dir, plan, state);
         }
         catch (const std::exception& e)
         {
            child_fail(std::string("exception: ") + e.what());
         }
         ::_exit(0);
      }
      ::close(fds[1]);
      life_result res;
      const auto  start    = std::chrono::steady_clock::now();
      auto        deadline = start + std::chrono::seconds(timeout_s);
      std::optional<std::chrono::steady_clock::time_point> kill_at;
      auto handle = [&](const message& m) {
         switch (m.type)
         {
            case m_opened:
               res.opened   = true;
               res.recovery = m.a;
               res.prior    = m.b;
               break;
            case m_root:
               replay(state[m.root], plan.seed, m.root, m.a, plan.prof);
               state[m.root].acked = m.a;
               ++res.roots_verified;
               break;
            case m_stash:
               ++res.roots_verified;
               break;
            case m_audit:
               res.audited         = true;
               res.audited_objects = m.a;
               res.audited_counters = m.root;
               break;
            case m_ready:
               res.ready = true;
               if (kill_after_ready_us >= 0)
                  kill_at = std::chrono::steady_clock::now() +
                            std::chrono::microseconds(kill_after_ready_us);
               break;
            case m_ack:
               ++res.acks;
               if (m.root < data_roots)
               {
                  // (the model itself is advanced by the next life's verification)
                  if (m.a != state[m.root].acked + 1 && res.failure.empty())
                     res.failure = "harness: acknowledgement out of order";
                  state[m.root].acked = m.a;
               }
               else
                  state[m.root - stash_base].stash_acked = m.a;
               break;
            case m_dying:
               res.died_at = m.text;
               break;
            case m_count:
               res.counts[m.text] += m.a;
               break;
            case m_fail:
               if (res.failure.empty())
                  res.failure = m.text;
               break;
            case m_done:
               res.done = true;
               break;
            case m_closed:
               res.closed = true;
               break;
            default:
               break;
         }
      };
      for (;;)
      {
         auto now  = std::chrono::steady_clock::now();
         auto wake = deadline;
         if (kill_at && *kill_at < wake)
            wake = *kill_at;
         if (now >= wake)
         {
            if (!(kill_at && now >= *kill_at))
               res.timed_out = true;
            res.killed_by_parent = true;
            ::kill(pid, SIGKILL);
            kill_at.reset();
            deadline = now + std::chrono::seconds(30);
            if (res.timed_out)
               break;
            continue;
         }
         pollfd     p{fds[0], POLLIN, 0};
         const auto ms =
             std::chrono::duration_cast<std::chrono::milliseconds>(wake - now).count();
         const int ready = ::poll(&p, 1, int(std::max<int64_t>(1, ms)));
         if (ready <= 0)
            continue;
         message       m;
         const ssize_t n = ::read(fds[0], &m, sizeof(m));
         if (n == 0)
            break;  // the child is gone and everything it wrote has been read
         if (n == ssize_t(sizeof(m)))
            handle(m);
      }
      ::close(fds[0]);
      int status = 0;
      ::waitpid(pid, &status, 0);
      if (WIFEXITED(status))
         res.exit_code = WEXITSTATUS(status);
      else if (WIFSIGNALED(status))
         res.term_signal = WTERMSIG(status);
      if (res.timed_out && res.failure.empty())
         res.failure = std::string("the child did not finish in ") + std::to_string(timeout_s) +
                       " s (" + (res.opened ? "after opening the store" : "the open did not return") +
                       ")";
      if (res.failure.empty() && res.term_signal && res.term_signal != SIGKILL)
         res.failure = std::string("the child died of signal ") + std::to_string(res.term_signal) +
                       (res.opened ? "" : " while opening the store");
      if (res.failure.empty() && res.exit_code > 0)
         res.failure = "the child exited with code " + std::to_string(res.exit_code);
      return res;
   }

   struct campaign
   {
      std::unique_ptr<temporary_directory> dir;
      campaign_state                       state;
      uint64_t                             seed;
      profile                              prof;
      bool                                 dirty = false;  // the last life did not close the store
      bool unknown = false;  // it died where the test cannot tell which side of the record
      // totals
      uint64_t lives = 0, deaths = 0, deaths_in_recovery = 0, clean_closes = 0;
      uint64_t publications = 0, roots_verified = 0, audits = 0, stores = 0;
      uint64_t objects_audited = 0, max_objects = 0, max_counters = 0;
      std::map<std::string, uint64_t> deaths_at;
      std::vector<std::string>        failures;
      bool                            verbose = env_u64("LGE_CRASH_VERBOSE", 0) != 0;

      explicit campaign(uint64_t s) : seed(s) { fresh_store(); }
      void fresh_store()
      {
         dir = std::make_unique<temporary_directory>();
         state = {};
         dirty   = false;
         unknown = false;
         ++stores;
      }
      life_plan plan() const
      {
         life_plan p;
         p.seed = seed;
         p.prof = prof;
         p.txns = uint32_t(env_u64("LGE_CRASH_TXNS", 60));
         return p;
      }
      // Run a life and check what it reported against how the store was left before it.
      life_result life(life_plan p, int64_t kill_after_us = -1)
      {
         const bool was_dirty = dirty;
         auto       res       = run_life(dir->path, p, state, kill_after_us);
         ++lives;
         publications += res.acks;
         roots_verified += res.roots_verified;
         audits += res.audited;
         objects_audited += res.audited_objects;
         max_objects  = std::max(max_objects, res.audited_objects);
         max_counters = std::max(max_counters, res.audited_counters);
         const bool died = res.term_signal == SIGKILL;
         if (died)
         {
            ++deaths;
            if (!res.opened)
               ++deaths_in_recovery;
            if (!res.died_at.empty())
               ++deaths_at[res.died_at];
         }
         if (res.closed)
            ++clean_closes;
         std::string failure = res.failure;
         if (failure.empty() && res.opened && p.recovery == sal::recovery_mode::none && !unknown)
         {
            const auto want = was_dirty ? sal::recovery_mode::app_crash : sal::recovery_mode::none;
            if (sal::recovery_mode(res.recovery) != want)
               failure = "the open ran recovery mode " + std::to_string(res.recovery) + ", expected " +
                         std::to_string(int(want)) + " (prior shutdown state " +
                         std::to_string(res.prior) + ")";
         }
         if (verbose || !failure.empty())
            std::printf("  life %llu: point '%s' n=%llu %s -> %s%s%s, %llu acks%s%s\n",
                        (unsigned long long)lives, p.point.c_str(), (unsigned long long)p.at,
                        was_dirty ? "(after a death)" : "(after a clean close)",
                        died ? "died" : res.closed ? "closed" : "ended",
                        res.died_at.empty() ? "" : " at ", res.died_at.c_str(),
                        (unsigned long long)res.acks, failure.empty() ? "" : "  FAILURE: ",
                        failure.c_str());
         if (!failure.empty())
         {
            failures.push_back("life " + std::to_string(lives) + " (point '" + p.point + "' n=" +
                               std::to_string(p.at) + (was_dirty ? ", after a death" : "") +
                               "): " + failure);
            fresh_store();  // what the store holds now is not known: start another
            res.failure = failure;
            return res;
         }
         // How the store was left. The shutdown record is written as the open's last step
         // and the clean record as the close's last, so a death right around either can
         // have fallen on either side of it.
         const bool was_unknown = unknown;
         unknown                = false;
         if (res.closed || res.died_at == "close:clean_record_written")
            dirty = false;
         else if (!res.opened)
         {
            if (res.died_at == "open:record_written" || res.died_at == "open:threads_started")
               dirty = true;
            else if (!was_dirty || was_unknown)
               unknown = res.died_at.empty() || was_unknown;  // a clean store stays clean
         }
         else if (res.done && res.died_at.empty())
            unknown = true;  // killed by the parent somewhere in the close
         else
            dirty = true;
         return res;
      }
      void absorb(const campaign& o)
      {
         lives += o.lives, deaths += o.deaths, deaths_in_recovery += o.deaths_in_recovery;
         clean_closes += o.clean_closes, publications += o.publications;
         roots_verified += o.roots_verified, audits += o.audits, stores += o.stores;
         objects_audited += o.objects_audited;
         max_objects  = std::max(max_objects, o.max_objects);
         max_counters = std::max(max_counters, o.max_counters);
         for (auto& [name, n] : o.deaths_at)
            deaths_at[name] += n;
         failures.insert(failures.end(), o.failures.begin(), o.failures.end());
      }
      void summary(const char* title) const
      {
         std::printf("%s: %llu lives on %llu stores, %llu deaths (%llu before the open returned), "
                     "%llu clean closes, %llu publications acknowledged, %llu root checks, %llu "
                     "audits (%llu object counts checked, largest store %llu objects, %llu "
                     "branch-set counters), %zu failures\n",
                     title, (unsigned long long)lives, (unsigned long long)stores,
                     (unsigned long long)deaths, (unsigned long long)deaths_in_recovery,
                     (unsigned long long)clean_closes, (unsigned long long)publications,
                     (unsigned long long)roots_verified, (unsigned long long)audits,
                     (unsigned long long)objects_audited, (unsigned long long)max_objects,
                     (unsigned long long)max_counters, failures.size());
         for (auto& f : failures)
            std::printf("  FAILURE %s\n", f.c_str());
         std::fflush(stdout);
      }
   };
}  // namespace

TEST_CASE("large engine: a workload with no death verifies and audits", "[large-crash][smoke]")
{
   campaign c(env_u64("LGE_CRASH_SEED", 1));
   for (int i = 0; i < 3; ++i)
   {
      auto p = c.plan();
      auto r = c.life(p);
      REQUIRE(r.failure == "");
      REQUIRE(r.closed);
   }
   // and one that just stops
   auto p      = c.plan();
   p.clean_end = false;
   auto r      = c.life(p);
   REQUIRE(r.failure == "");
   p           = c.plan();
   p.workload  = false;
   r           = c.life(p);
   REQUIRE(r.failure == "");
   REQUIRE(sal::recovery_mode(r.recovery) == sal::recovery_mode::app_crash);
   c.summary("no-death workload");
   REQUIRE(c.failures.empty());
}

TEST_CASE("large engine: death at every crash point", "[large-crash][points]")
{
   const uint64_t seed   = env_u64("LGE_CRASH_SEED", 1);
   const uint64_t rounds = env_u64("LGE_CRASH_ROUNDS", 3);
   const auto     only   = env_str("LGE_CRASH_POINT");
   campaign       c(seed);
   std::mt19937_64 rng(mix(seed, 4242));

   // How often each point is passed: in a life that follows a death (so the open recovers),
   // runs the workload and closes.
   std::map<std::string, uint64_t> passes;
   {
      auto p      = c.plan();
      p.clean_end = false;
      REQUIRE(c.life(p).failure == "");
      p          = c.plan();
      p.counting = true;
      auto r     = c.life(p);
      REQUIRE(r.failure == "");
      REQUIRE(r.closed);
      passes = r.counts;
      if (env_u64("LGE_CRASH_VERBOSE", 0))
         for (auto& [name, n] : passes)
            std::printf("  passes of %s in one life: %llu\n", name.c_str(), (unsigned long long)n);
   }
   std::vector<std::string> points;
   for (const char* name : all_points)
      if (only.empty() || only == name)
         points.push_back(name);
   std::vector<std::string> recovery_points;
   for (auto& name : points)
      if (name.starts_with("recover:"))
         recovery_points.push_back(name);

   std::set<std::string> never_passed;
   for (uint64_t round = 0; round < rounds; ++round)
      for (auto& name : points)
      {
         const uint64_t seen = passes.count(name) ? passes[name] : 0;
         if (seen == 0)
            never_passed.insert(name);
         // the first pass, then anywhere in what a life passes
         const uint64_t at = round == 0 || seen <= 1 ? 1 : 1 + rng() % seen;
         auto           p  = c.plan();
         p.point           = name;
         p.at              = at;
         if (name.starts_with("recover:") && !c.dirty)
         {
            // recovery has to have something to recover: a death first
            auto q      = c.plan();
            q.clean_end = false;
            c.life(q, int64_t(rng() % 150000));
         }
         p.counting = true;  // (a life that closes reports what it passed)
         auto r     = c.life(p);
         for (auto& [point, n] : r.counts)
            passes[point] = std::max(passes[point], n);
         if (r.failure.empty() && r.died_at != name && round == 0)
         {
            // Not reached on a store that has been written to for a while: some points
            // are only passed while a store is new (its file growing, its first open).
            campaign young(seed + 7);
            young.verbose = c.verbose;
            auto q        = young.plan();
            q.point       = name;
            q.at          = 1;
            auto y        = young.life(q);
            if (y.failure.empty() && young.dirty)
            {
               q          = young.plan();
               q.workload = false;
               young.life(q);
            }
            c.absorb(young);
         }
         if (r.failure.empty() && !r.opened && rng() % 2 == 0 && !recovery_points.empty())
         {
            // it died while recovering: die once more in the recovery of that
            auto q  = c.plan();
            q.point = recovery_points[rng() % recovery_points.size()];
            q.at    = 1 + rng() % 3;
            c.life(q);
         }
      }
   // A second chance for the points no life has died at yet: the store has grown since
   // their turn (wide routers, long release queues), and more is known about how often
   // each is passed.
   for (int chance = 0; chance < 8; ++chance)
      for (auto& name : points)
      {
         if (c.deaths_at.count(name) || !passes.count(name) || passes[name] == 0)
            continue;
         if (name.starts_with("recover:") && !c.dirty)
         {
            auto q      = c.plan();
            q.clean_end = false;
            c.life(q, int64_t(rng() % 150000));
         }
         auto p     = c.plan();
         p.point    = name;
         p.at       = chance % 2 ? 1 : 1 + rng() % std::max<uint64_t>(1, passes[name] / 2);
         p.counting = true;
         auto r     = c.life(p);
         for (auto& [point, n] : r.counts)
            passes[point] = std::max(passes[point], n);
      }
   // whatever the last death left is recovered and checked
   {
      auto p     = c.plan();
      p.workload = false;
      c.life(p);
   }
   c.summary("death at every crash point");
   std::vector<std::string> not_died;
   for (auto& name : points)
      if (!c.deaths_at.count(name))
         not_died.push_back(name);
   std::printf("crash points: %zu, died at %zu; never died at:", points.size(),
               points.size() - not_died.size());
   (void)never_passed;
   for (auto& name : not_died)
      std::printf(" %s%s", name.c_str(),
                  passes.count(name) && passes[name] ? "" : "(never passed)");
   // Every marker must have been died at, except those named here with the reason. One
   // that is listed as unreachable and is passed after all, or a new marker no life dies
   // at, fails the test.
   static const std::map<std::string, const char*> unreachable = {
       {"cb:zone_files_grown", "passed when a store is created (a second zone of control "
                               "blocks needs two million objects): the [creation] case dies here"},
       {"cb:zone_initialized", "passed when a store is created (a second zone of control "
                               "blocks needs two million objects): the [creation] case dies here"},
       {"range:last_share_released", "needs the release thread to return every other share "
                                     "between two instructions of the writer"},
       {"range:rehome_children_retained", "needs a full region of share counters"},
       {"range:rehome_left_shared", "needs a full region of share counters"},
       {"range:rehomed", "needs a full region of share counters"},
       {"router:grown", "a divider router that cannot take a branch in place: not produced"},
       {"clone:saturated_children_retained", "255 live versions: the [versions] case dies here"},
       {"clone:saturated_shares_returned", "255 live versions: the [versions] case dies here"},
       {"clone:saturated_reborn", "255 live versions: the [versions] case dies here"},
       {"provider:growth_refused", "the store at its limit: the [full] case dies here"},
       // gofractally/psitri#52: the queue of prepared segments that are not to be pinned
       // is filled only for a session that takes from it, and none does
       // (allocator_session::set_alloc_to_pinned is private and unused).
       {"provider:spare_taken", "needs a session that does not allocate to pinned segments"},
       {"provider:spare_prepared", "needs a session that does not allocate to pinned segments"},
       {"provider:spare_marked_queued",
        "needs a session that does not allocate to pinned segments"},
       {"provider:spare_pushed", "needs a session that does not allocate to pinned segments"},
       {"provider:spare_take_free", "needs a session that does not allocate to pinned segments"},
       {"provider:surplus_popped", "write sessions that close while the store stays open, "
                                   "leaving more segments prepared than sessions: the "
                                   "[provider] case dies here"},
       {"provider:surplus_word_free", "as provider:surplus_popped: the [provider] case dies here"},
       {"provider:surplus_bit_set", "as provider:surplus_popped: the [provider] case dies here"},
       {"segment:refused", "a writer refused at the limit: the [full] case dies here"},
       {"segment:none_left", "needs an allocation no operation announced, on a store that "
                             "cannot grow: every write announces what it needs"},
       {"open:header_built", "passed when a store is created: the [creation] case dies here"},
       {"provider:demand_grown", "a value of many segments: the [full] case dies here"},
       {"block:reservation_refused", "a refused reservation: the [full] case dies here"},
       {"cb:zone_growth_refused", "a zone of control blocks the disk has no room for: the "
                                  "[full] case dies here"},
       {"segment:metadata_refused", "no control block left and no zone to be had: the "
                                    "[full] case dies here"},
   };
   // Markers a life cannot be sent to die at with certainty: passed only when something
   // else has happened first, and died at when that happens to come up.
   //  - segment:unallocated: passed only when two threads race.
   //  - recover:unreachable_cb_reset: passed in a recovery only when the death before it
   //    left control blocks that no root reaches (it came in the middle of a write).
   //    Whether that is so when this marker's turn comes depends on where the lives
   //    before it died, and that on timing: in an optimized build it comes up in most
   //    campaigns, in an assert-enabled one (and on a busy machine) in fewer than half.
   //  - close:queued_release_done: passed only when a release was queued after the
   //    release thread's last pass and before it stopped (release_loop does not drain on
   //    its way out; drain_releases_stopped finishes what is left, and this marker is
   //    in it). It was listed as unreachable, "the release thread empties its queues
   //    before it stops", which holds on an idle machine and failed once in seven
   //    whole-suite runs on a busy one.
   static const std::set<std::string> rare = {"segment:unallocated",
                                              "recover:unreachable_cb_reset",
                                              "close:queued_release_done"};
   if (only.empty() && rounds >= 3)
   {
      for (auto& name : not_died)
      {
         INFO("no life died at crash point " << name);
         CHECK((unreachable.count(name) || rare.count(name)));
      }
      for (auto& [name, why] : unreachable)
      {
         INFO(name << " is listed as unreachable (" << why << ") but was passed");
         CHECK((!passes.count(name) || passes[name] == 0 || std::string(why).find("] case dies here") != std::string::npos));
      }
   }
   std::printf("\n");
   if (env_u64("LGE_CRASH_VERBOSE", 0))
      for (auto& [name, n] : c.deaths_at)
         std::printf("  deaths at %s: %llu\n", name.c_str(), (unsigned long long)n);
   REQUIRE(c.failures.empty());
}

TEST_CASE("large engine: death at random moments", "[large-crash][random]")
{
   const uint64_t  seed  = env_u64("LGE_CRASH_SEED", 1);
   const uint64_t  kills = env_u64("LGE_CRASH_RANDOM", 30);
   campaign        c(seed + 1000);
   std::mt19937_64 rng(mix(seed, 99));
   for (uint64_t i = 0; i < kills; ++i)
   {
      auto p = c.plan();
      p.txns = uint32_t(env_u64("LGE_CRASH_TXNS", 120));
      if (i % 9 == 8)
         c.life(p);  // now and then a life that closes the store
      else
      {
         p.clean_end = false;  // (a life the kill comes too late for stops by itself)
         c.life(p, int64_t(rng() % 3 == 0 ? rng() % 3000 : rng() % 500000));
      }
   }
   auto p     = c.plan();
   p.workload = false;
   c.life(p);
   c.summary("death at random moments");
   REQUIRE(c.failures.empty());
}

namespace
{
   // Run `fn` in a forked child; what went wrong, or empty. A failure in the child (an
   // abort, a fault, an exception, a failed check) must not take the test process with it.
   std::vector<std::string>* g_notes = nullptr;  // where in_child puts the child's m_note texts
   // How many writes a child means to have fail after they had begun (the [fault] cases
   // make them); every other child must end with none. Checked as each child ends.
   uint64_t g_failed_inside_expected = 0;
   void check_writes_failed_inside()
   {
      const uint64_t counted = sal::testing::writes_failed_inside.load();
      if (counted != g_failed_inside_expected)
         child_fail(std::to_string(counted) + " writes failed after they had begun "
                    "(refusals_inside_writes); the test expected " +
                    std::to_string(g_failed_inside_expected));
   }
   template <class Fn>
   std::string in_child(Fn&& fn, int timeout_s = 120)
   {
      int fds[2];
      if (::pipe(fds) != 0)
         throw std::runtime_error("pipe failed");
      std::fflush(stdout);
      std::fflush(stderr);
      const pid_t pid = ::fork();
      if (pid == 0)
      {
         ::close(fds[0]);
         g_out = fds[1];
         if (env_u64("LGE_CRASH_BACKTRACE", 0))
            for (int sig : {SIGBUS, SIGSEGV, SIGABRT})
               ::signal(sig, [](int s) {
                  void* frames[48];
                  ::backtrace_symbols_fd(frames, ::backtrace(frames, 48), 2);
                  ::signal(s, SIG_DFL);
                  ::raise(s);
               });
         try
         {
            fn();
         }
         catch (const std::exception& e)
         {
            child_fail(std::string("exception: ") + e.what());
         }
         check_writes_failed_inside();
         ::_exit(0);
      }
      ::close(fds[1]);
      std::string failure;
      const auto  deadline = std::chrono::steady_clock::now() + std::chrono::seconds(timeout_s);
      for (;;)
      {
         if (std::chrono::steady_clock::now() > deadline)
         {
            ::kill(pid, SIGKILL);
            failure = "the child did not finish in " + std::to_string(timeout_s) + " s";
            break;
         }
         pollfd p{fds[0], POLLIN, 0};
         if (::poll(&p, 1, 100) <= 0)
            continue;
         message       m;
         const ssize_t n = ::read(fds[0], &m, sizeof(m));
         if (n == 0)
            break;
         if (n == ssize_t(sizeof(m)) && m.type == m_fail && failure.empty())
            failure = m.text;
         if (n == ssize_t(sizeof(m)) && m.type == m_note && g_notes)
         {
            if (m.a && !g_notes->empty())
               g_notes->back() += m.text;  // the rest of a long note
            else
               g_notes->push_back(m.text);
         }
      }
      ::close(fds[0]);
      int status = 0;
      ::waitpid(pid, &status, 0);
      if (failure.empty() && WIFSIGNALED(status))
         failure = "the child died of signal " + std::to_string(WTERMSIG(status));
      if (failure.empty() && WIFEXITED(status) && WEXITSTATUS(status) != 0)
         failure = "the child exited with code " + std::to_string(WEXITSTATUS(status));
      return failure;
   }
   void check(bool ok, const std::string& what)
   {
      if (!ok)
         child_fail(what);
   }
}  // namespace

// A subtree stored at a key whose part after the page's common prefix does not fit a page
// record goes into an external record. When the page is full, the insert is retried after a
// split; the first attempt's record must not take the subtree with it.
TEST_CASE("large engine: a subtree at a long key survives the page split that stores it",
          "[large-crash][subtree]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::create_only, store_config());
      std::map<std::string, submap> want;
      for (uint32_t round = 0; round < 4; ++round)
      {
         auto ws = db->start_write_session();
         auto tx = ws->start_transaction(0);
         for (uint32_t i = 0; i < 120; ++i)
         {
            char name[16];
            std::snprintf(name, sizeof(name), "s/%03u", (i * 7 + round) % 200);
            const std::string key = name + std::string(140 + i % 90, 'q');
            submap            s;
            for (uint32_t j = 0; j < 3 + i % 5; ++j)
               s["sub/" + std::to_string(j)] = std::string(20 + i, char('a' + j));
            auto wt = ws->start_write_transaction(ws->create_temporary_tree());
            for (auto& [k, v] : s)
               wt.upsert(k, v);
            tx.upsert_subtree(key, wt.get_tree());
            want[key] = std::move(s);
         }
         tx.commit();
      }
      {
         auto rs = db->start_read_session();
         auto c  = rs->create_cursor(0);
         auto it = want.begin();
         for (bool ok = c.seek_begin(); ok; ok = c.next(), ++it)
         {
            check(it != want.end() && c.key() == it->first, "the keys read back differ");
            check(c.is_subtree(), "a subtree key reads back as a value");
            check(scan_subtree(c) == it->second, "a subtree reads back with other contents");
         }
         check(it == want.end(), "subtree keys are missing");
      }
      const auto a = audit(*db, true);
      check(a.error.empty(), "audit: " + a.error);
   });
   REQUIRE(failure == "");
}

// ── deaths inside operations of the segment provider that offer no marker ──────────────
// The provider's free-segment map and its queue of prepared segments are structures of
// another library, updated by several stores each. The tests below stop at the marker just
// before such an update, make the update's first store themselves through a mapping of the
// allocator's state file, and die: the state a death between two stores of the update
// leaves.
namespace
{
   struct provider_layout
   {
      size_t free_level0 = 0;  // offset of the free map's lowest level in the state file
      size_t queue_bits = 0, queue_produced = 0;  // of the prepared-segment queue's words
      static size_t word_with(const void* object, size_t size, uint64_t value, const char* what)
      {
         size_t found = size, n = 0;
         for (size_t off = 0; off + 8 <= size; off += 8)
         {
            uint64_t w;
            std::memcpy(&w, static_cast<const char*>(object) + off, 8);
            if (w == value)
               found = off, ++n;
         }
         if (n != 1)
            throw std::runtime_error(std::string("cannot locate ") + what);
         return found;
      }
      provider_layout()
      {
         using state = sal::mapped_memory::allocator_state;
         using prov  = sal::mapped_memory::segment_provider;
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Winvalid-offsetof"
         const size_t provider = offsetof(state, _segment_provider);
         const size_t free_map = provider + offsetof(prov, free_segments);
         const size_t queue    = provider + offsetof(prov, ready_pinned_segments);
#pragma GCC diagnostic pop
         {
            // one bit set: word 5 of the lowest level holds 8, word 0 of the next holds 32
            auto map = std::make_unique<ucc::hierarchical_bitmap<sal::max_segment_count>>();
            map->set(5 * 64 + 3);
            free_level0 = free_map + word_with(map.get(), sizeof(*map), 8, "the free map") - 40;
         }
         {
            auto q = std::make_unique<ucc::poly_buffer<sal::segment_number>>();
            q->push(sal::segment_number(9));
            q->push(sal::segment_number(9));
            queue_bits     = queue + word_with(q.get(), sizeof(*q), 3, "the queue's slot bits");
            queue_produced = queue + word_with(q.get(), sizeof(*q), 2, "the queue's push count");
         }
      }
   };
   char* g_state_file = nullptr;  // the allocator's state file, mapped by the child
   const provider_layout& layout()
   {
      static const provider_layout l;
      return l;
   }
   void map_state_file(const fs::path& dir)
   {
      const int fd = ::open((dir / "header").c_str(), O_RDWR);
      if (fd < 0)
         child_fail("cannot open the allocator's state file");
      struct stat st;
      ::fstat(fd, &st);
      void* p = ::mmap(nullptr, size_t(st.st_size), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
      if (p == MAP_FAILED)
         child_fail("cannot map the allocator's state file");
      g_state_file = static_cast<char*>(p);
   }
   // At "provider:take_free": the provider is about to take the lowest free segment. When
   // that is the last one of its 64, clearing its bit is followed by clearing the word's
   // bit one level up. Do the first and die.
   bool tear_free_map()
   {
      auto* level0 = reinterpret_cast<std::atomic<uint64_t>*>(g_state_file + layout().free_level0);
      for (uint32_t w = 0; w < 64; ++w)
         if (const uint64_t bits = level0[w].load())
         {
            if (std::popcount(bits) != 1)
               return false;
            level0[w].store(0);
            return true;
         }
      return false;
   }
   // At "provider:marked_queued": the provider is about to push a prepared segment: store
   // it in its slot, set the slot's bit, then count it. Die between the last two.
   bool tear_queue_push()
   {
      auto* bits     = reinterpret_cast<std::atomic<uint64_t>*>(g_state_file + layout().queue_bits);
      auto* produced = reinterpret_cast<std::atomic<uint64_t>*>(g_state_file + layout().queue_produced);
      bits->fetch_or(uint64_t(1) << (produced->load() & 63));
      return true;
   }

   // Lives with the special hook until one dies of it, then one that must open, verify,
   // audit and work on.
   std::string death_inside(const char* point, bool (*special)(), bool close_first)
   {
      campaign c(env_u64("LGE_CRASH_SEED", 1) + 31);
      static const fs::path* dir;
      dir = &c.dir->path;
      for (int attempt = 0; attempt < 40; ++attempt)
      {
         auto p = c.plan();
         if (close_first && attempt == 0)
         {
            // a store that was closed: the death then falls in the open that follows
            c.life(p);
            continue;
         }
         p.point   = point;
         p.at      = 1;
         // (the hook maps the state file on first use, then runs the tear)
         static bool (*tear)();
         tear      = special;
         p.special = +[] {
            if (!g_state_file)
               map_state_file(*dir);
            return tear();
         };
         p.txns = 400;
         auto r = c.life(p);
         if (!r.failure.empty())
            return r.failure;
         if (r.died_at != point)
            continue;
         for (int after = 0; after < 2; ++after)
         {
            auto q = c.plan();
            r      = run_life(c.dir->path, q, c.state, -1, 10);
            if (!r.failure.empty())
               return "after the death: " + r.failure;
         }
         return {};
      }
      return "the state to tear never came up";
   }
}  // namespace

TEST_CASE("large engine: death between the stores that take a free segment",
          "[large-crash][provider]")
{
   REQUIRE(death_inside("provider:take_free", &tear_free_map, false) == "");
}
TEST_CASE("large engine: death between the stores that queue a prepared segment",
          "[large-crash][provider]")
{
   REQUIRE(death_inside("provider:marked_queued", &tear_queue_push, false) == "");
}

// ── is anything a published root reaches ever changed before the next root store? ─────
// The model stands on this: a root in the root table, and everything it reaches, stays as
// it is until that slot is stored again. The engine edits in place what only the writer
// owns, and the compactor moves objects behind their control blocks. The test below takes,
// for each published root, the logical content (through a reader's cursor) and the bytes of
// every object the root reaches, and takes them again after each kind of activity that
// must not change them.
namespace
{
   struct object_image
   {
      uint64_t location = 0;  // cacheline of the object's bytes
      uint32_t size     = 0;
      uint64_t bytes    = 0;  // hash of them
      uint16_t session  = 0;  // the session that wrote the segment they are in
   };
   struct root_image
   {
      uint64_t                                  content = 0;  // keys, values, subtrees
      uint64_t                                  keys    = 0;
      std::unordered_map<uint32_t, object_image> objects;
   };
   template <class Cursor>
   uint64_t content_hash(Cursor& c, uint64_t& keys)
   {
      uint64_t h = 0x1234;
      for (bool ok = c.seek_begin(); ok; ok = c.next())
      {
         ++keys;
         h = mix(h, hash_bytes(c.key()));
         if (c.is_subtree())
         {
            auto     sub = c.subtree().snapshot_cursor();  // trees inside trees
            uint64_t n   = 0;
            h            = mix(h, content_hash(sub, n), 2);
         }
         else
         {
            auto v = c.template value<std::string>();
            if (!v)
               child_fail("a key without a readable value");
            h = mix(h, hash_bytes(*v), 1);
         }
      }
      return h;
   }
   root_image image_of(database& db, uint32_t root)
   {
      using namespace sal_art_ref;
      using namespace sal_art_ref::radix;
      root_image out;
      {
         auto rs     = db.start_read_session();
         auto c      = rs->create_cursor(root);
         out.content = content_hash(c, out.keys);
      }
      auto& alloc = db.underlying_allocator();
      auto  ses   = alloc.create_session();
      auto  pin   = ses->lock();  // no segment read below is recycled meanwhile
      std::unordered_map<uint32_t, uint32_t>      counters;
      std::vector<sal::ptr_address>               todo;
      const std::function<void(sal::ptr_address)> ref = [&](sal::ptr_address a) {
         if (a != sal::null_ptr_address && out.objects.emplace(*a, object_image{}).second)
            todo.push_back(a);
      };
      ref(alloc.root_objects()[root].load(std::memory_order_relaxed).root);
      while (!todo.empty())
      {
         const auto a = todo.back();
         todo.pop_back();
         auto [obj, loc] = alloc.resolve(a);
         if (!obj)
            child_fail("an object a published root reaches does not resolve");
         auto& img    = out.objects[*a];
         img.location = loc.cacheline();
         img.size     = obj->size();
         img.bytes =
             hash_bytes({reinterpret_cast<const char*>(obj), size_t(obj->size())});
         img.session = *reinterpret_cast<const sal::mapped_memory::segment*>(
                            reinterpret_cast<const char*>(obj) - loc.segment_offset())
                            ->_session_id;
         if (!walk_dense<bitset_r2_node>(alloc, obj, counters, ref) &&
             !walk_dense<bitset_r4_node>(alloc, obj, counters, ref) &&
             !walk_dense<full_radix_node>(alloc, obj, counters, ref))
            alloc.type_ops(obj).visit_children(obj, ref);
      }
      return out;
   }
   struct image_stats
   {
      uint64_t objects = 0, unmoved = 0, moved = 0;
   };
   // `writers`: the session numbers of every session that writes in this test. An object
   // found at another place must have been put there by a session that is none of them
   // (the compactor's).
   void same_image(const root_image& before, const root_image& after, const std::string& when,
                   const std::set<uint16_t>& writers, image_stats& stats)
   {
      check(before.content == after.content && before.keys == after.keys,
            when + ": the content read through a snapshot cursor changed");
      check(before.objects.size() == after.objects.size(),
            when + ": the set of objects the root reaches changed");
      for (auto& [addr, was] : before.objects)
      {
         auto it = after.objects.find(addr);
         check(it != after.objects.end(), when + ": an object the root reached is gone");
         const auto& now = it->second;
         ++stats.objects;
         if (now.location == was.location)
         {
            ++stats.unmoved;
            check(now.size == was.size && now.bytes == was.bytes,
                  when + ": object " + std::to_string(addr) + " was changed where it lies");
         }
         else
         {
            ++stats.moved;
            check(!writers.count(now.session),
                  when + ": object " + std::to_string(addr) +
                      " was moved by a writer (session " + std::to_string(now.session) +
                      "): a published object was copied for writing and redirected");
         }
      }
   }

   // Inside commit(): at the marker just before the root-table store, every watched root
   // (the one being replaced too) still reaches exactly the bytes it reached. Checked on
   // the objects only: the committing thread holds the root's lock, so no cursor.
   const root_image*         g_watch       = nullptr;  // inplace_roots images
   const std::set<uint16_t>* g_watch_writers = nullptr;
   database*                 g_watch_db    = nullptr;
   std::atomic<bool>         g_watch_on{false};
   std::atomic<uint64_t>     g_watch_checks{0};
   bool check_inside_commit();

   constexpr uint32_t inplace_roots = 5;  // 0..4 are published and watched; 6 is churned
   bool check_inside_commit()
   {
      if (!g_watch_on.load(std::memory_order_relaxed))
         return false;
      auto& alloc = g_watch_db->underlying_allocator();
      auto  ses   = alloc.create_session();
      auto  pin   = ses->lock();
      for (uint32_t r = 0; r < inplace_roots; ++r)
         for (auto& [addr, was] : g_watch[r].objects)
         {
            auto [obj, loc] = alloc.resolve(sal::ptr_address(addr));
            check(obj != nullptr, "inside commit: an object of a published root does not resolve");
            if (loc.cacheline() == was.location)
               check(obj->size() == was.size &&
                         hash_bytes({reinterpret_cast<const char*>(obj), size_t(obj->size())}) ==
                             was.bytes,
                     "inside commit: object " + std::to_string(addr) + " of published root " +
                         std::to_string(r) + " was changed where it lies");
            else
               check(!g_watch_writers->count(
                         *reinterpret_cast<const sal::mapped_memory::segment*>(
                              reinterpret_cast<const char*>(obj) - loc.segment_offset())
                              ->_session_id),
                     "inside commit: a published object was moved by a writer");
         }
      g_watch_checks.fetch_add(1);
      return false;  // never die here
   }
   template <class H>
   void fill(H& h, uint32_t root, uint64_t gen, uint32_t keys)
   {
      for (uint32_t i = 0; i < keys; ++i)
      {
         const size_t size = i % 13 == 0 ? 200 + i % 3000 : i % 97 == 0 ? 20000 + i * 7 : i % 60;
         h.upsert(key_of(i), std::string_view(*make_value(root, gen, i, size)));
      }
   }
   template <class WS>
   auto small_tree(WS& ws, uint64_t gen)
   {
      auto wt = ws.start_write_transaction(ws.create_temporary_tree());
      for (uint32_t j = 0; j < 40; ++j)
         wt.upsert("sub/" + std::to_string(j), std::string(size_t(10 + j * 5), char('a' + gen % 26)));
      return wt.get_tree();
   }
   // Edits of every kind on a handle whose result is not published.
   template <class H, class WS>
   void scribble(H& h, WS& ws, uint64_t gen, bool subtrees)
   {
      for (uint32_t i = 0; i < 700; ++i)
      {
         const uint32_t k = uint32_t(mix(gen, i) % 1300);
         switch (i % 7)
         {
            case 0:
            case 1:
               h.upsert(key_of(k), std::string(size_t(mix(gen, i, 3) % 90), 'x'));  // same or other size
               break;
            case 2:
               h.upsert(key_of(k), std::string(size_t(150 + mix(gen, i, 5) % 9000), 'y'));
               break;
            case 3:
               h.remove(key_of(k));
               break;
            case 4:
               h.upsert(key_of(k), std::string_view(*make_value(9, gen, i, 100 + i % 50)));
               break;
            case 5:
               if (i % 35 == 5)
                  h.remove_range_counted(key_of(k), key_of(k) + "\xff");
               else
                  h.upsert(key_of(k + 5000), "new");
               break;
            case 6:
               if (subtrees && i % 70 == 6)
                  h.upsert_subtree("s/" + std::to_string(i % 5), small_tree(ws, gen + i));
               break;
         }
      }
      h.upsert("k/BIG", std::string(size_t((2u << 20) + 300000), char('A' + gen % 26)));
   }
}  // namespace

TEST_CASE("large engine: what a published root reaches does not change before the next store "
          "of that root",
          "[large-crash][in-place]")
{
   temporary_directory dir;
   uint64_t            contents[inplace_roots] = {};
   int                 pipe_fds[2];
   REQUIRE(::pipe(pipe_fds) == 0);
   // 1: a process that builds the roots, checks them through every kind of unpublished work
   // and through compaction, and dies with work in progress.
   auto failure = in_child([&] {
      crash::install();
      g_segment_file = dir.path / "segs";
      crash::counting.store(true);
      auto               db = database::open(dir.path, psitri::open_mode::create_only, store_config());
      auto               ws = db->start_write_session();
      auto               other = db->start_write_session();
      std::set<uint16_t> writers{uint16_t(*ws->get_root(0).session()->get_session_num())};
      {
         auto tx = ws->start_transaction(0);
         fill(tx, 0, 1, 1300);
         tx.upsert("k/BIG", std::string(size_t((2u << 20) + 500000), 'B'));
         for (uint32_t j = 0; j < 5; ++j)
            tx.upsert_subtree("s/" + std::to_string(j), small_tree(*ws, j));
         tx.commit();
      }
      ws->set_root(1, ws->get_root(0));  // root 1 shares everything with root 0
      auto mine = [&] {
         auto wt = ws->start_write_transaction(ws->create_temporary_tree());
         fill(wt, 2, 2, 900);
         return wt.get_tree();
      }();
      ws->set_root(2, mine);  // the session keeps `mine`
      {
         // root 3: its own keys, and subtrees that are root 0's and root 2's trees
         auto tx = ws->start_transaction(3);
         fill(tx, 3, 3, 300);
         tx.upsert_subtree("s/whole0", ws->get_root(0));
         tx.upsert_subtree("s/whole2", ws->get_root(2));
         tx.upsert_subtree("s/part", ws->get_root(0).get_subtree("s/1"));
         tx.commit();
      }
      {
         // root 4: written by another session, never touched again
         auto tx = other->start_transaction(4);
         fill(tx, 4, 4, 600);
         tx.commit();
      }
      writers.insert(uint16_t(*other->get_root(4).session()->get_session_num()));

      root_image   base[inplace_roots];
      image_stats  stats;
      auto take = [&] {
         for (uint32_t r = 0; r < inplace_roots; ++r)
            base[r] = image_of(*db, r);
      };
      auto unchanged = [&](const std::string& when, int except = -1) {
         for (uint32_t r = 0; r < inplace_roots; ++r)
            if (int(r) != except)
               same_image(base[r], image_of(*db, r), when + ", root " + std::to_string(r), writers,
                          stats);
      };
      take();
      unchanged("nothing done");
      g_watch         = base;
      g_watch_writers = &writers;
      g_watch_db      = db.get();
      crash::special.store(&check_inside_commit);
      crash::arm("root:store_before", 1);

      {  // a transaction's work, while it is open and after it is aborted
         auto tx = ws->start_transaction(0);
         scribble(tx, *ws, 10, true);
         tx.open_subtree("s/2").upsert("sub/3", "edited in place");
         unchanged("during an open transaction on root 0");
         tx.abort();
      }
      unchanged("after an aborted transaction on root 0");
      {  // savepoints inside a transaction that is then dropped
         auto tx = ws->start_transaction(0);
         scribble(tx, *ws, 11, false);
         {
            auto frame = tx.sub_transaction();
            scribble(tx, *ws, 12, true);
            unchanged("inside a savepoint");
            frame.abort();
         }
         {
            auto frame = tx.sub_transaction();
            scribble(tx, *ws, 13, false);
            frame.commit();
         }
         scribble(tx, *ws, 14, false);
         unchanged("after savepoints, transaction still open");
      }
      unchanged("after a transaction with savepoints was dropped");
      {  // a tree taken from a root, edited, never published
         auto wt = ws->start_write_transaction(ws->get_root(1));
         scribble(wt, *ws, 15, true);
         unchanged("a tree taken from root 1 edited");
         auto t = wt.get_tree();
         auto w2 = other->start_write_transaction(other->get_root(3));
         scribble(w2, *other, 16, true);
         unchanged("a tree taken from root 3 edited by another session");
      }
      {  // the tree the session published with set_root and kept
         auto wt = ws->start_write_transaction(std::move(mine));
         scribble(wt, *ws, 17, true);
         unchanged("the session's kept tree edited after set_root (handle moved in)");
         mine = wt.get_tree();
         auto w2 = ws->start_write_transaction(mine);
         scribble(w2, *ws, 18, false);
         unchanged("the session's kept tree edited after set_root (handle copied)");
      }
      {  // a subtree a published root owns, opened and edited
         auto tx = ws->start_transaction(3);
         tx.open_subtree("s/whole0").upsert(key_of(3), "through root 3");
         tx.open_subtree("s/part").upsert("sub/1", "through root 3");
         scribble(tx.open_subtree("s/whole2"), *ws, 19, false);
         unchanged("subtrees of root 3 opened and edited");
         tx.abort();
      }
      unchanged("after all unpublished work");

      // Publish on root 0 and root 2: the others, which share with them, do not move.
      g_watch_on.store(true);  // the next two root stores are checked from inside
      {
         auto tx = ws->start_transaction(0);
         scribble(tx, *ws, 20, true);
         tx.commit();
      }
      g_watch_on.store(false);
      unchanged("after publishing root 0", 0);
      base[0] = image_of(*db, 0);
      g_watch_on.store(true);
      ws->set_root(2, mine);
      g_watch_on.store(false);
      unchanged("after publishing root 2 with set_root", 2);
      base[2] = image_of(*db, 2);
      check(g_watch_checks.load() == 2, "the check inside commit did not run");

      // Compaction: churn another root until the compactor has moved objects, some of them
      // objects the watched roots reach.
      const auto moved_before = stats.moved;
      for (uint32_t round = 0; round < 400 && stats.moved < moved_before + 200; ++round)
      {
         for (uint32_t n = 0; n < 60; ++n)
         {
            auto tx = ws->start_transaction(6);
            for (uint32_t i = 0; i < 12; ++i)
               tx.upsert(key_of(uint32_t(mix(round, n, i) % 500)),
                         std::string(size_t(mix(round, n, i) % 2000), 'c'));
            g_watch_on.store(n == 0);  // one commit a round is checked from inside
            tx.commit();
            g_watch_on.store(false);
         }
         throttle(*db);
         unchanged("while the compactor works (round " + std::to_string(round) + ")");
      }
      check(stats.moved >= moved_before + 200,
            "the compactor moved too few objects of the watched roots to say anything (" +
                std::to_string(stats.moved - moved_before) + ")");
      check(crash::counts()["compact:redirected"] > 0, "the compactor did not run");

      for (uint32_t r = 0; r < inplace_roots; ++r)
         if (::write(pipe_fds[1], &base[r].content, 8) != 8)
            child_fail("cannot report");
      std::printf("in-place: %llu object comparisons, %llu at the same place and byte-identical, "
                  "%llu moved by the compactor; compactor redirects %llu, allocator "
                  "copy-on-write redirects %llu\n",
                  (unsigned long long)stats.objects, (unsigned long long)stats.unmoved,
                  (unsigned long long)stats.moved,
                  (unsigned long long)crash::counts()["compact:redirected"],
                  (unsigned long long)crash::counts()["cow:redirected"]);
      std::fflush(stdout);
      crash::arm("", 0);
      // die with a transaction open, a kept tree being edited and a snapshot held
      auto tx = ws->start_transaction(0);
      scribble(tx, *ws, 30, true);
      auto wt = other->start_write_transaction(other->get_root(4));
      scribble(wt, *other, 31, false);
      ::kill(::getpid(), SIGKILL);
   });
   REQUIRE(failure == "the child died of signal 9");
   for (uint32_t r = 0; r < inplace_roots; ++r)
      REQUIRE(::read(pipe_fds[0], &contents[r], 8) == 8);
   wait_for_store_lock(dir.path);

   // 2: after the death. Opened without recovery of the counts first (deferred cleanup),
   // then, after another death, with the light pass. Each time: the roots hold what they
   // held, a writer's unpublished work does not change them, and what it publishes on one
   // root leaves the others alone.
   for (const auto mode : {sal::recovery_mode::deferred_cleanup, sal::recovery_mode::none})
   {
      failure = in_child([&] {
         auto db = database::open(dir.path, psitri::open_mode::open_existing, store_config(), mode);
         check(db->recovery_performed() ==
                   (mode == sal::recovery_mode::none ? sal::recovery_mode::app_crash : mode),
               "unexpected recovery mode");
         auto               ws = db->start_write_session();
         std::set<uint16_t> writers{uint16_t(*ws->get_root(0).session()->get_session_num())};
         root_image         base[inplace_roots];
         image_stats        stats;
         for (uint32_t r = 0; r < inplace_roots; ++r)
         {
            base[r] = image_of(*db, r);
            check(base[r].content == contents[r],
                  "root " + std::to_string(r) + " does not hold what it held before the death");
         }
         auto unchanged = [&](const std::string& when, int except = -1) {
            for (uint32_t r = 0; r < inplace_roots; ++r)
               if (int(r) != except)
                  same_image(base[r], image_of(*db, r), when + ", root " + std::to_string(r),
                             writers, stats);
         };
         {
            auto tx = ws->start_transaction(0);
            scribble(tx, *ws, 40, true);
            tx.open_subtree("s/2").upsert("sub/3", "edited in place");
            unchanged("after the death: during a transaction on root 0");
            tx.abort();
         }
         {
            auto wt = ws->start_write_transaction(ws->get_root(2));
            scribble(wt, *ws, 41, false);
            auto tx = ws->start_transaction(3);
            scribble(tx.open_subtree("s/whole0"), *ws, 42, false);
            unchanged("after the death: a tree of root 2 and a subtree of root 3 edited");
         }
         {
            auto tx = ws->start_transaction(4);
            scribble(tx, *ws, 43, false);
            tx.commit();
         }
         unchanged("after the death: root 4 published", 4);
         {
            // put root 4 back as it was (root 1's tree would do as well: any content)
            auto tx = ws->start_transaction(4);
            for (bool more = true; more;)
            {
               auto c = tx.snapshot_cursor();
               more   = c.seek_begin();
               if (more)
                  tx.remove_range_counted(std::string(c.key()), "\xff\xff\xff\xff");
            }
            fill(tx, 4, 4, 600);
            tx.commit();
         }
         uint64_t keys = 0;
         {
            auto rs = db->start_read_session();
            auto c  = rs->create_cursor(4);
            check(content_hash(c, keys) == contents[4], "root 4 was not rebuilt as it was");
         }
         ::kill(::getpid(), SIGKILL);
      });
      REQUIRE(failure == "the child died of signal 9");
      wait_for_store_lock(dir.path);
   }
   // 3: and a last open that audits everything (the deferred open's leaks are reclaimed by
   // the light pass that followed it).
   failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::open_existing, store_config());
      check(db->recovery_performed() == sal::recovery_mode::app_crash, "unexpected recovery mode");
      for (uint32_t r = 0; r < inplace_roots; ++r)
      {
         uint64_t keys = 0;
         auto     rs   = db->start_read_session();
         auto     c    = rs->create_cursor(r);
         check(content_hash(c, keys) == contents[r],
               "root " + std::to_string(r) + " does not hold what it held");
      }
      const auto a = audit(*db, true);
      check(a.error.empty(), "audit: " + a.error);
   });
   REQUIRE(failure == "");
   ::close(pipe_fds[0]);
   ::close(pipe_fds[1]);
}


TEST_CASE("large engine: the published-root check notices a change", "[large-crash][in-place]")
{
   // The test above is only worth something if it fails when a published object changes.
   for (int kind = 0; kind < 2; ++kind)
   {
      temporary_directory dir;
      const auto failure = in_child([&] {
         auto db = database::open(dir.path, psitri::open_mode::create_only, store_config());
         auto ws = db->start_write_session();
         {
            auto tx = ws->start_transaction(0);
            fill(tx, 0, 1, 400);
            tx.commit();
         }
         ws->set_root(1, ws->get_root(0));
         const auto  before = image_of(*db, 1);
         image_stats stats;
         if (kind == 0)
         {
            // one byte of one object root 1 reaches, changed where it lies
            auto [obj, loc] = db->underlying_allocator().resolve(
                sal::ptr_address(before.objects.begin()->first));
            const_cast<char*>(reinterpret_cast<const char*>(obj))[obj->size() - 1] ^= 1;
         }
         else
         {
            auto tx = ws->start_transaction(1);
            tx.upsert(key_of(1), "changed");
            tx.commit();
         }
         same_image(before, image_of(*db, 1), "negative control", {}, stats);
      });
      INFO(failure);
      REQUIRE(failure.starts_with("negative control"));
   }
}

TEST_CASE("large engine: deaths around opens that defer cleanup", "[large-crash][deferred]")
{
   const uint64_t  seed = env_u64("LGE_CRASH_SEED", 1);
   campaign        c(seed + 500);
   std::mt19937_64 rng(mix(seed, 501));
   for (int round = 0; round < int(env_u64("LGE_CRASH_DEFERRED", 8)); ++round)
   {
      // An open that defers cleanup leaves every segment a dead session was writing where
      // it is, until a later light pass: a few writers at a time, so that two such deaths
      // in a row stay under the test's small store ceiling.
      const uint32_t some = round % 3 == 0 ? 0x23 : round % 3 == 1 ? 0x4c : 0x31;
      auto p      = c.plan();
      p.clean_end = false;
      p.writers   = some;
      c.life(p, int64_t(rng() % 120000));  // a death
      // opened without recounting: everything published is there, counts are never too
      // low, the store is written to; then it dies or closes
      p               = c.plan();
      p.writers       = some;
      p.recovery      = sal::recovery_mode::deferred_cleanup;
      p.leaks_allowed = true;
      p.clean_end     = round % 3 == 0;
      c.life(p, p.clean_end ? -1 : int64_t(rng() % 120000));
      if (round % 2)
      {
         p               = c.plan();  // twice in a row
         p.writers       = some;
         p.recovery      = sal::recovery_mode::deferred_cleanup;
         p.leaks_allowed = true;
         p.clean_end     = false;
         c.life(p, int64_t(rng() % 120000));
      }
      // the light pass, asked for by name (the store may have been closed): exact again
      p          = c.plan();
      p.recovery = sal::recovery_mode::app_crash;
      c.life(p);
   }
   c.summary("deaths around deferred-cleanup opens");
   REQUIRE(c.failures.empty());
}

// The compactor's copy of a live object carries the object's address and sequence. A death
// between the moment the destination has its header and the moment it has its content must
// leave nothing that a rebuild of the control blocks from the segments (full_verify) takes
// for the object: the light pass that follows a death does not look at segments, so such a
// copy would stay unnoticed until the next full_verify, and then be read in the object's
// place. (It was: the allocation position was advanced over the header before the content
// was written. The copy is now made behind the position and published whole.)
TEST_CASE("large engine: a compactor killed inside a copy leaves nothing full_verify takes for "
          "the object",
          "[large-crash][torn-copy]")
{
   const uint64_t  seed = env_u64("LGE_CRASH_SEED", 1);
   campaign        c(seed + 900);
   std::mt19937_64 rng(mix(seed, 901));
   uint64_t        deaths = 0;
   for (int round = 0; round < int(env_u64("LGE_CRASH_TORN", 6)); ++round)
   {
      auto p  = c.plan();
      p.point = "compact:destination_allocated";
      p.at    = 1 + rng() % (round < 2 ? 1 : 200);
      auto r  = c.life(p);
      if (r.died_at == p.point)
         ++deaths;
      // The control blocks rebuilt from the segments: every root must hold what it held,
      // and (every other round) the store is written to and closed after it.
      p          = c.plan();
      p.recovery = sal::recovery_mode::full_verify;
      p.workload = round % 2 != 0;
      c.life(p);
   }
   c.summary("compactor killed inside a copy, then full_verify");
   REQUIRE(c.failures.empty());
   REQUIRE(deaths > 0);
}

// A value of several continuation chunks, each nearly a segment: death while it is built,
// while it is published, and while the version it replaced is released.
TEST_CASE("large engine: death while a value of several chunks is written and replaced",
          "[large-crash][large-value]")
{
   temporary_directory dir;
   const size_t        huge = (68u << 20) + 12345;
   auto value_of = [&](char fill) {
      std::string v(huge, fill);
      for (size_t at = 0; at + 8 <= v.size(); at += 1 << 20)
         std::memcpy(v.data() + at, &at, 8);
      return v;
   };
   // What root 0 must hold after each step: 0 = no value, else the fill byte.
   struct step
   {
      const char* point;
      uint64_t    at;
      char        write;     // the value this life tries to publish
      const char* allowed;   // fill bytes the next open may find ('-' = none)
   };
   const step steps[] = {
       {"large:head_allocated", 1, 'A', "-"},   {"large:chunk_allocated", 1, 'A', "-"},
       {"large:chunk_linked", 2, 'A', "-"},     {"root:store_before", 1, 'A', "-"},
       {"root:store_after", 1, 'A', "A"},       {"large:chunk_linked", 1, 'B', "A"},
       {"commit:old_root_held", 1, 'B', "B"},   {"release:children_released", 3, 'C', "BC"},
       {"final_release:decremented", 1, 'D', "CD"}, {"", 0, 'E', "E"},
   };
   std::string expect = "-";
   for (const auto& st : steps)
   {
      const auto failure = in_child([&] {
         crash::install();
         auto db = database::open(dir.path, psitri::open_mode::create_or_open, store_config());
         {
            auto rs = db->start_read_session();
            auto c  = rs->create_cursor(0);
            auto v  = c.get<std::string>("huge");
            check(expect.find(v ? (*v)[9] : '-') != std::string::npos,
                  std::string("the value found is not one the last life could have left: ") +
                      (v ? (*v)[9] : '-'));
            if (v)
               check(*v == value_of((*v)[9]), "the value read back is damaged");
            check(c.get<std::string>("small") ==
                      (v ? std::optional<std::string>("kept") : std::nullopt),
                  "the small key published with the value is not in the state the value is in");
         }
         const auto a = audit(*db, true);
         check(a.error.empty(), "audit: " + a.error);
         auto ws = db->start_write_session();
         auto rs = db->start_read_session();
         auto held = rs->create_cursor(0);  // the old value stays referenced for a while
         crash::arm(st.point, st.at);
         {
            auto tx = ws->start_transaction(0);
            tx.upsert("huge", value_of(st.write));
            tx.upsert("small", "kept");
            tx.commit();
         }
         held = rs->create_cursor(0);  // drops the last reference to the old version
         db->wait_for_compactor();
         check(std::string(st.point).empty(), "the crash point was not reached");
      });
      if (std::string(st.point).empty())
         REQUIRE(failure == "");
      else
         REQUIRE(failure == "the child died of signal 9");
      wait_for_store_lock(dir.path);
      expect = st.allowed;
   }
}

// Not a process-death case; found while reading the savepoint code for the in-place
// question (see the test's last comment for what happens today).
TEST_CASE("large engine: aborting a savepoint after set_root restores the subtrees that were open",
          "[large-crash][savepoint]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::create_only, store_config());
      auto ws = db->start_write_session();
      {
         auto tx = ws->start_transaction(0);
         tx.upsert_subtree("a", small_tree(*ws, 1));
         tx.upsert_subtree("b", small_tree(*ws, 2));
         tx.commit();
      }
      const auto b_before = [&] {
         auto     c = ws->get_root(0).get_subtree("b").snapshot_cursor();
         uint64_t n = 0;
         return content_hash(c, n);
      }();
      {
         auto tx = ws->start_transaction(0);
         tx.open_subtree("a").upsert("edit", "of a");
         {
            auto frame = tx.sub_transaction();
            (void)tx.primary().set_root(ws->get_root(0));  // closes the handle on "a"
            tx.open_subtree("b").upsert("edit", "of b, thrown away");
            frame.abort();
         }
         tx.commit();
      }
      auto     root = ws->get_root(0);
      auto     c    = root.get_subtree("b").snapshot_cursor();
      uint64_t n    = 0;
      check(content_hash(c, n) == b_before,
            "subtree 'b' is not what it was: the abort gave the handle opened on 'b' inside "
            "the frame the saved working root of 'a', and commit stored that under 'b'");
      check(root.get_subtree("a").get<std::string>("edit") == std::optional<std::string>("of a"),
            "the edit of 'a' made before the savepoint was lost");
   });
   REQUIRE(failure == "");
}


// ── gofractally/psitri#45 on a store of more than 64 segments ──────────────────────────
// It writes about 2.4 GiB, twice (seconds); LGE_CRASH_BIG=0 skips it.
//
// The free-segment map's lowest level has one 64-bit word per 64 segments. When the provider
// takes the last free segment of word 0 and the process dies between the store that clears
// the bit and the store that clears word 0's summary bit, the search for the first free
// segment follows the summary into the empty word and returns 0 * 64 + ctz(0) = 64: segment
// 64, whatever it holds. This test builds a store whose segment 64 holds committed values,
// makes that death happen, and opens the store twice from identical copies: once as the
// allocator opened it before the repair of #45, once as it opens it now.
namespace
{
   constexpr uint32_t big_value_size = (1u << 20) - 4096;
   std::string big_key(uint32_t i)
   {
      char k[24];
      std::snprintf(k, sizeof(k), "big/%06u", i);
      return k;
   }
   engine::config big_config()
   {
      auto cfg              = store_config();
      cfg.max_database_size = int64_t(4) << 30;
      return cfg;
   }
   uint64_t free_word0()
   {
      return reinterpret_cast<std::atomic<uint64_t>*>(g_state_file + layout().free_level0)->load();
   }
   // Bytes of objects root 0 reaches that lie in `segment`.
   uint64_t live_bytes_in(database& db, uint32_t segment)
   {
      uint64_t   live = 0;
      const auto img  = image_of(db, 0);
      for (auto& [addr, o] : img.objects)
         if (o.location * sal::cacheline_size / sal::segment_size == segment)
            live += o.size;
      return live;
   }
   // Keys [first, last) present and intact; how many are not.
   uint32_t damaged_keys(database& db, uint32_t first, uint32_t last)
   {
      auto     rs  = db.start_read_session();
      auto     c   = rs->create_cursor(0);
      uint32_t bad = 0;
      for (uint32_t i = first; i < last; ++i)
      {
         auto v = c.get<std::string>(big_key(i));
         bad += !v || *v != *make_value(0, i, 0, big_value_size);
      }
      return bad;
   }
   void note(const std::string& text)
   {
      for (size_t at = 0; at < text.size() || at == 0; at += 100)
         send(m_note, 0, at != 0, 0, std::string_view(text).substr(at, 100));
   }
   // What an open of the torn store finds, as notes; then more writing, and again.
   void open_torn_store(const fs::path& dir, bool repair, uint32_t removed, uint32_t written)
   {
      sal::testing::skip_provider_repair.store(!repair);
      auto db = database::open(dir, psitri::open_mode::open_existing, big_config());
      note("recovery mode " + std::to_string(int(db->recovery_performed())));
      auto a = audit(*db, true);
      note("audit after open: " + (a.error.empty() ? "clean" : a.error));
      note("committed keys damaged after open: " +
           std::to_string(damaged_keys(*db, removed, written)));
      // the store is used: 400 MiB of new values, in four steps
      for (uint32_t step = 0; step < 4; ++step)
      {
         {
            auto ws = db->start_write_session();
            for (uint32_t i = step * 100; i < step * 100 + 100; ++i)
            {
               auto tx = ws->start_transaction(1);
               tx.upsert(big_key(i), std::string_view(*make_value(1, i, 0, big_value_size)));
               tx.commit();
            }
         }
         note("committed keys damaged after " + std::to_string(step * 100 + 100) +
              " MiB more were written: " + std::to_string(damaged_keys(*db, removed, written)));
      }
      a = audit(*db, true);
      note("audit after writing: " + (a.error.empty() ? "clean" : a.error));
   }
}  // namespace

TEST_CASE("large engine: the torn free map on a store of more than 64 segments",
          "[large-crash][provider-big]")
{
   if (env_u64("LGE_CRASH_BIG", 1) == 0)
   {
      SUCCEED("disabled with LGE_CRASH_BIG=0 (it writes about 5 GiB under the temporary directory)");
      return;
   }
   temporary_directory torn, copy;
   int                 fds[2];
   REQUIRE(::pipe(fds) == 0);
   const uint32_t removed = 260;
   // 1: build the store, make free segments among the first 64, die in the tear
   static const fs::path* dir;
   dir          = &torn.path;
   auto failure = in_child(
       [&] {
          crash::install();
          auto db = database::open(torn.path, psitri::open_mode::create_only, big_config());
          map_state_file(torn.path);
          auto     ws      = db->start_write_session();
          uint32_t written = 0;
          auto     write   = [&](uint32_t n) {
             auto tx = ws->start_transaction(0);
             for (uint32_t i = 0; i < n; ++i, ++written)
                tx.upsert(big_key(written), std::string_view(*make_value(0, written, 0, big_value_size)));
             tx.commit();
          };
          struct stat st;
          while (::stat((torn.path / "segs").c_str(), &st) == 0 &&
                 uint64_t(st.st_size) < uint64_t(76) * sal::segment_size)
             write(8);
          const uint64_t live64 = live_bytes_in(*db, 64);
          check(live64 > (4u << 20), "segment 64 holds too little committed data: " +
                                         std::to_string(live64));
          {
             auto tx = ws->start_transaction(0);
             for (uint32_t i = 0; i < removed; ++i)
                tx.remove(big_key(i));
             tx.commit();
          }
          for (int i = 0; i < 60000 && std::popcount(free_word0()) < 2; ++i)
             std::this_thread::sleep_for(std::chrono::milliseconds(1));
          check(std::popcount(free_word0()) >= 2, "the compactor freed no segment among the first 64");
          check(live_bytes_in(*db, 64) == live64, "segment 64 changed");
          const uint64_t report[2] = {written, live64};
          if (::write(fds[1], report, sizeof(report)) != ssize_t(sizeof(report)))
             child_fail("cannot report");
          // everything up to here is committed and acknowledged; now the death
          crash::special.store(&tear_free_map);
          crash::arm("provider:take_free", 1);
          // new keys only: nothing becomes garbage, so the free segments just get used up
          for (uint32_t i = 0; i < 1200; ++i)
             write(1);
          child_fail("the state to tear never came up");
       },
       600);
   REQUIRE(failure == "the child died of signal 9");
   uint64_t report[2];
   REQUIRE(::read(fds[0], report, sizeof(report)) == ssize_t(sizeof(report)));
   const uint32_t written = uint32_t(report[0]);
   std::printf("torn store: %u committed values of %u bytes (the first %u removed), segment 64 "
               "held %llu bytes of them when the process died\n",
               written, big_value_size, removed, (unsigned long long)report[1]);
   wait_for_store_lock(torn.path);
   fs::copy(torn.path, copy.path, fs::copy_options::recursive);

   // 2: the open as it was before the repair
   std::vector<std::string> before, after;
   g_notes = &before;
   failure = in_child([&] { open_torn_store(torn.path, false, removed, written); }, 600);
   std::printf("open WITHOUT the repair: %s\n", failure.empty() ? "returned" : failure.c_str());
   for (auto& n : before)
      std::printf("   %s\n", n.c_str());
   {
      // and what is left of that store for a later open (with today's allocator)
      std::vector<std::string> later;
      g_notes = &later;
      wait_for_store_lock(torn.path);
      const auto f = in_child(
          [&] {
             auto db = database::open(torn.path, psitri::open_mode::open_existing, big_config());
             note("recovery mode " + std::to_string(int(db->recovery_performed())));
             note("committed keys damaged: " + std::to_string(damaged_keys(*db, removed, written)) +
                  " of " + std::to_string(written - removed));
          },
          600);
      std::printf("a later open of that store: %s\n", f.empty() ? "returned" : f.c_str());
      for (auto& n : later)
         std::printf("   %s\n", n.c_str());
   }
   fs::remove_all(torn.path);
   // 3: the open as it is
   g_notes = &after;
   const auto fixed = in_child([&] { open_torn_store(copy.path, true, removed, written); }, 600);
   g_notes          = nullptr;
   std::printf("open WITH the repair: %s\n", fixed.empty() ? "returned" : fixed.c_str());
   for (auto& n : after)
      std::printf("   %s\n", n.c_str());
   std::fflush(stdout);
   ::close(fds[0]);
   ::close(fds[1]);
   REQUIRE(fixed == "");
   REQUIRE(after.size() == 8);
   CHECK(after[1] == "audit after open: clean");
   CHECK(after[2] == "committed keys damaged after open: 0");
   for (int i = 3; i < 7; ++i)
      CHECK(after[size_t(i)].ends_with("written: 0"));
   CHECK(after[7] == "audit after writing: clean");
   // What the unrepaired open does is the defect; the test records it and requires that it
   // is one (if this ever stops failing, the reasoning in #45 about large stores is wrong).
   const bool defect = !failure.empty() || before != after;
   CHECK(defect);
}


// ── the gaps the campaigns above leave ──────────────────────────────────────────────────

// Death at every step of the FIRST open of a store, and at the first passes of everything
// after it: whatever is left must open (or be created again) and work.
TEST_CASE("large engine: death while a store is created", "[large-crash][creation]")
{
   const uint64_t seed = env_u64("LGE_CRASH_SEED", 1);
   campaign       totals(seed);
   totals.stores = 0;
   const auto only = env_str("LGE_CRASH_POINT");
   for (const char* name : all_points)
      for (uint64_t at : {1, 2})
      {
         if (!only.empty() && only != name)
            continue;
         if (at == 2 && !std::string(name).starts_with("open:") &&
             !std::string(name).starts_with("provider:") &&
             !std::string(name).starts_with("segment:") &&
             !std::string(name).starts_with("cb:") && !std::string(name).starts_with("session:"))
            continue;
         campaign c(seed + 77);
         c.verbose   = totals.verbose;
         auto p      = c.plan();
         p.point     = name;
         p.at        = at;
         p.arm_early = true;  // from before the files exist
         p.txns      = 6;
         c.unknown   = true;  // (nothing is said about which recovery the next open runs)
         auto r      = c.life(p);
         if (r.failure.empty() && !r.closed)
         {
            c.unknown  = true;
            auto q     = c.plan();
            q.txns     = 6;
            c.life(q);  // opens what the death left, verifies, audits, writes, closes
         }
         totals.absorb(c);
      }
   totals.summary("death while a store is created");
   REQUIRE(totals.failures.empty());
   if (only.empty())
      for (const char* name : {"cb:zone_files_grown", "cb:zone_initialized", "provider:file_grown",
                               "open:process_state_reset", "repair:states_stored",
                               "repair:free_map_rebuilt", "open:record_written"})
      {
         INFO(name);
         CHECK(totals.deaths_at[name] > 0);
      }
}

TEST_CASE("large engine: a store left by a death refuses a read-only open and recovers after it",
          "[large-crash][read-only]")
{
   campaign c(env_u64("LGE_CRASH_SEED", 1) + 60);
   auto     p  = c.plan();
   p.clean_end = false;
   REQUIRE(c.life(p, 60000).failure == "");
   wait_for_store_lock(c.dir->path);
   const auto failure = in_child([&] {
      try
      {
         auto db = database::open(c.dir->path, psitri::open_mode::read_only, store_config());
      }
      catch (const std::runtime_error& e)
      {
         check(std::string(e.what()).find("not shut down cleanly") != std::string::npos,
               std::string("unexpected refusal: ") + e.what());
         return;
      }
      child_fail("a read-only open of a store its owner did not close was accepted");
   });
   REQUIRE(failure == "");
   // the refused open changed nothing: the next owner recovers and finds everything
   auto r = c.life(c.plan());
   REQUIRE(r.failure == "");
   REQUIRE(sal::recovery_mode(r.recovery) == sal::recovery_mode::app_crash);
   // and once closed, a read-only open reads it
   const auto reads = in_child([&] {
      auto db = database::open(c.dir->path, psitri::open_mode::read_only, store_config());
      auto rs = db->start_read_session();
      for (uint32_t root = 0; root < data_roots; ++root)
      {
         auto c2 = rs->create_cursor(root);
         auto st = c.state[root];  // as verified when the last life began: bring it to
         replay(st, c.seed, root, st.acked, c.prof);  // what that life acknowledged
         if (auto d = compare_tree(c2, st.model, 5); !d.empty())
            child_fail("read-only: root " + std::to_string(root) + ": " + d);
      }
   });
   REQUIRE(reads == "");
}

// ── the store at its limit (gofractally/psitri#48) ──────────────────────────────────────
// A store that cannot grow (it reached max_database_size, its filesystem has no more than
// min_free_disk_space free, or the operating system refused to reserve a segment's blocks)
// refuses the write that needs room with psitri::storage_full, before that write has
// changed anything. Nothing is aborted: readers and removes carry on, the compactor works
// from the segments kept in reserve for it, and writes succeed again once room exists.
// Before #48 the segment provider's thread threw "maximum block number reached" and the
// thread wrapper aborted the process, at the limit and again at every open with it.
namespace
{
   constexpr int64_t ceiling = int64_t(512) << 20;  // 16 segments
   engine::config full_config(int64_t max_size = ceiling)
   {
      auto cfg              = store_config();
      cfg.max_database_size = max_size;
      return cfg;
   }
   // Keys [first, last) of `root` present and intact; how many are not.
   uint32_t damaged_in(database& db, uint32_t root, uint32_t first, uint32_t last)
   {
      auto     rs  = db.start_read_session();
      auto     c   = rs->create_cursor(root);
      uint32_t bad = 0;
      for (uint32_t i = first; i < last; ++i)
      {
         auto v = c.get<std::string>(big_key(i));
         bad += !v || *v != *make_value(root, i, 0, big_value_size);
      }
      return bad;
   }
   // 1 MiB values, one commit each, at big_key(first), big_key(first + 1)... of `root`,
   // until a write is refused or `most` are in. Returns the index after the last one
   // committed; the refusal, if any, in `why`. `ack`: called after each commit returned.
   template <class Session, class Ack>
   uint32_t fill(Session& ws, uint32_t root, uint32_t first, uint32_t most,
                 std::optional<psitri::storage_full>& why, Ack&& ack)
   {
      why.reset();
      for (uint32_t i = first; i < first + most; ++i)
      {
         auto tx = ws.start_transaction(root);
         try
         {
            tx.upsert(big_key(i), std::string_view(*make_value(root, i, 0, big_value_size)));
         }
         catch (const psitri::storage_full& e)
         {
            why = e;
            tx.abort();
            return i;
         }
         tx.commit();
         ack(i + 1);
      }
      return first + most;
   }
   template <class Session>
   uint32_t fill(Session& ws, uint32_t root, uint32_t first, uint32_t most,
                 std::optional<psitri::storage_full>& why)
   {
      return fill(ws, root, first, most, why, [](uint32_t) {});
   }
   // Keep writing where a refusal is expected to end once the compactor has returned
   // segments: `count` more values, giving up after `seconds`.
   template <class Session>
   uint32_t fill_patiently(Session& ws, uint32_t root, uint32_t first, uint32_t count, int seconds)
   {
      const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(seconds);
      uint32_t   next     = first;
      while (next < first + count && std::chrono::steady_clock::now() < deadline)
      {
         std::optional<psitri::storage_full> why;
         next = fill(ws, root, next, first + count - next, why);
         if (why)
            std::this_thread::sleep_for(std::chrono::milliseconds(5));
      }
      return next;
   }
   std::string describe(const psitri::storage_full& e)
   {
      if (env_u64("LGE_CRASH_VERBOSE", 0))
         std::fprintf(stderr, "storage_full: %s\n", e.what());
      return std::string(e.which == psitri::storage_full::bound::disk_space ? "disk" : "size") +
             " limit " + std::to_string(e.limit_bytes >> 20) + " size " +
             std::to_string(e.size_bytes >> 20) + " free " + std::to_string(e.disk_free_bytes >> 20) +
             " margin " + std::to_string(e.disk_margin_bytes >> 20) + " errno " +
             std::to_string(e.os_error) + ": " + e.what();
   }
   void audit_clean(database& db, const std::string& when)
   {
      // Releases are finished by the release thread; an object that is still queued is
      // not a leak. Wait until every queue of every session is empty and nothing is in
      // flight (the audit itself only waits for the engine's own session).
      auto&      alloc    = db.underlying_allocator();
      const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(30);
      while (alloc.total_pending_releases() != 0 && std::chrono::steady_clock::now() < deadline)
         std::this_thread::sleep_for(std::chrono::milliseconds(1));
      const auto a = audit(db, true);
      check(a.error.empty(), "audit " + when + ": " + a.error);
   }
   // Run `fn(report)` in a child; `report(n)` tells the parent that n commits returned.
   template <class Fn>
   std::string in_reporting_child(uint32_t& committed, std::vector<std::string>& notes, Fn&& fn,
                                  int timeout_s = 120)
   {
      int fds[2];
      if (::pipe(fds) != 0)
         throw std::runtime_error("pipe failed");
      g_notes     = &notes;
      auto result = in_child([&] {
         ::close(fds[0]);
         fn([&](uint32_t n) {
            if (::write(fds[1], &n, 4) != 4)
               child_fail("cannot report");
         });
      }, timeout_s);
      g_notes = nullptr;
      ::close(fds[1]);
      committed = 0;
      for (uint32_t n; ::read(fds[0], &n, 4) == 4;)
         committed = n;
      ::close(fds[0]);
      return result;
   }
}  // namespace

TEST_CASE("large engine: a writer that fills the store gets storage_full, and the store "
          "opens again at the same limit",
          "[large-crash][full]")
{
   temporary_directory      dir;
   uint32_t                 committed = 0;
   std::vector<std::string> notes;
   auto failure = in_reporting_child(committed, notes, [&](auto report) {
      auto db = database::open(dir.path, psitri::open_mode::create_or_open, full_config());
      std::optional<psitri::storage_full> why;
      uint32_t                            n;
      {
         auto ws = db->start_write_session();
         n       = fill(*ws, 0, 0, 4000, why, report);
         check(why.has_value(), "4000 MiB fitted into a 512 MiB store");
         note(describe(*why));
         check(why->which == psitri::storage_full::bound::configured_size,
               "the bound reported is not the configured size");
         check(why->limit_bytes == uint64_t(ceiling), "the limit reported is not 512 MiB");
         check(why->size_bytes <= uint64_t(ceiling), "the store is larger than its limit");
         check(std::string(why->what()).find("max_database_size") != std::string::npos,
               "the message does not name the option");
         // the refused write left nothing, what was committed is there
         {
            auto rs = db->start_read_session();
            auto c  = rs->create_cursor(0);
            check(!c.get<std::string>(big_key(n)), "the refused key is in the tree");
         }
         check(damaged_in(*db, 0, 0, n) == 0, "committed values are missing or damaged");
         const auto u = db->usage();
         check(u.cannot_grow, "usage() does not say the store cannot grow");
         check(u.limit_bytes == uint64_t(ceiling) && u.size_bytes <= u.limit_bytes,
               "usage() reports limit " + std::to_string(u.limit_bytes) + " size " +
                   std::to_string(u.size_bytes));
         check(u.bound == psitri::storage_full::bound::configured_size,
               "usage() does not name the configured size as the bound in force");
         // (how many segments are available now says nothing about the moment of the
         // refusal: the compactor may have returned one since)
      }
      audit_clean(*db, "after the refusal");
   });
   REQUIRE(failure == "");
   std::printf("store at its limit of 512 MiB: %u commits of 1 MiB returned, then: %s\n", committed,
               notes.empty() ? "?" : notes[0].c_str());
   REQUIRE(committed > 200);  // 512 MiB less the 4 reserve segments, less what a commit wastes

   // The same limit again: it opens, reads, audits, lets keys be removed, and takes
   // writes again once the compactor has returned what the removes freed.
   wait_for_store_lock(dir.path);
   failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::open_existing, full_config());
      check(damaged_in(*db, 0, 0, committed) == 0, "committed values are missing or damaged");
      audit_clean(*db, "at the reopen");
      {
         auto ws = db->start_write_session();
         for (uint32_t i = 0; i < committed / 2; ++i)
         {
            auto tx = ws->start_transaction(0);
            check(tx.remove(big_key(i)) == 0, "a committed key cannot be removed");
            tx.commit();
         }
         check(damaged_in(*db, 0, committed / 2, committed) == 0, "the remaining values are damaged");
         const uint32_t end = fill_patiently(*ws, 0, committed, committed / 4, 60);
         check(end == committed + committed / 4,
               "after removing half, only " + std::to_string(end - committed) + " of " +
                   std::to_string(committed / 4) + " new values fitted");
         check(damaged_in(*db, 0, committed / 2, end) == 0, "values are damaged after refilling");
      }
      audit_clean(*db, "after refilling");
   });
   REQUIRE(failure == "");
}

TEST_CASE("large engine: at the limit readers and removes carry on, and room comes back "
          "without reopening",
          "[large-crash][full]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::create_or_open, full_config());
      std::optional<psitri::storage_full> why;
      std::atomic<uint32_t>               readable{0};
      std::atomic<bool>                   stop{false};
      std::atomic<uint64_t>               reads{0};
      std::string                         reader_error;
      // A reader that never stops: a new snapshot each round, one committed value checked.
      std::thread reader([&] {
         try
         {
            auto     rs = db->start_read_session();
            uint64_t i  = 0;
            while (!stop.load())
            {
               const uint32_t n = readable.load();
               if (n == 0)
                  continue;
               const uint32_t k = uint32_t(mix(i++, 17) % n);
               auto           c = rs->create_cursor(0);
               auto           v = c.get<std::string>(big_key(k));
               if (v && *v != *make_value(0, k, 0, big_value_size))
               {
                  reader_error = "a reader saw a damaged value";
                  return;
               }
               reads.fetch_add(1);
            }
         }
         catch (const std::exception& e)
         {
            reader_error = std::string("a reader got an exception: ") + e.what();
         }
      });
      struct join_reader
      {
         std::atomic<bool>& stop;
         std::thread&       t;
         ~join_reader()
         {
            stop.store(true);
            if (t.joinable())
               t.join();
         }
      } joiner{stop, reader};
      {
         auto           ws = db->start_write_session();
         const uint32_t n =
             fill(*ws, 0, 0, 4000, why, [&](uint32_t done) { readable.store(done); });
         check(why.has_value(), "the store did not fill");
         const uint64_t reads_at_refusal = reads.load();
         auto           ws2              = db->start_write_session();
         {
            // another root's writer is refused as well, however small its write
            auto tx      = ws2->start_transaction(1);
            bool refused = false;
            try
            {
               tx.upsert("small", "value");
            }
            catch (const psitri::storage_full&)
            {
               refused = true;
            }
            check(refused, "a small write on another root was not refused");
            tx.abort();
         }
         // removes are not refused
         for (uint32_t i = 0; i < n / 2; ++i)
         {
            auto tx = ws->start_transaction(0);
            check(tx.remove(big_key(i)) == 0, "a committed key cannot be removed");
            tx.commit();
         }
         // and what they freed comes back: the same open store takes writes again
         const uint32_t end = fill_patiently(*ws, 0, n, n / 4, 60);
         check(end == n + n / 4, "after removing half, only " + std::to_string(end - n) + " of " +
                                     std::to_string(n / 4) + " new values fitted");
         {
            auto tx = ws2->start_transaction(1);
            tx.upsert("small", "value");
            tx.commit();
         }
         check(damaged_in(*db, 0, n / 2, end) == 0, "values are damaged after refilling");
         for (int i = 0; i < 3000 && reads.load() <= reads_at_refusal + 10; ++i)
            std::this_thread::sleep_for(std::chrono::milliseconds(10));
         check(reads.load() > reads_at_refusal + 10, "the reader made no progress");
      }
      stop.store(true);
      reader.join();
      check(reader_error.empty(), reader_error);
      audit_clean(*db, "after the store was full and had room again");
   });
   REQUIRE(failure == "");
}

// A remove copies the path to its key before the old path is freed, so on a store that
// cannot grow it needs room too. It may take it from the reserve ordinary writes leave
// (two segments above the two kept for the compactor), and the compactor, working from
// its own two, returns the segments the removes empty. So a store filled to refusal can be
// emptied one remove and one commit at a time, by the open that filled it.
TEST_CASE("large engine: a store filled to refusal is emptied one remove at a time",
          "[large-crash][full]")
{
   temporary_directory dir;
   std::vector<std::string> notes;
   uint32_t                 unused = 0;
   const auto failure = in_reporting_child(unused, notes, [&](auto) {
      auto db = database::open(dir.path, psitri::open_mode::create_or_open, full_config());
      // Small keys, 200-byte values: every remove copies a page and the routers above it,
      // so emptying the store writes many times what the store holds.
      auto value_of = [](uint32_t i) { return std::string(200, char('a' + i % 26)); };
      auto small_fill = [&](auto& ws, uint32_t first) {
         uint32_t n = first;
         for (uint32_t batch = 256; batch; batch = batch == 256 ? 1 : 0)  // then one by one
            for (;;)
            {
               auto tx = ws.start_transaction(2);
               try
               {
                  for (uint32_t i = 0; i < batch; ++i)
                     tx.upsert(key_of(n + i), value_of(n + i));
               }
               catch (const psitri::storage_full&)
               {
                  tx.abort();
                  break;
               }
               tx.commit();
               n += batch;
               check(n < 20'000'000, "small keys never filled the store");
            }
         return n;
      };
      uint32_t first_fill = 0;
      {
         auto ws    = db->start_write_session();
         first_fill = small_fill(*ws, 0);
         const auto full = db->usage();
         uint32_t   least = 1u << 30;
         for (uint32_t i = 0; i < first_fill; ++i)
         {
            auto tx = ws->start_transaction(2);
            try
            {
               check(tx.remove(key_of(i)) == 0, "a small key is missing");
            }
            catch (const psitri::storage_full& e)
            {
               child_fail("remove " + std::to_string(i) + " of " + std::to_string(first_fill) +
                          " was refused: " + e.what());
            }
            tx.commit();
            if (i % 1024 == 0)
               least = std::min<uint32_t>(
                   least, uint32_t(std::max<int64_t>(0, db->usage().available_segments)));
         }
         auto rs = db->start_read_session();
         check(!rs->create_cursor(2).seek_begin(), "the root is not empty");
         const auto end = db->usage();
         note("filled with " + std::to_string(first_fill) + " keys (" +
              std::to_string(full.size_bytes >> 20) + " MiB, " +
              std::to_string(full.available_segments) + " segments available); removed one per "
              "commit; fewest segments available on the way " + std::to_string(least) + "; then " +
              std::to_string(end.size_bytes >> 20) + " MiB");
         check(end.size_bytes <= uint64_t(ceiling), "the store grew past its limit");
      }
      audit_clean(*db, "after emptying the store");
      {
         // and it fills again to about where it was
         auto     ws     = db->start_write_session();
         uint32_t second = 0;
         const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(60);
         while (second < first_fill * 9 / 10 && std::chrono::steady_clock::now() < deadline)
         {
            second = small_fill(*ws, second);
            std::this_thread::sleep_for(std::chrono::milliseconds(5));
         }
         check(second >= first_fill * 9 / 10,
               "the emptied store took only " + std::to_string(second) + " keys, it took " +
                   std::to_string(first_fill) + " before");
         auto rs = db->start_read_session();
         auto c  = rs->create_cursor(2);
         for (uint32_t i = 0; i < second; i += 997)
         {
            auto v = c.get<std::string>(key_of(i));
            check(v && *v == value_of(i), "a value is damaged after refilling");
         }
      }
      audit_clean(*db, "after refilling the emptied store");
   });
   for (auto& n : notes)
      std::printf("emptying a full store: %s\n", n.c_str());
   REQUIRE(failure == "");
}

// The other way out of a full store: dropping a root allocates nothing and frees its tree.
TEST_CASE("large engine: dropping the root of a full store frees it", "[large-crash][full]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::create_or_open, full_config());
      std::optional<psitri::storage_full> why;
      {
         auto           ws = db->start_write_session();
         const uint32_t n  = fill(*ws, 0, 0, 4000, why);
         check(why.has_value(), "the store did not fill");
         {
            auto tx = ws->start_transaction(0);
            tx.primary().set_root({});
            tx.commit();
         }
         auto rs = db->start_read_session();
         check(!rs->create_cursor(0).seek_begin(), "the root is not empty");
         const uint32_t again = fill_patiently(*ws, 0, 0, n * 9 / 10, 60);
         check(again == n * 9 / 10, "the emptied store took only " + std::to_string(again) +
                                        " values, it took " + std::to_string(n) + " before");
         check(damaged_in(*db, 0, 0, again) == 0, "values are damaged after refilling");
      }
      audit_clean(*db, "after the root was dropped and the store refilled");
   });
   REQUIRE(failure == "");
}

// Compaction needs room to make room. With the store full of half-dead segments (every
// other value removed) and ordinary writes refused, the compactor still has its reserve to
// copy into: the number of segments nobody uses rises without any help.
TEST_CASE("large engine: a full store is still compacted", "[large-crash][full]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto cfg = full_config();
      // compact a segment as soon as an eighth of it is dead
      cfg.compact_unpinned_unused_threshold_mb = 4;
      cfg.compact_pinned_unused_threshold_mb   = 4;
      auto db = database::open(dir.path, psitri::open_mode::create_or_open, cfg);
      std::optional<psitri::storage_full> why;
      {
         auto           ws = db->start_write_session();
         const uint32_t n  = fill(*ws, 0, 0, 4000, why);
         check(why.has_value(), "the store did not fill");
         const auto before = db->usage();
         for (uint32_t i = 0; i < n; i += 2)
         {
            auto tx = ws->start_transaction(0);
            check(tx.remove(big_key(i)) == 0, "a value is missing");
            tx.commit();
         }
         const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(60);
         auto       now      = db->usage();
         while (now.available_segments < before.available_segments + 4 &&
                std::chrono::steady_clock::now() < deadline)
         {
            std::this_thread::sleep_for(std::chrono::milliseconds(10));
            now = db->usage();
         }
         note("segments available: " + std::to_string(before.available_segments) +
              " when refused, " + std::to_string(now.available_segments) +
              " after every other value was removed; size " + std::to_string(now.size_bytes >> 20) +
              " MiB");
         check(now.available_segments >= before.available_segments + 4,
               "the compactor returned no segments on the full store: " +
                   std::to_string(before.available_segments) + " -> " +
                   std::to_string(now.available_segments));
         check(now.size_bytes <= uint64_t(ceiling), "the store grew past its limit");
         for (uint32_t i = 1; i < n; i += 2)
            check(damaged_in(*db, 0, i, i + 1) == 0, "a kept value is damaged");
      }
      audit_clean(*db, "after compaction at the limit");
   });
   REQUIRE(failure == "");
}

// A limit at or below the store's size. The store opens whatever the limit is (the Small
// Engine refuses such an open; here the limit does not size the mapping) and reads; it
// cannot grow, and max_database_size is never exceeded, not even for the reserve. So what
// can be done to it depends on what it has free: with nothing free, as after a clean close
// (which gives the free end of the file back), no write and no remove has a segment to
// start in, and the ways out are to drop a root, which allocates nothing, or to give the
// store a limit with at least its reserve (128 MiB) above its size.
TEST_CASE("large engine: a store opened with a limit below its size opens and cannot grow",
          "[large-crash][full]")
{
   temporary_directory dir;
   uint32_t            n = 0;
   std::vector<std::string> notes;
   auto failure = in_reporting_child(n, notes, [&](auto report) {
      auto db = database::open(dir.path, psitri::open_mode::create_or_open, full_config());
      auto ws = db->start_write_session();
      std::optional<psitri::storage_full> why;
      fill(*ws, 0, 0, 200, why, report);
      fill(*ws, 1, 0, 20, why);
   });
   REQUIRE(failure == "");
   REQUIRE(n == 200);
   const int64_t low = int64_t(96) << 20;
   wait_for_store_lock(dir.path);
   failure = in_child([&] {
      auto       db = database::open(dir.path, psitri::open_mode::open_existing, full_config(low));
      const auto u  = db->usage();
      check(u.size_bytes > uint64_t(low) && u.limit_bytes == uint64_t(low),
            "usage() reports size " + std::to_string(u.size_bytes) + " limit " +
                std::to_string(u.limit_bytes));
      check(damaged_in(*db, 0, 0, n) == 0, "committed values are missing or damaged");
      {
         auto ws = db->start_write_session();
         std::optional<psitri::storage_full> why;
         const uint32_t more = fill(*ws, 0, n, 400, why);
         check(why.has_value() && why->which == psitri::storage_full::bound::configured_size &&
                   why->limit_bytes == uint64_t(low),
               "writing past a lowered limit was not refused with it");
         check(more == n, std::to_string(more - n) + " values went into a store over its limit");
         // nothing is free, so a remove has nowhere to copy a path to either
         bool refused = false;
         {
            auto tx = ws->start_transaction(0);
            try
            {
               (void)tx.remove(big_key(0));
            }
            catch (const psitri::storage_full&)
            {
               refused = true;
            }
            tx.abort();
         }
         check(refused, "a remove found a segment in a store over its limit with none free");
         check(db->usage().size_bytes == u.size_bytes, "the store grew past its limit");
         // dropping a root needs no segment, and gives the store room again
         {
            auto tx = ws->start_transaction(0);
            tx.primary().set_root({});
            tx.commit();
         }
         uint32_t removed = 0;
         const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(60);
         while (removed < 20 && std::chrono::steady_clock::now() < deadline)
         {
            auto tx = ws->start_transaction(1);
            try
            {
               check(tx.remove(big_key(removed)) == 0, "a value of root 1 is missing");
               tx.commit();
               ++removed;
            }
            catch (const psitri::storage_full&)
            {
               tx.abort();  // (the dropped tree's segments are still on their way back)
               std::this_thread::sleep_for(std::chrono::milliseconds(5));
            }
         }
         check(removed == 20, "after a root was dropped, removes still found no room");
         check(db->usage().size_bytes <= u.size_bytes, "the store grew past its limit");
      }
      audit_clean(*db, "under a lowered limit");
   });
   REQUIRE(failure == "");
   // and read-only, with the same low limit
   wait_for_store_lock(dir.path);
   failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::read_only, full_config(low));
      auto rs = db->start_read_session();
      auto c  = rs->create_cursor(1);
      (void)c.seek_begin();
   });
   REQUIRE(failure == "");
}

// Where ordinary writes stop, in numbers (asked by a node's developers, who saw the first
// refusal about one segment below the limit and not four). A store as a node has it at
// its start; the limit set to its size then plus N; 1 MiB values, one per commit, until
// storage_full. At the refusal: the segment file is as long as the limit allows (to a
// segment), and the reserve is four segments INSIDE it that were prepared and never
// written. usage() says so: no segment left for ordinary writes, 128 MiB of reserve held.
// Removes then succeed out of the reserve, and an ordinary write is still refused.
namespace
{
   struct census
   {
      uint32_t segments = 0, free = 0, unwritten = 0, written = 0;
   };
   // Every segment of the file: free (in the free map), prepared and not yet written
   // (in a ready queue, or just handed to a session), or written.
   census segments_of(database& db)
   {
      census c;
      for (auto& sg : db.underlying_allocator().dump().segments)
      {
         ++c.segments;
         if (sg.is_free)
            ++c.free;
         else if (sg.alloc_pos <= 0 && !sg.is_read_only && !sg.is_finalized)
            ++c.unwritten;
         else
            ++c.written;
      }
      return c;
   }
}  // namespace

TEST_CASE("large engine: ordinary writes stop when only the reserve is left, which lies inside "
          "the segment file",
          "[large-crash][full][reserve-inside]")
{
   const uint64_t mib = uint64_t(1) << 20;
   for (const uint64_t headroom : {256 * mib, 160 * mib})
   {
      temporary_directory      dir;
      std::vector<std::string> notes;
      uint32_t                 unused = 0;
      const auto failure = in_reporting_child(unused, notes, [&](auto) {
         auto cfg              = store_config();
         cfg.max_database_size = int64_t(64) << 30;  // none to speak of, as at a node's start
         auto db = database::open(dir.path, psitri::open_mode::create_or_open, cfg);
         auto ws = db->start_write_session();
         std::optional<psitri::storage_full> why;
         check(fill(*ws, 1, 0, 3, why) == 3 && !why, "the store refused its first writes");
         // (a node has been up for a while: the provider has prepared the segments it
         // keeps ready, and the file has stopped growing)
         for (uint64_t size = 0, quiet = 0; quiet < 300; ++quiet)
         {
            std::this_thread::sleep_for(std::chrono::milliseconds(1));
            if (const uint64_t now = db->usage().size_bytes; now != size)
               size = now, quiet = 0;
         }
         const auto     start = db->usage();
         const uint64_t limit = start.size_bytes + headroom;
         db->set_storage_limits(int64_t(limit), cfg.min_free_disk_space);
         const uint32_t n = fill(*ws, 0, 0, 4000, why);
         check(why.has_value(), "the store took 4000 MiB");
         const auto u = db->usage();
         const auto c = segments_of(*db);
         const uint64_t tail = ws->allocator_session_for_testing().current_allocation_capacity();
         note("limit = size at start (" + std::to_string(start.size_bytes / mib) + " MiB, of which " +
              std::to_string(start.available_segments) + " segments prepared and empty) + " +
              std::to_string(headroom / mib) + " MiB = " + std::to_string(limit / mib) +
              " MiB: " + std::to_string(n) + " commits of 1 MiB accepted (" +
              std::to_string(uint64_t(n) * big_value_size / mib) + " MiB), then storage_full with " +
              "size_bytes " + std::to_string(u.size_bytes / mib) + " MiB (" +
              std::to_string((limit - u.size_bytes) / mib) + " MiB below the limit, " +
              std::to_string(u.growable_segments) + " segments of growth left); the file has " +
              std::to_string(c.segments) + " segments: " + std::to_string(c.written) + " written, " +
              std::to_string(c.unwritten) + " prepared and empty, " + std::to_string(c.free) +
              " free; available_segments " + std::to_string(u.available_segments) + ", promised " +
              std::to_string(u.promised_segments) + ", ordinary_bytes_left " +
              std::to_string(u.ordinary_bytes_left / mib) + " MiB, reserve_bytes_held " +
              std::to_string(u.reserve_bytes_held / mib) + " MiB; the writer's open segment has " +
              std::to_string(tail / mib) + " MiB unused; store_bytes " +
              std::to_string(u.store_bytes / mib) + " MiB on disk in all files (" +
              std::to_string(u.store_disk_bytes / mib) + " MiB allocated)");
         // the file is as long as the limit lets it be, and no longer
         check(u.size_bytes <= limit && limit - u.size_bytes < sal::segment_size,
               "the segment file is " + std::to_string((limit - u.size_bytes) / mib) +
                   " MiB below its limit at the first refusal");
         check(u.size_bytes == uint64_t(c.segments) * sal::segment_size,
               "size_bytes is not the length of the segment file");
         // what is left is the reserve, whole, inside the file, and unwritten
         check(u.ordinary_segments_left == 0 && u.ordinary_bytes_left == 0,
               "usage() says ordinary writes have room after one was refused");
         check(u.available_segments == int64_t(u.reserve_segments),
               std::to_string(u.available_segments) + " segments are available at the first "
               "refusal of an ordinary write; the reserve is " + std::to_string(u.reserve_segments));
         check(u.reserve_bytes_held == uint64_t(u.reserve_segments) * sal::segment_size,
               "usage() does not report the reserve as held");
         check(c.free + c.unwritten >= u.reserve_segments,
               "fewer segments are unwritten in the file than the reserve");
         // what was accepted: the headroom and what the store had prepared at the start,
         // less the reserve, to a segment or two (the tails that 1 MiB values leave)
         const int64_t expected = int64_t(headroom / sal::segment_size) + start.available_segments -
                                  int64_t(u.reserve_segments);
         const int64_t taken    = int64_t(uint64_t(n) * big_value_size / sal::segment_size);
         check(taken >= expected - 2 && taken <= expected + 1,
               "accepted " + std::to_string(taken) + " segments of values, expected about " +
                   std::to_string(expected));
         check(u.store_bytes > u.size_bytes && u.store_disk_bytes > 0,
               "store_bytes does not count the files beside the segment file");

         // an ordinary write does not get into the reserve however often it asks
         for (int attempt = 0; attempt < 20; ++attempt)
         {
            auto tx      = ws->start_transaction(0);
            bool refused = false;
            try
            {
               tx.upsert(big_key(900000), std::string_view(*make_value(0, 900000, 0, big_value_size)));
            }
            catch (const psitri::storage_full&)
            {
               refused = true;
            }
            tx.abort();
            check(refused, "an ordinary write was accepted with only the reserve left");
         }
         check(db->usage().available_segments == int64_t(u.reserve_segments),
               "refused ordinary writes changed what is available");

         // on the full store: removes work, out of the reserve (they copy the path to
         // their key into one of its segments)
         // (48 of them: the compactor gives a segment back once a segment's worth of
         // what the removes freed has come together)
         uint32_t removed = 0;
         int64_t  least   = u.available_segments;
         for (; removed < 48; ++removed)
         {
            auto tx = ws->start_transaction(0);
            check(tx.remove(big_key(removed)) == 0, "a committed key cannot be removed");
            tx.commit();
            least = std::min(least, db->usage().available_segments);
         }
         const auto after = db->usage();
         note("48 removes of 1 MiB values succeeded; available_segments went down to " +
              std::to_string(least) + " (a remove opened a segment of the reserve) and is " +
              std::to_string(after.available_segments) + " now, ordinary_bytes_left " +
              std::to_string(after.ordinary_bytes_left / mib) + " MiB");
         check(least >= int64_t(sal::allocator::compactor_reserve_segments),
               "removes went into the compactor's part of the reserve");
         // once the compactor has returned the removed values' segments, writes resume
         check(fill_patiently(*ws, 0, 900001, 8, 60) == 900009, "writes did not resume after removes");
         check(damaged_in(*db, 0, removed, n) == 0, "committed values are damaged");
         ws.reset();
         audit_clean(*db, "after filling to the reserve");
      }, 300);
      for (auto& text : notes)
         std::printf("reserve inside the file: %s\n", text.c_str());
      REQUIRE(failure == "");
   }
}

// A store that is created where it cannot grow by one segment (a limit below a segment, a
// disk at its margin) opens with a segment file of no bytes, and its sessions exist
// before the file has a first segment. When the limit is raised they must address the
// segments that are added then.
TEST_CASE("large engine: sessions made while the segment file is empty address the segments "
          "added later",
          "[large-crash][full]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::create_or_open,
                               full_config(int64_t(16) << 20));
      check(db->usage().size_bytes == 0, "a store limited to 16 MiB has a segment");
      auto ws = db->start_write_session();
      std::optional<psitri::storage_full> why;
      check(fill(*ws, 0, 0, 1, why) == 0 && why, "a store with no segment took a write");
      db->set_storage_limits(ceiling, int64_t(1) << 30);
      check(fill_patiently(*ws, 0, 0, 40, 60) == 40, "the store did not grow after its limit was raised");
      check(damaged_in(*db, 0, 0, 40) == 0, "values are damaged");
      // through the background threads' sessions too: a root for the release thread to
      // destroy, rewrites for the compactor to move
      check(fill(*ws, 1, 0, 60, why) == 60 && !why, "the second root was refused");
      {
         auto tx = ws->start_transaction(1);
         tx.primary().set_root({});
         tx.commit();
      }
      for (int round = 0; round < 6; ++round)
         check(fill(*ws, 0, 0, 40, why) == 40 && !why, "a rewrite was refused");
      check(damaged_in(*db, 0, 0, 40) == 0, "values are damaged after compaction");
      ws.reset();
      audit_clean(*db, "after growing from no segment");
   });
   REQUIRE(failure == "");
}

// A store that has been emptied gives its whole segment file back at a clean close: the
// file is then 0 bytes long, in a store that exists. Opened again, its sessions are made
// before the file has a first segment again, and must still address the segments that
// are added afterwards (the address the file is mapped at is fixed by the reservation
// made at open, whether or not anything is mapped there yet).
TEST_CASE("large engine: a store emptied down to a segment file of no bytes takes writes and "
          "reads after it is reopened",
          "[large-crash][full]")
{
   temporary_directory dir;
   auto failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::create_or_open, full_config());
      {
         auto ws = db->start_write_session();
         std::optional<psitri::storage_full> why;
         check(fill(*ws, 0, 0, 40, why) == 40 && !why, "an empty store refused a write");
         auto tx = ws->start_transaction(0);
         tx.primary().set_root({});
         tx.commit();
      }
      audit_clean(*db, "after the root was dropped");
      // every segment comes back before the close (the compactor returns them)
      const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(60);
      auto&      alloc    = db->underlying_allocator();
      while (alloc.total_allocated_objects() != 0 && std::chrono::steady_clock::now() < deadline)
         std::this_thread::sleep_for(std::chrono::milliseconds(5));
      std::this_thread::sleep_for(std::chrono::milliseconds(500));
   });
   REQUIRE(failure == "");
   wait_for_store_lock(dir.path);
   REQUIRE(fs::file_size(dir.path / "segs") == 0);  // what this case is about
   for (auto mode : {psitri::open_mode::read_only, psitri::open_mode::open_existing})
   {
      failure = in_child([&] {
         auto db = database::open(dir.path, mode, full_config());
         {
            auto rs = db->start_read_session();
            auto c  = rs->create_cursor(0);
            check(!c.seek_begin(), "an emptied store has keys");
         }
         if (mode == psitri::open_mode::read_only)
            return;
         {
            auto ws = db->start_write_session();
            std::optional<psitri::storage_full> why;
            check(fill(*ws, 0, 0, 40, why) == 40 && !why, "a reopened empty store refused a write");
         }
         check(damaged_in(*db, 0, 0, 40) == 0, "values written after the reopen are damaged");
         audit_clean(*db, "after writing into a reopened empty store");
         // The background threads' sessions were made before the file had a segment:
         // a second root is written and dropped, which the release thread destroys, and
         // the first is rewritten until the compactor has moved what is live.
         {
            auto ws = db->start_write_session();
            std::optional<psitri::storage_full> why;
            check(fill(*ws, 1, 0, 60, why) == 60 && !why, "the second root was refused");
            {
               auto tx = ws->start_transaction(1);
               tx.primary().set_root({});
               tx.commit();
            }
            for (int round = 0; round < 6; ++round)
               check(fill(*ws, 0, 0, 40, why) == 40 && !why, "a rewrite was refused");
         }
         audit_clean(*db, "after the background threads worked in a reopened empty store");
         check(damaged_in(*db, 0, 0, 40) == 0, "values are damaged after compaction");
      });
      REQUIRE(failure == "");
      wait_for_store_lock(dir.path);
   }
   // and what was written is there after one more close and open
   failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::open_existing, full_config());
      check(damaged_in(*db, 0, 0, 40) == 0, "values are damaged after the second reopen");
      audit_clean(*db, "at the second reopen");
   });
   REQUIRE(failure == "");
}

// The disk as the limit. The filesystem's free space is read each time the store is about
// to grow; the test seam stands in for the filesystem (a real small filesystem cannot be
// made without privileges). With less than min_free_disk_space free the store stops
// growing; when space appears, it grows again, in the same open.
TEST_CASE("large engine: a full disk refuses writes by the margin, and growth resumes when "
          "space appears",
          "[large-crash][full]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto cfg                = full_config(int64_t(4) << 30);
      cfg.min_free_disk_space = int64_t(256) << 20;
      auto  db    = database::open(dir.path, psitri::open_mode::create_or_open, cfg);
      auto& alloc = db->underlying_allocator();
      std::optional<psitri::storage_full> why;
      {
         auto     ws = db->start_write_session();
         uint32_t n  = fill(*ws, 0, 0, 40, why);
         check(n == 40 && !why, "an empty store refused a write");
         // the disk now has 280 MiB free: less than a segment above the margin
         alloc.testing_set_free_disk_space(int64_t(280) << 20);
         const uint64_t size_then = db->usage().size_bytes;
         n                        = fill(*ws, 0, n, 4000, why);
         check(why.has_value(), "the store kept growing on a full disk");
         note(describe(*why));
         check(why->which == psitri::storage_full::bound::disk_space, "the bound is not the disk");
         check(why->disk_free_bytes <= uint64_t(280) << 20 &&
                   why->disk_free_bytes >= uint64_t(280 - 128) << 20 &&
                   why->disk_margin_bytes == uint64_t(256) << 20 && why->os_error == 0,
               "the numbers of the refusal are not the disk's");
         check(std::string(why->what()).find("min_free_disk_space") != std::string::npos,
               "the message does not name the option");
         const auto u = db->usage();
         check(u.bound == psitri::storage_full::bound::disk_space && u.cannot_grow &&
                   u.disk_free_bytes == why->disk_free_bytes,
               "usage() does not report the disk as the bound in force");
         check(u.limit_bytes == u.size_bytes + (u.disk_free_bytes > u.min_free_disk_space
                                                    ? u.disk_free_bytes - u.min_free_disk_space
                                                    : 0),
               "the limit in force is not size + free - margin");
         // Ordinary writes got nothing from the disk; the reserve of four segments may
         // come out of the margin.
         check(u.size_bytes <= size_then + 4 * uint64_t(sal::segment_size),
               "the store grew by " + std::to_string((u.size_bytes - size_then) >> 20) +
                   " MiB on a disk with 24 MiB above the margin");
         // removes work
         for (uint32_t i = 0; i < 20; ++i)
         {
            auto tx = ws->start_transaction(0);
            check(tx.remove(big_key(i)) == 0, "a committed key cannot be removed");
            tx.commit();
         }
         // space appears: the same open grows again
         alloc.testing_set_free_disk_space(-1);
         const uint32_t end = fill_patiently(*ws, 0, n, 300, 60);
         check(end == n + 300, "growth did not resume: " + std::to_string(end - n) + " of 300");
         check(!db->usage().cannot_grow, "usage() still says the store cannot grow");
         check(damaged_in(*db, 0, 20, end) == 0, "values are damaged");
      }
      audit_clean(*db, "after the disk was full");
   });
   REQUIRE(failure == "");
}

// The reservation of a segment's blocks is what reports "no space": the store asks the
// filesystem for the blocks when it extends the file, instead of finding out at the first
// write to a page that cannot be backed (SIGBUS, in whatever thread). Here the reservation
// is made to fail as a full filesystem makes it fail.
TEST_CASE("large engine: a refused block reservation is storage_full, not a fault",
          "[large-crash][full]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto  db    = database::open(dir.path, psitri::open_mode::create_or_open,
                                   full_config(int64_t(4) << 30));
      auto& alloc = db->underlying_allocator();
      std::optional<psitri::storage_full> why;
      {
         auto     ws = db->start_write_session();
         uint32_t n  = fill(*ws, 0, 0, 40, why);
         check(n == 40 && !why, "an empty store refused a write");
         alloc.testing_fail_reservations(1u << 30, ENOSPC);
         n = fill(*ws, 0, n, 4000, why);
         check(why.has_value(), "the store kept growing without reservations");
         note(describe(*why));
         check(why->which == psitri::storage_full::bound::disk_space && why->os_error == ENOSPC,
               "the refusal does not carry the reservation's error");
         const auto u = db->usage();
         check(u.cannot_grow && u.last_reservation_error == ENOSPC,
               "usage() does not report the refused reservation");
         check(damaged_in(*db, 0, 0, n) == 0, "committed values are missing or damaged");
         alloc.testing_fail_reservations(0, 0);
         const uint32_t end = fill_patiently(*ws, 0, n, 300, 60);
         check(end == n + 300, "growth did not resume: " + std::to_string(end - n) + " of 300");
         check(db->usage().last_reservation_error == 0, "the error was not cleared");
      }
      audit_clean(*db, "after refused reservations");
   });
   REQUIRE(failure == "");
}

// The same from the operating system itself: a file size limit (RLIMIT_FSIZE) makes the
// reservation of a segment fail with EFBIG, on any filesystem, without privileges. (With
// the signal's default action the process is ended by SIGXFSZ before any error is
// returned; an embedder that sets such a limit has to ignore that signal.)
TEST_CASE("large engine: a file size limit of the process is storage_full at the reservation",
          "[large-crash][full]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      ::signal(SIGXFSZ, SIG_IGN);
      auto db = database::open(dir.path, psitri::open_mode::create_or_open,
                               full_config(int64_t(4) << 30));
      std::optional<psitri::storage_full> why;
      {
         auto     ws = db->start_write_session();
         uint32_t n  = fill(*ws, 0, 0, 40, why);
         check(n == 40 && !why, "an empty store refused a write");
         struct rlimit lim;
         check(::getrlimit(RLIMIT_FSIZE, &lim) == 0, "getrlimit failed");
         lim.rlim_cur = rlim_t(320) << 20;  // the segment file may reach 320 MiB
         check(::setrlimit(RLIMIT_FSIZE, &lim) == 0, "setrlimit failed");
         n = fill(*ws, 0, n, 4000, why);
         check(why.has_value(), "the store grew past the process's file size limit");
         note(describe(*why));
         check(why->which == psitri::storage_full::bound::disk_space && why->os_error == EFBIG,
               "the refusal does not carry EFBIG");
         check(db->usage().size_bytes <= uint64_t(320) << 20, "the file is past the limit");
         check(damaged_in(*db, 0, 0, n) == 0, "committed values are missing or damaged");
         for (uint32_t i = 0; i < n; i += 2)
         {
            auto tx = ws->start_transaction(0);
            check(tx.remove(big_key(i)) == 0, "a committed key cannot be removed");
            tx.commit();
         }
      }
      audit_clean(*db, "under a file size limit");
   });
   REQUIRE(failure == "");
}

// The limit raised while the store is open: growth resumes, no reopen.
TEST_CASE("large engine: raising max_database_size on an open store lets it grow again",
          "[large-crash][full]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::create_or_open, full_config());
      std::optional<psitri::storage_full> why;
      {
         auto           ws = db->start_write_session();
         const uint32_t n  = fill(*ws, 0, 0, 4000, why);
         check(why.has_value(), "the store did not fill");
         db->set_storage_limits(2 * ceiling, full_config().min_free_disk_space);
         const uint32_t end = fill_patiently(*ws, 0, n, 300, 60);
         check(end == n + 300, "growth did not resume: " + std::to_string(end - n) + " of 300");
         const auto u = db->usage();
         check(u.limit_bytes == uint64_t(2 * ceiling) && u.size_bytes > uint64_t(ceiling),
               "usage() reports limit " + std::to_string(u.limit_bytes) + " size " +
                   std::to_string(u.size_bytes));
         why.reset();
         const uint32_t last = fill(*ws, 0, end, 4000, why);
         check(why && why->limit_bytes == uint64_t(2 * ceiling), "the raised limit does not hold");
         check(damaged_in(*db, 0, 0, last) == 0, "values are damaged");
      }
      audit_clean(*db, "after the limit was raised");
   });
   REQUIRE(failure == "");
}

// A value of many segments needs segments the store does not keep ready. They are added
// BEFORE the write starts (the writer is promised only segments that exist), so a disk
// that fills up in the meantime refuses the write whole, and it has changed nothing.
TEST_CASE("large engine: a large value the store cannot hold is refused before it is begun",
          "[large-crash][full]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto  db    = database::open(dir.path, psitri::open_mode::create_or_open,
                                   full_config(int64_t(4) << 30));
      auto& alloc = db->underlying_allocator();
      std::optional<psitri::storage_full> why;
      const std::string huge(size_t(360) << 20, 'h');
      {
         auto     ws = db->start_write_session();
         uint32_t n  = fill(*ws, 0, 0, 20, why);
         check(n == 20 && !why, "an empty store refused a write");
         const auto objects = db->engine_for_testing().object_count();
         alloc.testing_fail_reservations(1u << 30, ENOSPC);
         for (int attempt = 0; attempt < 3; ++attempt)
         {
            auto tx      = ws->start_transaction(0);
            bool refused = false;
            try
            {
               tx.upsert("huge", huge);
            }
            catch (const psitri::storage_full& e)
            {
               refused = true;
               check(std::string(e.what()).find("cannot give a write the segments") !=
                         std::string::npos,
                     std::string("refused after it had begun: ") + e.what());
               check(e.os_error == ENOSPC, "the refusal does not carry the reservation's error");
            }
            check(refused, "360 MiB went into a store that could not grow");
            check(!tx.template get<std::string>("huge"), "the refused value is in the transaction");
            tx.abort();
         }
         db->wait_for_compactor();
         check(db->engine_for_testing().object_count() == objects,
               "the refused writes left objects behind");
         check(damaged_in(*db, 0, 0, n) == 0, "committed values are missing or damaged");
         alloc.testing_fail_reservations(0, 0);
         {
            auto tx = ws->start_transaction(0);
            tx.upsert("huge", huge);
            tx.commit();
         }
         auto rs = db->start_read_session();
         auto v  = rs->create_cursor(0).get<std::string>("huge");
         check(v && *v == huge, "the large value does not read back");
      }
      audit_clean(*db, "after a large value was refused");
   }, 300);
   REQUIRE(failure == "");
}

// ── death at the limit ──────────────────────────────────────────────────────────────────
// The process is killed while the store is at its limit: as the provider records that it
// cannot grow, as a writer is being refused, between the reservation of a segment's blocks
// and its mapping, as the file is about to grow, and as a write gives up on promised room.
// The next open recovers: every acknowledged commit is there, the audit is clean (nothing
// claimed and lost), and the store works.
namespace
{
   enum limit_kind
   {
      at_size,           // max_database_size
      at_reservation,    // every block reservation refused
      at_partial,        // refused after the file had already been made longer
      at_large_value,    // a value of many segments: the provider adds them on demand
      at_control_blocks  // no control block left and no zone to be had
   };
   void die_at_the_limit(const std::string& point, uint64_t at, limit_kind kind)
   {
      temporary_directory      dir;
      uint32_t                 committed = 0;
      std::vector<std::string> notes;
      const int64_t            limit = kind == at_size ? ceiling : int64_t(4) << 30;
      auto ended = in_reporting_child(committed, notes, [&](auto report) {
         crash::install();
         auto  db    = database::open(dir.path, psitri::open_mode::create_or_open, full_config(limit));
         auto& alloc = db->underlying_allocator();
         auto  ws    = db->start_write_session();
         std::optional<psitri::storage_full> why;
         uint32_t n = fill(*ws, 0, 0, 20, why, report);
         crash::arm(point, at);
         if (kind == at_reservation)
            alloc.testing_fail_reservations(1u << 30, ENOSPC);
         if (kind == at_partial)
            alloc.testing_fail_reservations(1u << 30, ENOSPC, true);
         if (kind == at_large_value)
         {
            const std::string huge(size_t(700) << 20, 'h');
            auto              tx = ws->start_transaction(1);
            tx.upsert("huge", huge);
            tx.commit();
         }
         if (kind == at_control_blocks)
         {
            alloc.testing_fail_zone_growth(1u << 30, ENOSPC);
            alloc.testing_withhold_control_blocks(uint64_t(1) << 40);
            ws->allocator_session_for_testing().testing_forget_admission();
         }
         n = fill(*ws, 0, n, kind == at_large_value ? 40 : 4000, why, report);
         // refused: again and again, and a remove, so that every refusal path is passed
         for (int i = 0; i < 40; ++i)
            fill(*ws, 0, n, 1, why);
         try
         {
            auto tx = ws->start_transaction(0);
            (void)tx.remove(big_key(0));
            tx.commit();
         }
         catch (const psitri::storage_full&)
         {
         }
         note("not reached");
      });
      INFO("crash point " << point << ", pass " << at);
      REQUIRE(notes.empty());  // "not reached": the marker was never passed
      REQUIRE(ended == "the child died of signal 9");
      REQUIRE(committed >= 20);
      wait_for_store_lock(dir.path);
      const auto reopened = in_child([&] {
         auto db = database::open(dir.path, psitri::open_mode::open_existing, full_config(limit));
         check(db->recovery_performed() == sal::recovery_mode::app_crash,
               "the open after a death ran no recovery");
         // big_key(0) may have been removed by the life's last step; every other
         // acknowledged commit is there
         check(damaged_in(*db, 0, 1, committed) == 0,
               "acknowledged values are missing or damaged after the death");
         audit_clean(*db, "after a death at " + point);
         auto ws = db->start_write_session();
         for (uint32_t i = 1; i < committed; i += 2)
         {
            auto tx = ws->start_transaction(0);
            check(tx.remove(big_key(i)) == 0, "a committed key cannot be removed");
            tx.commit();
         }
         const uint32_t end = fill_patiently(*ws, 0, committed + 1, 20, 60);
         check(end == committed + 21, "the recovered store takes no writes");
      });
      REQUIRE(reopened == "");
   }
}  // namespace

TEST_CASE("large engine: death as the provider records that the store cannot grow",
          "[large-crash][full][full-death]")
{
   die_at_the_limit("provider:growth_refused", 1, at_size);
   die_at_the_limit("provider:growth_refused", 25, at_size);
   die_at_the_limit("provider:growth_refused", 3, at_reservation);
}
TEST_CASE("large engine: death as a writer is refused", "[large-crash][full][full-death]")
{
   die_at_the_limit("segment:refused", 1, at_size);
   die_at_the_limit("segment:refused", 2, at_size);
   die_at_the_limit("segment:refused", 1, at_reservation);
}
TEST_CASE("large engine: death between the reservation of a segment's blocks and its use",
          "[large-crash][full][full-death]")
{
   die_at_the_limit("block:space_reserved", 6, at_size);
   die_at_the_limit("provider:growing", 4, at_size);
   die_at_the_limit("provider:file_grown", 5, at_size);
}
// A reservation the filesystem refuses after it has already made the file longer: the
// process dies before the file is cut back. The next open finds a file that ends inside
// a segment, drops the partial segment and carries on.
TEST_CASE("large engine: death between a refused reservation and the trim that follows it",
          "[large-crash][full][full-death]")
{
   die_at_the_limit("block:reservation_refused", 1, at_partial);
   die_at_the_limit("block:reservation_refused", 7, at_partial);
}
TEST_CASE("large engine: death while segments are added for a value of many segments",
          "[large-crash][full][full-death]")
{
   die_at_the_limit("provider:demand_grown", 1, at_large_value);
   die_at_the_limit("provider:demand_grown", 9, at_large_value);
}
TEST_CASE("large engine: death as a write is refused for want of control blocks",
          "[large-crash][full][full-death]")
{
   die_at_the_limit("cb:zone_growth_refused", 1, at_control_blocks);
   die_at_the_limit("segment:metadata_refused", 1, at_control_blocks);
}



// ── death in the provider's keeping of prepared and spare segments ─────────────────────
// gofractally/psitri#52: the provider prepares one segment per active write session,
// gives prepared segments back to the free ones when sessions close, and keeps a
// reserve of free segments with their storage. The process is killed inside each of
// those, and with writers holding segments. The next open recovers: every
// acknowledged commit is there, the audit is clean (no segment claimed and lost), one
// segment is prepared again, and the store takes writes.
namespace
{
   enum provider_scenario
   {
      sessions_close,    // surplus prepared segments go back to the free ones
      writers_take,      // segments are taken: the reserve is topped up
      writers_holding    // nothing in progress: four writers each hold a segment
   };
   void die_in_the_provider(const std::string& point, uint64_t at, provider_scenario what)
   {
      temporary_directory      dir;
      uint32_t                 committed = 0;
      std::vector<std::string> notes;
      const int64_t            limit = int64_t(4) << 30;
      auto ended = in_reporting_child(committed, notes, [&](auto report) {
         crash::install();
         auto db = database::open(dir.path, psitri::open_mode::create_or_open, full_config(limit));
         auto ws = db->start_write_session();
         std::optional<psitri::storage_full> why;
         uint32_t n = fill(*ws, 0, 0, 20, why, report);
         // three more writers, each on its own root, each holding a segment
         std::vector<decltype(ws)> more;
         for (uint32_t root = 1; root <= 3; ++root)
         {
            more.push_back(db->start_write_session());
            fill(*more.back(), root, 0, 1, why);
         }
         const auto prepared_for_all = std::chrono::steady_clock::now() + std::chrono::seconds(20);
         while (db->health().segments_queued != 4 &&
                std::chrono::steady_clock::now() < prepared_for_all)
            std::this_thread::sleep_for(std::chrono::milliseconds(2));
         check(db->health().segments_queued == 4,
               "four writers hold segments and " + std::to_string(db->health().segments_queued) +
                   " are prepared");
         if (what == writers_holding)
         {
            ::kill(::getpid(), SIGKILL);
            for (;;)
               ::pause();
         }
         crash::arm(point, at);
         if (what == sessions_close)
            more.clear();
         else
            fill(*ws, 0, n, 400, why, report);
         std::this_thread::sleep_for(std::chrono::seconds(5));
         note("not reached");
      });
      INFO("crash point " << point << ", pass " << at);
      REQUIRE(notes.empty());  // "not reached": the marker was never passed
      REQUIRE(ended == "the child died of signal 9");
      REQUIRE(committed >= 20);
      wait_for_store_lock(dir.path);
      const auto reopened = in_child([&] {
         auto db = database::open(dir.path, psitri::open_mode::open_existing, full_config(limit));
         check(db->recovery_performed() == sal::recovery_mode::app_crash,
               "the open after a death ran no recovery");
         check(damaged_in(*db, 0, 0, committed) == 0,
               "acknowledged values are missing or damaged after the death");
         audit_clean(*db, "after a death at " + point);
         // no session writes: one segment is prepared, whatever the dead owner had
         const auto settled = std::chrono::steady_clock::now() + std::chrono::seconds(20);
         while (db->health().segments_queued != 1 && std::chrono::steady_clock::now() < settled)
            std::this_thread::sleep_for(std::chrono::milliseconds(2));
         std::this_thread::sleep_for(std::chrono::milliseconds(50));
         check(db->health().segments_queued == 1,
               std::to_string(db->health().segments_queued) +
                   " segments are prepared after the reopen, with no writer");
         const auto h = db->health();
         check(h.segments_free + h.segments_active + h.segments_read_only + h.segments_pending +
                       h.segments_queued ==
                   h.segment_count,
               "a segment is in no state after the reopen");
         {
            auto           ws  = db->start_write_session();
            const uint32_t end = fill_patiently(*ws, 0, committed + 1, 20, 60);
            check(end == committed + 21, "the recovered store takes no writes");
         }
         db->wait_for_compactor();
         audit_clean(*db, "after writes that followed a death at " + point);
      });
      REQUIRE(reopened == "");
   }
}  // namespace

TEST_CASE("large engine: death as surplus prepared segments are given back",
          "[large-crash][provider]")
{
   die_in_the_provider("provider:surplus_popped", 1, sessions_close);
   die_in_the_provider("provider:surplus_word_free", 2, sessions_close);
   die_in_the_provider("provider:surplus_bit_set", 1, sessions_close);
}
TEST_CASE("large engine: death as the reserve of spare segments is topped up",
          "[large-crash][provider]")
{
   die_in_the_provider("provider:reserve_obtained", 1, writers_take);
   die_in_the_provider("provider:reserve_bit_set", 2, writers_take);
   die_in_the_provider("provider:reserve_kept", 3, writers_take);
}
TEST_CASE("large engine: death with writers holding segments leaves one prepared segment",
          "[large-crash][provider]")
{
   die_in_the_provider("", 0, writers_holding);
}

// ── death after commits whose sync headers lie mid-page ────────────────────────────────
// Under sync none a commit's sync header takes one grain right behind what the commit
// wrote: headers, committed objects and the next transaction's objects share pages
// (they were a page apart, each commit padded to the next page boundary). The process
// is killed after many small commits, with a transaction open that has written and not
// committed. The next open recovers: every acknowledged commit is there, and nothing of
// the open transaction.
TEST_CASE("large engine: death after small commits whose sync headers lie mid-page",
          "[large-crash][sync]")
{
   temporary_directory      dir;
   uint32_t                 committed = 0;
   std::vector<std::string> notes;
   auto small_key   = [](uint32_t i) { return "small-" + std::to_string(1000000 + i); };
   auto small_value = [](uint32_t i) { return std::string(40 + i % 50, char('a' + i % 26)); };
   auto ended = in_reporting_child(committed, notes, [&](auto report) {
      auto cfg = store_config();
      check(cfg.sync_mode == sal::sync_type::none, "the suite's stores do not use sync none");
      auto db = database::open(dir.path, psitri::open_mode::create_or_open, cfg);
      auto ws = db->start_write_session();
      for (uint32_t i = 0; i < 2000; ++i)
      {
         auto tx = ws->start_transaction(0);
         tx.upsert(small_key(i), small_value(i));
         tx.commit();
         report(i + 1);
      }
      // the commits' headers took a grain each, not the rest of a page each
      const auto h = db->health();
      check(h.syncs >= 2000, "fewer syncs than commits");
      check(h.sync_padding_bytes <= h.syncs * 64 + 4 * (uint64_t(32) << 20),
            "the commits' sync headers were padded: " + std::to_string(h.sync_padding_bytes) +
                " bytes for " + std::to_string(h.syncs) + " syncs");
      check(h.sync_padding_bytes < h.syncs * 1024,
            "the commits' sync headers were padded to their pages");
      auto tx = ws->start_transaction(0);
      for (uint32_t i = 0; i < 50; ++i)
         tx.upsert("uncommitted-" + std::to_string(i), std::string(100, 'u'));
      tx.upsert(small_key(7), "overwritten and not committed");
      ::kill(::getpid(), SIGKILL);
      for (;;)
         ::pause();
   });
   REQUIRE(notes.empty());
   REQUIRE(ended == "the child died of signal 9");
   REQUIRE(committed == 2000);
   wait_for_store_lock(dir.path);
   const auto reopened = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::open_existing, store_config());
      check(db->recovery_performed() == sal::recovery_mode::app_crash,
            "the open after a death ran no recovery");
      {
         auto rs = db->start_read_session();
         auto c  = rs->create_cursor(0);
         for (uint32_t i = 0; i < committed; ++i)
         {
            auto v = c.template get<std::string>(small_key(i));
            check(v && *v == small_value(i), "committed key " + small_key(i) + " is missing or changed");
         }
         for (uint32_t i = 0; i < 50; ++i)
            check(!c.template get<std::string>("uncommitted-" + std::to_string(i)),
                  "a key of the transaction that was open at the death is there");
         check(c.count_keys() == committed, "the root holds other keys than the committed ones");
      }
      audit_clean(*db, "after a death that followed small commits");
      // and the store goes on: more small commits, read back
      {
         auto ws = db->start_write_session();
         for (uint32_t i = committed; i < committed + 200; ++i)
         {
            auto tx = ws->start_transaction(0);
            tx.upsert(small_key(i), small_value(i));
            tx.commit();
         }
         auto tx = ws->start_transaction(0);
         for (uint32_t i = 0; i < committed + 200; i += 37)
            check(tx.template get<std::string>(small_key(i)) == small_value(i),
                  "a key does not read back after the reopen");
         tx.abort();
      }
      db->wait_for_compactor();
      audit_clean(*db, "after commits that followed the reopen");
   });
   REQUIRE(reopened == "");
}

// ── death inside the sync header that closes a segment, and across sync types ──────────
// On the allocator itself (the engine cannot be made to stop a segment at a chosen
// byte). A header that ran into a segment's footer zeroed the allocation position in
// it until the sync had finished; a process that died in between left a segment the
// next recovery took for empty and gave away, with everything committed in it.
namespace
{
   struct raw_node : sal::alloc_header
   {
      static constexpr sal::header_type type_id = sal::header_type::start_user_type;
      uint64_t                          magic;
      raw_node(uint32_t size, sal::ptr_address_seq seq, uint64_t m) noexcept
          : sal::alloc_header(size, type_id, seq), magic(m)
      {
         std::memset(reinterpret_cast<char*>(this) + sizeof(raw_node), char(m),
                     size - sizeof(raw_node));
      }
      bool whole() const noexcept
      {
         for (const char *p = reinterpret_cast<const char*>(this) + sizeof(raw_node),
                         *e = reinterpret_cast<const char*>(this) + size();
              p < e; ++p)
            if (*p != char(magic))
               return false;
         return true;
      }
   };
   sal::runtime_config raw_config(sal::sync_type st, bool protect = false)
   {
      sal::runtime_config cfg;
      cfg.write_protect_on_commit              = protect;
      cfg.max_pinned_cache_size_mb             = 0;
      cfg.enable_read_cache                    = false;
      cfg.compact_pinned_unused_threshold_mb   = 255;
      cfg.compact_unpinned_unused_threshold_mb = 255;
      cfg.checksum_on_commit                   = true;
      cfg.sync_mode                            = st;
      return cfg;
   }
   // What roots 0..count-1 of the store hold after recover(): each root's magic (0: no
   // root), and whether every object found is whole.
   std::pair<std::vector<uint64_t>, bool> raw_roots_after_recovery(const fs::path& dir,
                                                                   uint32_t        count)
   {
      sal::allocator                 a(dir, raw_config(sal::sync_type::none), false);
      sal::allocator::recovery_hooks hooks;
      hooks.restart_threads = false;
      a.set_recovery_hooks(hooks);
      a.register_type_ops<raw_node>();
      a.recover();
      auto                  ses = a.create_session();
      std::vector<uint64_t> magics;
      bool                  whole = true;
      for (uint32_t r = 0; r < count; ++r)
      {
         auto root = ses->get_root<raw_node>(sal::root_object_number(r));
         if (!root)
         {
            magics.push_back(0);
            continue;
         }
         const auto* node = static_cast<const raw_node*>(a.resolve(root.address()).first);
         magics.push_back(node->magic);
         whole = whole && node->whole();
      }
      sal::verify_result checked;
      a.verify_segments(checked);
      whole = whole && checked.segment_checksums.failed == 0;
      return {magics, whole};
   }
}  // namespace

TEST_CASE("large engine: death inside the sync header that closes a segment at its last position",
          "[large-crash][sync][segment-end]")
{
   const uint32_t SEG = uint32_t(sal::segment_size);
   for (const char* point : {"segsync:header_built", "segsync:header_linked",
                             "segsync:read_only_advanced", "segsync:alloc_pos_advanced"})
   {
      temporary_directory      dir;
      uint32_t                 committed = 0;
      std::vector<std::string> notes;
      auto ended = in_reporting_child(committed, notes, [&](auto report) {
         crash::install();
         sal::allocator a(dir.path, raw_config(sal::sync_type::none), false);
         a.register_type_ops<raw_node>();
         a.start_background_threads();
         auto ses = a.create_session();
         // The writer stops 384 bytes before the segment's end; its commit's header
         // takes the grain there and leaves the position 256 before the end, the
         // segment open.
         const auto big = ses->template alloc<raw_node>(SEG - 384, sal::alloc_hint{}, uint64_t(0xB1));
         (void)ses->set_root(sal::root_object_number(0), sal::smart_ptr<raw_node>(ses, big),
                             sal::sync_type::none);
         report(1);
         const auto seg = a.resolve(big).second.segment();
         for (const auto& info : a.dump().segments)
            if (info.segment_num == seg)
               check(info.alloc_pos == int64_t(SEG - 256) && !info.is_finalized,
                     "the segment is not open at its last header position");
         // A commit that writes nothing: its header is the one that closes the segment.
         crash::arm(point, 1);
         (void)ses->set_root(sal::root_object_number(1), sal::smart_ptr<raw_node>(ses, big),
                             sal::sync_type::none);
         note("not reached");
      });
      INFO("crash point " << point);
      REQUIRE(notes.empty());
      REQUIRE(ended == "the child died of signal 9");
      REQUIRE(committed == 1);
      wait_for_store_lock(dir.path);
      const auto reopened = in_child([&] {
         const auto [magics, whole] = raw_roots_after_recovery(dir.path, 2);
         check(magics[0] == 0xB1, "the committed object of the segment is gone after the death");
         check(whole, "an object or a sync header's checksum is damaged after the death");
      });
      REQUIRE(reopened == "");
   }
}

// The flush level and the protection of committed pages change between opens and,
// through set_runtime_config, while the store is open; commits are made with each; the
// process is killed. Every commit that returned is there after the recovery, whatever
// it and its neighbours were: a sync that pads and protects after ones that did not,
// and the reverse (the writer does not fault on its own last page when protection goes
// off: a protected sync ended on a page boundary, and what follows starts a new page).
TEST_CASE("large engine: death after commits of changing sync types", "[large-crash][sync]")
{
   temporary_directory dir;
   constexpr uint32_t  roots = 8;
   uint64_t            expect[roots]{};
   {
      // a first life, closed cleanly: sync none
      const auto first = in_child([&] {
         sal::allocator a(dir.path, raw_config(sal::sync_type::none), false);
         a.register_type_ops<raw_node>();
         a.start_background_threads();
         auto ses = a.create_session();
         for (uint32_t i = 0; i < 40; ++i)
         {
            const auto adr =
                ses->template alloc<raw_node>(uint32_t(128 + 128 * (i % 5)), sal::alloc_hint{}, uint64_t(1 + i));
            (void)ses->set_root(sal::root_object_number(i % roots),
                                sal::smart_ptr<raw_node>(ses, adr), sal::sync_type::none);
         }
      });
      REQUIRE(first == "");
      for (uint32_t i = 0; i < 40; ++i)
         expect[i % roots] = 1 + i;
   }
   uint32_t                 committed = 0;
   std::vector<std::string> notes;
   auto ended = in_reporting_child(committed, notes, [&](auto report) {
      // a second life with a flushing type, then the type changed while open
      sal::allocator a(dir.path, raw_config(sal::sync_type::msync_sync, true), false);
      a.register_type_ops<raw_node>();
      a.start_background_threads();
      auto                 ses     = a.create_session();
      const sal::sync_type types[] = {sal::sync_type::msync_sync, sal::sync_type::none,
                                      sal::sync_type::mprotect,   sal::sync_type::none,
                                      sal::sync_type::none,       sal::sync_type::msync_async};
      for (uint32_t i = 0; i < 240; ++i)
      {
         if (i == 40)
            a.set_runtime_config(raw_config(sal::sync_type::msync_sync, false));
         if (i == 80)
            a.set_runtime_config(raw_config(sal::sync_type::none, false));
         if (i == 120)
            a.set_runtime_config(raw_config(sal::sync_type::none, true));
         if (i == 160)
            a.set_runtime_config(raw_config(sal::sync_type::fsync, false));
         if (i == 200)
            a.set_runtime_config(raw_config(sal::sync_type::msync_sync, true));
         const sal::sync_type st = i < 80 ? sal::sync_type::msync_sync : types[i % 6];
         const auto           adr =
             ses->template alloc<raw_node>(uint32_t(128 + 128 * (i % 7)), sal::alloc_hint{}, uint64_t(100 + i));
         (void)ses->set_root(sal::root_object_number(i % roots),
                             sal::smart_ptr<raw_node>(ses, adr), st);
         report(i + 1);
      }
      // written and not committed
      (void)ses->template alloc<raw_node>(uint32_t(4096), sal::alloc_hint{}, uint64_t(0xDEAD));
      ::kill(::getpid(), SIGKILL);
      for (;;)
         ::pause();
   });
   REQUIRE(notes.empty());
   REQUIRE(ended == "the child died of signal 9");
   REQUIRE(committed == 240);
   for (uint32_t i = 0; i < committed; ++i)
      expect[i % roots] = 100 + i;
   wait_for_store_lock(dir.path);
   const auto reopened = in_child([&] {
      const auto [magics, whole] = raw_roots_after_recovery(dir.path, roots);
      for (uint32_t r = 0; r < roots; ++r)
         check(magics[r] == expect[r], "root " + std::to_string(r) + " holds " +
                                           std::to_string(magics[r]) + ", committed " +
                                           std::to_string(expect[r]));
      check(whole, "an object or a sync header's checksum is damaged after the death");
   });
   REQUIRE(reopened == "");
}

// ── more of the store at its limit ──────────────────────────────────────────────────────
// Several writers at once, each on its own root, fill the store together and are all
// refused; nothing any of them committed is lost, and the reserve is still there: no
// writer's promise or segment took it.
TEST_CASE("large engine: several writers reach the limit together", "[large-crash][full]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::create_or_open, full_config());
      constexpr uint32_t    writers = 4;
      std::atomic<uint32_t> done[writers]{};
      std::string           errors[writers];
      {
         std::vector<std::thread> threads;
         for (uint32_t w = 0; w < writers; ++w)
            threads.emplace_back([&, w] {
               try
               {
                  auto ws = db->start_write_session();
                  std::optional<psitri::storage_full> why;
                  done[w] = fill(*ws, w, 0, 4000, why);
                  if (!why)
                     errors[w] = "was never refused";
                  // refused: removes of its own keys still work, from the reserve
                  for (uint32_t i = 0; i < 4 && i < done[w]; ++i)
                  {
                     auto tx = ws->start_transaction(w);
                     if (tx.remove(big_key(i)) != 0)
                        errors[w] = "a committed key is missing";
                     tx.commit();
                  }
               }
               catch (const std::exception& e)
               {
                  errors[w] = std::string("exception: ") + e.what();
               }
            });
         for (auto& t : threads)
            t.join();
      }
      uint32_t total = 0;
      for (uint32_t w = 0; w < writers; ++w)
      {
         check(errors[w].empty(), "writer " + std::to_string(w) + ": " + errors[w]);
         check(damaged_in(*db, w, 4, done[w]) == 0, "a writer's committed values are damaged");
         total += done[w];
      }
      const auto u = db->usage();
      note(std::to_string(total) + " values from 4 writers, size " +
           std::to_string(u.size_bytes >> 20) + " MiB, " + std::to_string(u.available_segments) +
           " segments available");
      check(u.size_bytes <= uint64_t(ceiling), "the store grew past its limit");
      check(total > 150, "four writers together committed only " + std::to_string(total));
      audit_clean(*db, "after four writers were refused");
   });
   REQUIRE(failure == "");
}

// The reserve is for removes. A segment a remove opened out of it is not one ordinary
// writes may go on into: however a caller alternates removes and writes, the ordinary
// writes it gets in are those the removes made room for.
namespace
{
   // Segments the session has opened so far.
   template <class Session>
   uint64_t ws_segments(Session& ws)
   {
      return ws.allocator_session_for_testing().seg_alloc_count();
   }
}  // namespace
TEST_CASE("large engine: ordinary writes do not go into a segment taken from the reserve",
          "[large-crash][full]")
{
   temporary_directory dir;
   std::vector<std::string> notes;
   uint32_t                 unused = 0;
   const auto failure = in_reporting_child(unused, notes, [&](auto) {
      auto db = database::open(dir.path, psitri::open_mode::create_or_open, full_config());
      // nothing is compacted: what is refused stays refused unless the reserve is used
      db->underlying_allocator().stop_compactor_thread();
      std::optional<psitri::storage_full> why;
      auto     ws = db->start_write_session();
      // keys to remove later: enough that copying their pages needs more than a segment's tail
      uint32_t small = 6000;
      {
         auto tx = ws->start_transaction(2);
         for (uint32_t i = 0; i < small; ++i)
            tx.upsert(key_of(i), std::string(300, 's'));
         tx.commit();
      }
      uint32_t n = fill(*ws, 0, 0, 4000, why);
      check(why.has_value(), "the store did not fill");
      // small keys until those are refused too: the session's segment has no room left
      for (;; ++small)
      {
         auto tx = ws->start_transaction(2);
         try
         {
            tx.upsert(key_of(small), std::string(3000, 's'));
         }
         catch (const psitri::storage_full&)
         {
            tx.abort();
            break;
         }
         tx.commit();
         check(small < 100000, "small keys never filled the session's segment");
      }
      check(small > 0 || n > 300, "nothing to remove");
      const auto before = db->usage();
      // remove, then write, again and again. The removes copy paths; when the session's
      // segment has no room for the next copy, the remove opens a segment of the reserve.
      uint32_t got_in = 0, removes = 0, opened = 0;
      for (uint32_t round = 0; round < small + n; ++round)
      {
         const uint64_t segments_before = ws_segments(*ws);
         bool           reserve_used_up = false;
         {
            auto tx = ws->start_transaction(round < small ? 2 : 0);
            try
            {
               (void)tx.remove(round < small ? key_of(round) : big_key(round - small));
               tx.commit();
               ++removes;
            }
            catch (const psitri::storage_full&)
            {
               tx.abort();
               reserve_used_up = true;  // (nothing is compacted here: the removes' two are gone)
            }
         }
         if (reserve_used_up)
            break;
         opened += uint32_t(ws_segments(*ws) - segments_before);
         std::optional<psitri::storage_full> refused;
         got_in += fill(*ws, 1, got_in, 1, refused) - got_in;
      }
      const auto after = db->usage();
      note(std::to_string(removes) + " removes, each followed by a write of 1 MiB: the removes "
           "opened " + std::to_string(opened) + " segments of the reserve, " +
           std::to_string(got_in) + " writes got in; segments available " +
           std::to_string(before.available_segments) + " -> " +
           std::to_string(after.available_segments));
      check(opened >= 1, "no remove had to open a segment: the case was not exercised");
      check(got_in == 0, std::to_string(got_in) +
                             " MiB of ordinary writes went into the removes' reserve");
      check(after.available_segments >= int64_t(sal::allocator::compactor_reserve_segments),
            "the compactor's segments were taken");
   });
   for (auto& n : notes)
      std::printf("reserve and ordinary writes: %s\n", n.c_str());
   REQUIRE(failure == "");
}

// The calls other than upsert and remove that write: each is refused before it has
// changed anything, and what the caller passed in is still the caller's.
TEST_CASE("large engine: upsert_subtree, create_subtree and remove_range_counted at the limit",
          "[large-crash][full]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto  db    = database::open(dir.path, psitri::open_mode::create_or_open,
                                   full_config(int64_t(4) << 30));
      auto& alloc = db->underlying_allocator();
      auto  ws    = db->start_write_session();
      // a root with keys, and a tree to attach, built while there is room
      {
         auto tx = ws->start_transaction(3);
         for (uint32_t i = 0; i < 3000; ++i)
            tx.upsert(key_of(i), std::string(100, char('a' + i % 26)));
         auto& sub = tx.create_subtree("sub/kept");
         sub.upsert("inside", "value");
         tx.commit();
      }
      auto detached = ws->get_root(3).get_subtree("sub/kept");
      check(bool(detached), "the subtree to attach is not there");
      const auto objects = [&] {
         db->wait_for_compactor();
         return db->engine_for_testing().object_count();
      };
      const auto before = objects();
      uint64_t   keys   = 0;
      const auto content = [&] {
         auto rs = db->start_read_session();
         auto c  = rs->create_cursor(3);
         return content_hash(c, keys);
      };
      const auto hash = content();
      // no control block to be had and no zone: every write is refused at its start
      alloc.testing_fail_zone_growth(1u << 30, ENOSPC);
      alloc.testing_withhold_control_blocks(uint64_t(1) << 40);
      ws->allocator_session_for_testing().testing_forget_admission();
      auto refused = [&](const char* what, auto&& write) {
         auto tx   = ws->start_transaction(3);
         bool full = false;
         try
         {
            write(tx);
         }
         catch (const psitri::storage_full& e)
         {
            full = true;
            check(e.which == psitri::storage_full::bound::disk_space && e.os_error == ENOSPC,
                  std::string(what) + ": the refusal does not carry the zone's error");
         }
         check(full, std::string(what) + " was not refused");
         uint64_t   n = 0;
         auto       c = tx.snapshot_cursor();
         check(content_hash(c, n) == hash, std::string(what) + " changed the transaction's tree");
         tx.abort();
      };
      refused("upsert", [](auto& tx) { tx.upsert("new", "value"); });
      refused("remove", [](auto& tx) { (void)tx.remove(key_of(1)); });
      refused("remove_range_counted",
              [](auto& tx) { (void)tx.remove_range_counted("", psitri::above_every_key); });
      {
         // create_subtree(key) on a transaction only opens a handle (nothing is stored
         // until commit writes it back), so it is not refused; the commit is.
         auto tx = ws->start_transaction(3);
         (void)tx.create_subtree("sub/new");
         bool full = false;
         try
         {
            tx.commit();
         }
         catch (const psitri::storage_full&)
         {
            full = true;
         }
         check(full, "a commit that had to write a new subtree back was not refused");
      }
      refused("upsert_subtree", [&](auto& tx) { tx.upsert_subtree("sub/again", detached); });
      {
         // the subtree handed over by value (moved): refused, it is still the caller's
         auto mine = detached;
         auto tx   = ws->start_transaction(3);
         bool full = false;
         try
         {
            tx.upsert_subtree("sub/moved", std::move(mine));
         }
         catch (const psitri::storage_full&)
         {
            full = true;
         }
         check(full, "upsert_subtree of a moved tree was not refused");
         check(bool(mine), "the refused upsert_subtree took the caller's tree");
         tx.abort();
         auto v = mine.template get<std::string>("inside");
         check(v && *v == "value", "the caller's tree is not what it was");
      }
      {
         // commit with a subtree handle open writes the handle back: that is a write
         alloc.testing_withhold_control_blocks(0);
         ws->allocator_session_for_testing().testing_forget_admission();
         auto  tx  = ws->start_transaction(3);
         auto& sub = tx.open_subtree("sub/kept");
         sub.upsert("more", "value");
         alloc.testing_withhold_control_blocks(uint64_t(1) << 40);
         ws->allocator_session_for_testing().testing_forget_admission();
         bool full = false;
         try
         {
            tx.commit();
         }
         catch (const psitri::storage_full&)
         {
            full = true;
         }
         check(full, "a commit that had to write a subtree back was not refused");
      }
      check(content() == hash, "a refused write changed the committed root");
      check(objects() == before, "refused writes left " + std::to_string(objects() - before) +
                                     " objects behind");
      // room again: the same calls work
      alloc.testing_withhold_control_blocks(0);
      ws->allocator_session_for_testing().testing_forget_admission();
      alloc.testing_fail_zone_growth(0, 0);
      {
         auto tx = ws->start_transaction(3);
         tx.upsert_subtree("sub/again", detached);
         (void)tx.create_subtree("sub/new");
         check(tx.remove_range_counted("k/", "k0") > 0, "the range removed nothing");
         tx.commit();
      }
      detached = {};
      ws.reset();
      audit_clean(*db, "after refused subtree and range writes");
   });
   REQUIRE(failure == "");
}

// A zone of control blocks that cannot be added is no reason to refuse a write while the
// zones there are have room: the allocator goes on with them. (Before, every allocation
// made once the first zone was half used tried to add a zone and failed with it.)
TEST_CASE("large engine: a control-block zone the disk has no room for does not stop writes "
          "while slots are free",
          "[large-crash][full]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto  db    = database::open(dir.path, psitri::open_mode::create_or_open,
                                   full_config(int64_t(4) << 30));
      auto& alloc = db->underlying_allocator();
      auto  ws    = db->start_write_session();
      alloc.testing_fail_zone_growth(1u << 30, ENOSPC);
      // free slots just above what a write is assumed to need: admitted
      const uint64_t zone = sal::detail::ptrs_per_zone;
      std::optional<psitri::storage_full> why;
      alloc.testing_withhold_control_blocks(zone - 4 * sal::allocator::metadata_slots_per_write);
      ws->allocator_session_for_testing().testing_forget_admission();
      check(fill(*ws, 0, 0, 20, why) == 20 && !why, "refused with control blocks free");
      // and below it, with no zone to be had: refused before the write starts
      alloc.testing_withhold_control_blocks(zone - 100);
      ws->allocator_session_for_testing().testing_forget_admission();
      check(fill(*ws, 0, 20, 1, why) == 20 && why, "admitted without control blocks");
      check(why->which == psitri::storage_full::bound::disk_space && why->os_error == ENOSPC,
            "the refusal does not carry the zone's error");
      // a zone can be added again: the write is admitted, and the file grew for it
      alloc.testing_fail_zone_growth(0, 0);
      check(fill(*ws, 0, 20, 20, why) == 40 && !why, "refused although a zone could be added");
      alloc.testing_withhold_control_blocks(0);
      ws->allocator_session_for_testing().testing_forget_admission();
      check(damaged_in(*db, 0, 0, 40) == 0, "values are damaged");
      ws.reset();
      audit_clean(*db, "after a refused zone");
   });
   REQUIRE(failure == "");
}

// "The store is full" is one thing; "the file could not be extended" for any other reason
// is another, and must not be reported as the first: a node stops and waits for space on
// storage_full, and must not do that for an I/O error.
TEST_CASE("large engine: an I/O error while growing is not storage_full", "[large-crash][full]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto  db    = database::open(dir.path, psitri::open_mode::create_or_open,
                                   full_config(int64_t(4) << 30));
      auto& alloc = db->underlying_allocator();
      auto  ws    = db->start_write_session();
      std::optional<psitri::storage_full> why;
      uint32_t n = fill(*ws, 0, 0, 20, why);
      alloc.testing_fail_reservations(1u << 30, EIO);
      int  code = 0;
      bool full = false;
      try
      {
         n = fill(*ws, 0, n, 4000, why);
         full = why.has_value();
      }
      catch (const std::system_error& e)
      {
         code = e.code().value();
      }
      check(!full, "an I/O error was reported as storage_full");
      check(code == EIO, "the writer was not given the I/O error (got " + std::to_string(code) + ")");
      check(damaged_in(*db, 0, 0, 20) == 0, "committed values are missing or damaged");
      // the error gone, the store grows again
      alloc.testing_fail_reservations(0, 0);
      const uint32_t first = [&] {
         auto rs = db->start_read_session();
         auto c  = rs->create_cursor(0);
         uint32_t i = 20;
         while (c.template get<std::string>(big_key(i)))
            ++i;
         return i;
      }();
      const uint32_t end = fill_patiently(*ws, 0, first, 100, 60);
      check(end == first + 100, "growth did not resume after the I/O error");
      ws.reset();
      audit_clean(*db, "after an I/O error while growing");
   });
   REQUIRE(failure == "");
}

// The limits are in force from the open (they are part of the config) and can be changed
// at any time after it, also before anything has been written or any session exists.
TEST_CASE("large engine: storage limits from the config and set before the first session",
          "[large-crash][full]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto cfg                = full_config(int64_t(256) << 20);
      cfg.min_free_disk_space = int64_t(7) << 20;
      auto db = database::open(dir.path, psitri::open_mode::create_or_open, cfg);
      auto u  = db->usage();
      check(u.max_database_size == uint64_t(256) << 20 && u.min_free_disk_space == uint64_t(7) << 20,
            "the limits of the config are not in force after open");
      check(u.size_bytes <= u.max_database_size, "the open grew the store past its limit");
      db->set_storage_limits(int64_t(384) << 20, int64_t(9) << 20);  // no session yet
      u = db->usage();
      check(u.max_database_size == uint64_t(384) << 20 && u.min_free_disk_space == uint64_t(9) << 20,
            "set_storage_limits before the first session did not take");
      std::optional<psitri::storage_full> why;
      auto           ws = db->start_write_session();
      const uint32_t n  = fill(*ws, 0, 0, 4000, why);
      check(why && why->limit_bytes == uint64_t(384) << 20,
            "the store was not refused at the limit set before its first session");
      check(db->usage().size_bytes <= uint64_t(384) << 20, "the store grew past the limit");
      // lowered while writers exist and raised again, from another thread
      std::thread other([&] { db->set_storage_limits(int64_t(512) << 20, int64_t(9) << 20); });
      other.join();
      const uint32_t end = fill_patiently(*ws, 0, n, 60, 60);
      check(end == n + 60, "raising the limit from another thread did not let the store grow");
      // beyond the address space reserved at open the limit is bounded by it
      const auto space = db->usage().address_space_bytes;
      check(space >= uint64_t(1) << 30, "less than four times the limit was reserved");
      ws.reset();
      audit_clean(*db, "after the limits were changed");
   });
   REQUIRE(failure == "");
}

// A full store closed and opened again, many times: the file never passes
// max_database_size. (The reserve used to be allowed on top of whatever size the file had
// when it was opened, so every restart could add four segments.)
TEST_CASE("large engine: a full store restarted in a loop does not grow past its limit",
          "[large-crash][full]")
{
   temporary_directory dir;
   uint32_t            n = 0;
   for (int cycle = 0; cycle < 6; ++cycle)
   {
      wait_for_store_lock(dir.path);
      std::vector<std::string> notes;
      uint32_t                 reported = 0;
      const auto failure = in_reporting_child(reported, notes, [&](auto report) {
         auto db = database::open(dir.path, psitri::open_mode::create_or_open, full_config());
         check(db->usage().size_bytes <= uint64_t(ceiling), "opened past its limit");
         check(damaged_in(*db, 0, 0, n) == 0, "committed values are missing or damaged");
         auto ws = db->start_write_session();
         std::optional<psitri::storage_full> why;
         uint32_t next = fill(*ws, 0, n, 4000, why);
         check(why.has_value(), "the store did not fill");
         // use the reserve: removes, each followed by a write that is refused
         for (uint32_t i = 0; i < 8; ++i)
         {
            auto tx = ws->start_transaction(0);
            try
            {
               tx.upsert("r/" + std::to_string(cycle) + "/" + std::to_string(i), "x");
               tx.commit();
            }
            catch (const psitri::storage_full&)
            {
               tx.abort();
            }
            fill(*ws, 0, next, 1, why);
         }
         check(db->usage().size_bytes <= uint64_t(ceiling),
               "the store is " + std::to_string(db->usage().size_bytes >> 20) + " MiB");
         report(next);
      });
      REQUIRE(failure == "");
      REQUIRE(reported >= n);
      n = reported;
      INFO("cycle " << cycle);
      REQUIRE(fs::file_size(dir.path / "segs") <= uint64_t(ceiling));
   }
}

// What a store looks like to this build when another layout of the mapped `header` file
// wrote it: refused at open, with an exception of its own type that says so, and nothing
// in the store read as data or changed. (Before the header carried a stamp, such a store
// opened, and its free-segment map and queues were read from the wrong bytes.)
namespace
{
   std::string open_refusal(const fs::path& dir, psitri::open_mode mode)
   {
      try
      {
         auto db = database::open(dir, mode, store_config());
      }
      catch (const psitri::incompatible_store& e)
      {
         return std::string("incompatible: ") + e.what();
      }
      catch (const std::exception& e)
      {
         return std::string("other exception: ") + e.what();
      }
      return "opened";
   }
   std::string file_bytes(const fs::path& file)
   {
      std::string out(fs::file_size(file), '\0');
      const int   fd = ::open(file.c_str(), O_RDONLY);
      if (fd < 0 || ::read(fd, out.data(), out.size()) != ssize_t(out.size()))
         throw std::runtime_error("cannot read " + file.string());
      ::close(fd);
      return out;
   }
}  // namespace

TEST_CASE("large engine: a header of another layout is refused, not read",
          "[large-crash][format]")
{
   temporary_directory dir;
   auto failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::create_only, store_config());
      auto ws = db->start_write_session();
      auto tx = ws->start_transaction(0);
      fill(tx, 0, 1, 500);
      tx.commit();
   });
   REQUIRE(failure == "");
   const auto header = dir.path / "header";
   const auto good   = file_bytes(header);
   // The layout this branch's first commits had, and the one of main before them: the same
   // struct without the stamp, that is, everything 16 bytes earlier.
   {
      const int fd = ::open(header.c_str(), O_WRONLY);
      REQUIRE(fd >= 0);
      REQUIRE(::pwrite(fd, good.data() + 16, good.size() - 16, 0) == ssize_t(good.size() - 16));
      ::close(fd);
   }
   const auto shifted = file_bytes(header);
   const auto segs    = file_bytes(dir.path / "roots");
   for (auto mode : {psitri::open_mode::open_existing, psitri::open_mode::create_or_open,
                     psitri::open_mode::read_only})
   {
      const auto said = in_child([&] {
         const auto r = open_refusal(dir.path, mode);
         check(r.starts_with("incompatible: "), r);
         check(r.find("must be recreated") != std::string::npos, "the message does not say what to do: " + r);
      });
      REQUIRE(said == "");
   }
   REQUIRE(file_bytes(header) == shifted);             // nothing was "rebuilt"
   REQUIRE(file_bytes(dir.path / "roots") == segs);
   // a stamp for a struct of another size
   {
      std::string other = good;
      uint64_t    layout;
      std::memcpy(&layout, other.data() + 8, 8);
      layout += 8;
      std::memcpy(other.data() + 8, &layout, 8);
      const int fd = ::open(header.c_str(), O_WRONLY);
      REQUIRE(fd >= 0);
      REQUIRE(::pwrite(fd, other.data(), other.size(), 0) == ssize_t(other.size()));
      ::close(fd);
      const auto said = in_child([&] {
         const auto r = open_refusal(dir.path, psitri::open_mode::open_existing);
         check(r.starts_with("incompatible: "), r);
      });
      REQUIRE(said == "");
   }
   // the right header back: it opens, with what was committed
   {
      const int fd = ::open(header.c_str(), O_WRONLY);
      REQUIRE(fd >= 0);
      REQUIRE(::pwrite(fd, good.data(), good.size(), 0) == ssize_t(good.size()));
      ::close(fd);
      const auto said = in_child([&] {
         auto db = database::open(dir.path, psitri::open_mode::open_existing, store_config());
         const auto a = audit(*db, true);
         check(a.error.empty(), "audit: " + a.error);
      });
      REQUIRE(said == "");
   }
   // a store still to be created: no header, or an empty one, or one a creation left
   // unstamped
   for (int kind = 0; kind < 3; ++kind)
   {
      temporary_directory fresh;
      if (kind == 1)
         ::close(::open((fresh.path / "header").c_str(), O_CREAT | O_WRONLY, 0644));
      if (kind == 2)
      {
         const int fd = ::open((fresh.path / "header").c_str(), O_CREAT | O_WRONLY, 0644);
         REQUIRE(::ftruncate(fd, off_t(good.size())) == 0);
         ::close(fd);
      }
      const auto said = in_child([&] {
         auto db = database::open(fresh.path, psitri::open_mode::create_or_open, store_config());
         auto ws = db->start_write_session();
         auto tx = ws->start_transaction(0);
         tx.upsert("k", "v");
         tx.commit();
      });
      INFO("kind " << kind);
      REQUIRE(said == "");
   }
}

#ifdef LGE_OLD_STORE_WRITER
// The same with a real store: written and cleanly closed by a build of main at 9337d4c
// (tests/api/old_store_writer.cpp compiled against that commit's sources by CMake).
TEST_CASE("large engine: a store written by main at 9337d4c is refused at open",
          "[large-crash][format]")
{
   temporary_directory dir;
   const std::string   command =
       std::string("\"") + LGE_OLD_STORE_WRITER + "\" \"" + dir.path.string() + "\" > /dev/null 2>&1";
   REQUIRE(std::system(command.c_str()) == 0);
   REQUIRE(fs::exists(dir.path / "header"));
   const auto header = file_bytes(dir.path / "header");
   const auto roots  = file_bytes(dir.path / "roots");
   const auto size   = fs::file_size(dir.path / "segs");
   for (auto mode : {psitri::open_mode::open_existing, psitri::open_mode::create_or_open,
                     psitri::open_mode::read_only})
   {
      const auto said = in_child([&] {
         const auto r = open_refusal(dir.path, mode);
         check(r.starts_with("incompatible: "), r);
      });
      REQUIRE(said == "");
   }
   REQUIRE(file_bytes(dir.path / "header") == header);
   REQUIRE(file_bytes(dir.path / "roots") == roots);
   REQUIRE(fs::file_size(dir.path / "segs") == size);
}
#endif


// ── a write refused at any of its allocations ───────────────────────────────────────────
// A writer is told before a write starts whether the store has room for it (the tests
// above), so that no write is refused once it has begun. This is the other half: what a
// write leaves if it is refused all the same, at ANY allocation inside it. A hook in the
// allocator (test builds only, like the crash points) throws storage_full at the n-th
// allocation of one call; for every write of a workload of page splits, long keys, values
// in external records and in chunks across segments, trees built on the side and attached,
// removes (pages that empty, routers that drain) and range removes, n is swept from the
// first allocation until the call gets through. After each throw:
//  - the transaction's own view is exactly what it was before the call;
//  - the store holds exactly the objects it held before the call;
//  - the transaction knows that a write was refused inside it and refuses to commit
//    (must_abort; a commit attempted all the same throws and publishes nothing): the
//    engine does not rely on the first two for what it lets a caller publish;
//  - the transaction is aborted, its writes are made again and the call is repeated.
// At intervals and at the end every reference count is audited. Commits that write
// subtree handles back are swept the same way: refused, they publish nothing.
// The default layout (pages under a radix) is what is swept; the engine's other layouts
// (radix-only, buckets) are reached only through engine_for_testing() and are not.
// The longest a [fault] child may run. The ctest TIMEOUT of this binary
// (tests/CMakeLists.txt) is above the sum over the [fault] cases.
constexpr int fault_child_seconds = 600;
namespace fault
{
   thread_local int64_t  countdown = -1;  // < 0: not armed (other threads never are)
   thread_local uint64_t fired     = 0;
   thread_local const char* trace  = nullptr;  // LGE_FAULT_TRACE=1: say each attempt
   // What the hook throws: a full store, or one of the errors that are not one and can
   // leave an allocation all the same (alternating).
   enum class throws { storage_full, other_errors };
   thread_local throws what = throws::storage_full;
   void hook()
   {
      if (countdown < 0)
         return;
      if (countdown-- == 0)
      {
         countdown = -1;
         ++fired;
         if (env_u64("LGE_FAULT_TRACE", 0) >= 3)
         {
            void* frames[24];
            ::backtrace_symbols_fd(frames, ::backtrace(frames, 24), 2);
         }
         if (what == throws::storage_full)
            throw psitri::storage_full("injected: no room for this allocation",
                                       psitri::storage_full::bound::disk_space);
         if (fired % 2)
            throw std::bad_alloc();
         throw std::system_error(EIO, std::generic_category(), "injected: the file could not be extended");
      }
   }
   // `in_place`: the engine is not told that allocations can fail (it changes nodes in
   // place where it does without the hook), and what is thrown is not a full store.
   struct installed
   {
      explicit installed(bool in_place = false)
      {
         what = in_place ? throws::other_errors : throws::storage_full;
         sal::testing::alloc_fault_keeps_in_place.store(in_place);
         sal::testing::alloc_fault_hook.store(&hook);
      }
      ~installed()
      {
         sal::testing::alloc_fault_hook.store(nullptr);
         sal::testing::alloc_fault_keeps_in_place.store(false);
      }
   };
   // Run `write` with a throw at its n-th allocation, for n = 0, 1, 2... until it gets
   // through. `unchanged` is called after each throw. Returns how many throws it took.
   template <class Write, class Unchanged>
   uint64_t sweep(Write&& write, Unchanged&& unchanged, uint64_t most = 100000)
   {
      for (uint64_t n = 0;; ++n)
      {
         check(n < most, "a write did not get through after " + std::to_string(most) + " throws");
         countdown = int64_t(n);
         if (trace)
            std::fprintf(stderr, "sweep: %s, throw at allocation %llu\n", trace,
                         (unsigned long long)n);
         const uint64_t fired_before = fired;
         try
         {
            write();
            countdown = -1;
            return n;
         }
         catch (const psitri::storage_full&)
         {
            countdown = -1;
            check(what == throws::storage_full && fired == fired_before + 1,
                  "storage_full that the test did not throw");
            unchanged(n);
         }
         catch (const std::bad_alloc&)
         {
            countdown = -1;
            check(what == throws::other_errors && fired == fired_before + 1,
                  "std::bad_alloc that the test did not throw");
            unchanged(n);
         }
         catch (const std::system_error& e)
         {
            countdown = -1;
            check(what == throws::other_errors && fired == fired_before + 1,
                  std::string("a system error that the test did not throw: ") + e.what());
            unchanged(n);
         }
      }
   }
}  // namespace fault

namespace
{
   template <class Cursor>
   submap scan_subtree_of(Cursor& c)
   {
      submap out;
      for (bool ok = c.seek_begin(); ok; ok = c.next())
      {
         auto v = c.template value<std::string>();
         if (!v)
            throw std::runtime_error("a key without a readable value");
         out.emplace(std::string(c.key()), std::move(*v));
      }
      return out;
   }
   // With `no_leak` false the audit still requires every reference count to cover the
   // references found (never fewer) and every reachable object to be whole.
   // The audit that allows nothing; when that one objects, the one that allows objects no
   // root reaches (and counts that are too high) but still requires every reference
   // count to cover the references found and every reachable object to be whole. Returns
   // what the strict audit said, empty when it was satisfied.
   std::string audit_any(database& db, const std::string& when)
   {
      auto&      alloc    = db.underlying_allocator();
      const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(30);
      while (alloc.total_pending_releases() != 0 && std::chrono::steady_clock::now() < deadline)
         std::this_thread::sleep_for(std::chrono::milliseconds(1));
      const auto strict = audit(db, true);
      if (strict.error.empty())
         return {};
      const auto a = audit(db, false);
      check(a.error.empty(), "audit " + when + ": " + a.error);
      return strict.error;
   }
   struct sweep_totals
   {
      uint64_t writes = 0, throws = 0, most = 0, audits = 0;
      uint64_t changed = 0;      // refusals after which the transaction's tree was not as before
      uint64_t leaking = 0;      // refusals that left objects allocated
      uint64_t left_behind = 0;  // those objects
      std::string audit_said;    // what the strict audit objected to, if it did
      void     add(uint64_t n)
      {
         ++writes;
         throws += n;
         most = std::max(most, n);
      }
   };
   std::string sweep_value(uint64_t i, size_t size)
   {
      std::string v(size, char('a' + i % 26));
      for (size_t at = 0; at + 8 <= size; at += 61)
      {
         const uint64_t w = mix(i, at);
         std::memcpy(v.data() + at, &w, 8);
      }
      return v;
   }
   // key_of's keys (short ones in every fan-out, long ones with long shared prefixes),
   // and now and then one as long as a key may be.
   std::string sweep_key(uint64_t i)
   {
      if (i % 41 == 7)
         return "Z/" + std::string(1000 - i % 90, char('k' + i % 5)) + std::to_string(i % 13);
      return key_of(uint32_t(mix(i, 3) % 2500));
   }
   size_t sweep_size(uint64_t i)
   {
      switch (mix(i, 9) % 16)
      {
         case 0:  return 0;
         case 1:  return 3000 + mix(i, 1) % 3000;           // an external record
         case 2:  return 9000 + mix(i, 1) % 60000;          // a large one
         case 3:  return i % 37 == 3 ? (size_t(3) << 20) : 700;  // past the split threshold
         default: return 8 + mix(i, 1) % 300;
      }
   }
   // The whole workload on one root of `db`. `spanning`: also values of more than one
   // segment. `ops_scale`: transactions that many times as long (the nodes a transaction
   // has made itself are the ones it changes in place).
   // `in_place`: the throws are errors that are not a full store, in a write
   // that changes nodes in place (fault::installed(true)). Such a write may leave its
   // transaction's tree changed; what is required is that the transaction knows it,
   // that nothing of it can be published, and that aborting it gives everything back.
   void fault_sweep(database& db, uint32_t root, uint64_t seed, uint32_t transactions,
                    bool spanning, sweep_totals& totals, bool in_place = false,
                    uint32_t ops_scale = 1)
   {
      using transaction = decltype(db.start_write_session()->start_transaction(0));
      model_map model;  // what is committed
      auto      ws = db.start_write_session();
      auto check_committed = [&](const std::string& when) {
         auto rs = db.start_read_session();
         auto c  = rs->create_cursor(root);
         if (auto d = compare_tree(c, model, seed); !d.empty())
            child_fail(when + ": the committed root differs from the model: " + d);
      };
      // Objects allocated in the store once every queued release has been carried out.
      auto settled_objects = [&] {
         auto&      alloc    = db.underlying_allocator();
         const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(30);
         while (alloc.total_pending_releases() != 0 && std::chrono::steady_clock::now() < deadline)
            std::this_thread::yield();
         return alloc.total_allocated_objects();
      };
      struct step
      {
         const char*                       what;
         std::function<void(transaction&)> write;   // the call
         std::function<void(model_map&)>   expect;  // what it does to the model
      };
      uint64_t i = seed << 20;
      for (uint32_t t = 0; t < transactions; ++t)
      {
         // the transaction's writes, decided against the model before any is made
         std::vector<step> steps;
         model_map         planned = model;
         const uint32_t    ops     = (4 + uint32_t(mix(t, seed) % 9)) * ops_scale;
         for (uint32_t op = 0; op < ops; ++op, ++i)
         {
            const uint64_t kind = mix(i, 77) % 20;
            if (kind < 11 || planned.size() < 30)
            {
               const auto key  = sweep_key(i);
               size_t     size = sweep_size(i);
               // One value of three segments. (Each refused attempt at it leaves the
               // segments it had filled to the session until its next commit: one such
               // value is swept, in a store with room for all its attempts.)
               if (spanning && t == 5 && op == 0)
                  size = (size_t(70) << 20) + i % 1000;
               const auto value = std::make_shared<std::string>(sweep_value(i, size));
               steps.push_back({"upsert", [key, value](transaction& tx) { tx.upsert(key, *value); },
                                [key, value](model_map& m) { m[key] = entry{value, nullptr}; }});
            }
            else if (kind < 15)
            {
               // remove a key that is there (now and then one that is not)
               auto        it  = planned.lower_bound(sweep_key(i));
               std::string key = it == planned.end() || i % 17 == 0 ? sweep_key(i) + "!" : it->first;
               const bool  there = planned.count(key) != 0;
               steps.push_back({"remove",
                                [key, there](transaction& tx) {
                                   check((tx.remove(key) == 0) == there, "remove said the wrong thing");
                                },
                                [key](model_map& m) { m.erase(key); }});
            }
            else if (kind < 17)
            {
               // a range of a few dozen keys
               auto lo = planned.lower_bound(sweep_key(i));
               auto hi = lo;
               for (uint32_t k = 0; k < 5 + i % 60 && hi != planned.end(); ++k)
                  ++hi;
               const std::string from = lo == planned.end() ? std::string("~") : lo->first;
               const std::string to =
                   hi == planned.end() ? std::string(psitri::above_every_key) : hi->first;
               const uint64_t count = uint64_t(std::distance(lo, hi));
               steps.push_back({"remove_range_counted",
                                [from, to, count](transaction& tx) {
                                   const auto removed = tx.remove_range_counted(from, to);
                                   check(removed == count, "the range removed " +
                                             std::to_string(removed) + " keys, the model " +
                                             std::to_string(count));
                                },
                                [from, to](model_map& m) {
                                   m.erase(m.lower_bound(from),
                                           to == psitri::above_every_key ? m.end() : m.lower_bound(to));
                                }});
            }
            else
            {
               // a tree built on the side and attached: the building is part of the write
               auto built = std::make_shared<submap>();
               for (uint32_t k = 0; k < 3 + i % 40; ++k)
                  (*built)[key_of(uint32_t(mix(i, k) % 500))] =
                      sweep_value(i + k, 20 + mix(i, k) % 2500);
               const auto key = "S/" + std::to_string(i % 23);
               steps.push_back({"upsert_subtree",
                                [&ws, built, key](transaction& tx) {
                                   auto wt = ws->start_write_transaction(ws->create_temporary_tree());
                                   for (auto& [k, v] : *built)
                                      wt.upsert(k, v);
                                   auto tree = wt.get_tree();
                                   tx.upsert_subtree(key, tree);
                                   auto c = tree.snapshot_cursor();  // still the caller's
                                   check(scan_subtree_of(c) == *built,
                                         "upsert_subtree changed the caller's tree");
                                },
                                [built, key](model_map& m) { m[key] = entry{nullptr, built}; }});
            }
            steps.back().expect(planned);
         }

         std::optional<transaction> tx;
         const uint64_t at_start = settled_objects();  // with no transaction open
         tx.emplace(ws->start_transaction(root));
         model_map working = model;
         for (size_t at = 0; at < steps.size(); ++at)
         {
            uint64_t objects = settled_objects();
            if (env_u64("LGE_FAULT_TRACE", 0))
               fault::trace = steps[at].what;
            totals.add(fault::sweep([&] { steps[at].write(*tx); }, [&](uint64_t n) {
               const std::string where = std::string(steps[at].what) +
                                         (in_place ? " ended by an error" : " refused") +
                                         " at its allocation " + std::to_string(n) +
                                         " (transaction " + std::to_string(t) + ")";
               // What the write left in the transaction. Either the tree it had (and
               // then nothing may have been left behind), or the engine knows that it
               // cannot vouch for it: the transaction must then refuse to commit.
               bool unchanged;
               {
                  auto c    = tx->snapshot_cursor();
                  unchanged = compare_tree(c, working, seed + n).empty();
               }
               check(tx->must_abort(), where + ": the transaction does not know it must abort");
               if (!unchanged)
                  ++totals.changed;
               // Nothing has been released or made again yet: what the store holds now,
               // against what it held when the write began, is what the write left behind.
               // (A write that changed nodes in place has made nodes that are part of the
               // transaction's tree now; those are counted after the abort instead.)
               if (const uint64_t now = settled_objects(); now != objects && !in_place)
               {
                  if (now < objects)
                     child_fail(where + ": " + std::to_string(objects - now) +
                                " objects were released that the write did not make");
                  totals.left_behind += now - objects;
                  ++totals.leaking;
                  child_fail(where + " left " + std::to_string(now - objects) + " objects behind");
               }
               if (n % 5 == 0 || in_place)
               {
                  // the commit of such a transaction is refused and publishes nothing
                  bool refused = false;
                  try
                  {
                     tx->commit();
                  }
                  catch (const std::exception&)
                  {
                     refused = true;
                  }
                  check(refused, where + ": the transaction committed");
                  check_committed(where + ", after the refused commit");
               }
               // Abort, and make the writes before this one again: the state the refused
               // write started from.
               tx.reset();
               if (in_place)
               {
                  // the abort gave back everything the transaction had made, and the
                  // root is what was committed
                  check_committed(where + ", after the abort");
                  if (const uint64_t now = settled_objects(); now != at_start)
                     child_fail(where + ": after the abort the store holds " + std::to_string(now) +
                                " objects, " + std::to_string(at_start) +
                                " before the transaction");
               }
               if (env_u64("LGE_FAULT_AUDIT_THROWS", 0))
               {
                  // (to find a leak: audit after every refusal, with nothing else alive)
                  ws.reset();
                  if (auto said = audit_any(db, where); !said.empty())
                     child_fail(where + ": " + said);
                  ws = db.start_write_session();
               }
               tx.emplace(ws->start_transaction(root));
               if (in_place)
               {
                  auto c = tx->snapshot_cursor();
                  if (auto d = compare_tree(c, model, seed + n); !d.empty())
                     child_fail(where + ": the next transaction does not start from what is committed: " + d);
               }
               for (size_t before = 0; before < at; ++before)
                  steps[before].write(*tx);
               objects = settled_objects();  // (made again, the same writes need not build the same nodes)
               if (!unchanged && !in_place)
                  child_fail(where + " changed the transaction's tree");
            }));
            steps[at].expect(working);
         }
         {
            auto c = tx->snapshot_cursor();
            if (auto d = compare_tree(c, working, seed); !d.empty())
               child_fail("before commit, transaction " + std::to_string(t) + ": " + d);
         }
         if (t % 7 == 3)
         {
            tx->abort();  // and the next transaction starts from what is committed
            tx.reset();
            check_committed("after an abort");
            continue;
         }
         tx->commit();
         tx.reset();
         model = std::move(working);
         if (t % 16 == 15 || t + 1 == transactions)
            check_committed("after transaction " + std::to_string(t));
         if (t % 60 == 59)
         {
            ws.reset();
            if (auto leaks = audit_any(db, "after transaction " + std::to_string(t)); !leaks.empty())
               totals.audit_said = leaks;
            ++totals.audits;
            ws = db.start_write_session();
         }
      }
      // subtrees opened in a transaction are written back by commit: a commit refused at
      // any allocation of that publishes nothing, and the next one does it all
      for (uint32_t t = 0; t < transactions / 8 + 4; ++t, ++i)
      {
         const auto key   = "S/open/" + std::to_string(t % 5);
         const auto inner = key_of(uint32_t(i % 300));
         const auto value = sweep_value(i, 30 + i % 900);
         totals.add(fault::sweep(
             [&] {
                auto  tx  = ws->start_transaction(root);
                auto& sub = model.count(key) ? tx.open_subtree(key) : tx.create_subtree(key);
                // (the handle's own writes are made first; the commit is what is swept)
                const int64_t armed = fault::countdown;
                fault::countdown    = -1;
                sub.upsert(inner, value);
                tx.upsert("S/open/count", std::to_string(t));
                fault::countdown = armed;
                tx.commit();
             },
             [&](uint64_t n) {
                check_committed("a commit refused at its allocation " + std::to_string(n) +
                                " while it wrote a subtree back");
             }));
         auto sub = std::make_shared<submap>(model.count(key) ? *model[key].sub : submap{});
         (*sub)[inner]         = value;
         model[key]            = entry{nullptr, sub};
         model["S/open/count"] = entry{std::make_shared<std::string>(std::to_string(t)), nullptr};
      }
      check_committed("after the subtree commits");
      ws.reset();
      if (auto leaks = audit_any(db, "at the end of the sweep"); !leaks.empty())
         totals.audit_said = leaks;
      ++totals.audits;
   }
}  // namespace

// What a write announces before it starts (its value and 8 MiB for the path) is a bound on
// what it allocates, also when the page its key belongs to is full and has to be split
// before it takes the key: the value is built once, when the page that takes it is
// known. Large values are stored at keys that are known to split their page (the same
// key with an empty value splits it; that probe is aborted). After each: the page was
// split, one external record was built, the session allocated no more than it announced
// and took no segment it had not been promised. Then the same writes until the store is
// full: every refusal comes before its write has begun.
namespace announce
{
   std::atomic<uint64_t> splits{0}, records{0};
   void point(const char* name)
   {
      if (!std::strcmp(name, "split:right_built") || !std::strcmp(name, "split:edge_built"))
         splits.fetch_add(1, std::memory_order_relaxed);
      else if (!std::strcmp(name, "page:external_built"))
         records.fetch_add(1, std::memory_order_relaxed);
   }
}  // namespace announce

TEST_CASE("large engine: a large value stored into a full page is built once and its write "
          "stays within what it announced",
          "[large-crash][full][announce]")
{
   temporary_directory      dir;
   std::vector<std::string> notes;
   uint32_t                 unused = 0;
   const auto failure = in_reporting_child(unused, notes, [&](auto) {
      sal::testing::crash_hook.store(&announce::point);
      auto  db    = database::open(dir.path, psitri::open_mode::create_only,
                                   full_config(int64_t(1) << 30));
      auto& alloc = db->underlying_allocator();
      auto  ws    = db->start_write_session();
      auto& ses   = ws->allocator_session_for_testing();
      // two families of keys: short ones, and long ones that share 400 bytes (their
      // pages have a long common prefix, and a key of 500 bytes more has a suffix that
      // does not fit a page record: its external record carries the whole key)
      auto key_at = [](uint64_t i, int family) {
         char num[24];
         std::snprintf(num, sizeof(num), "%08llu", (unsigned long long)(mix(i, 5) % 100000000));
         if (family == 0)
            return "f/" + std::string(num);
         return "L/" + std::string(400, 'q') + num;
      };
      {
         auto tx = ws->start_transaction(0);
         for (uint64_t i = 0; i < 3000; ++i)
            tx.upsert(key_at(i, int(i % 2)), std::string(40 + i % 50, char('a' + i % 26)));
         tx.commit();
      }
      uint64_t next = 3000;
      // a key whose page is full: an empty value at it splits the page
      auto key_of_full_page = [&](int family) {
         for (;;)
         {
            const auto     key    = key_at(next++, family);
            auto           tx     = ws->start_transaction(0);
            const uint64_t before = announce::splits.load();
            tx.upsert(key, "");
            if (announce::splits.load() != before)
            {
               tx.abort();
               return key;
            }
            tx.upsert(key, std::string(40 + next % 50, 'x'));
            tx.commit();
         }
      };
      std::map<std::string, std::pair<uint64_t, size_t>> stored;  // key -> (value number, size)
      uint64_t written = 0, most_allocated = 0, most_passes = 0;
      // One large value at a key that splits its page. False when it was refused.
      auto store = [&](size_t size, int family, bool long_suffix) {
         std::string key = key_of_full_page(family);
         if (long_suffix)
            key += std::string(500, 'w');
         const auto     value       = sweep_value(written, size);
         const uint64_t splits      = announce::splits.load();
         const uint64_t records     = announce::records.load();
         const uint64_t overruns    = ses.admission_overruns();
         const uint64_t unannounced = alloc.segments_taken_unannounced();
         auto           tx          = ws->start_transaction(0);
         const std::string what = "a value of " + std::to_string(size >> 20) + " MiB (write " +
                                  std::to_string(written) + ")";
         try
         {
            tx.upsert(key, value);
         }
         catch (const psitri::storage_full&)
         {
            check(!tx.must_abort(), what + " was refused after it had begun");
            check(announce::records.load() == records,
                  what + " was refused after its record had been built");
            check(alloc.segments_taken_unannounced() == unannounced,
                  what + ", refused, took a segment it had not been promised");
            tx.abort();
            return false;
         }
         const uint64_t passes = announce::splits.load() - splits;
         most_passes           = std::max(most_passes, passes);
         check(passes >= 1, what + " did not split its page");
         check(announce::records.load() - records == 1,
               what + " was built " + std::to_string(announce::records.load() - records) +
                   " times (" + std::to_string(passes) + " splits)");
         check(ses.admitted_bytes() == size + (uint64_t(8) << 20),
               what + " announced " + std::to_string(ses.admitted_bytes()) + " bytes");
         check(ses.allocated_bytes() <= ses.admitted_bytes(),
               what + " allocated " + std::to_string(ses.allocated_bytes()) + " bytes and announced " +
                   std::to_string(ses.admitted_bytes()));
         check(ses.admission_overruns() == overruns,
               what + ": an allocation went past what the write had announced");
         check(alloc.segments_taken_unannounced() == unannounced,
               what + " took a segment it had not been promised");
         most_allocated = std::max(most_allocated, ses.allocated_bytes() - size);
         tx.commit();
         stored[key] = {written, size};
         ++written;
         return true;
      };
      const size_t mib = size_t(1) << 20;
      check(store(8 * mib, 0, false), "8 MiB refused");
      check(store(12 * mib + 12345, 0, false), "12 MiB refused");
      check(store(3 * mib + mib / 2, 1, false), "3.5 MiB refused");
      check(store(9 * mib, 1, true), "9 MiB at a long key refused");
      check(store(70 * mib + 777, 0, false), "70 MiB refused");
      check(store(33 * mib, 1, false), "33 MiB refused");
      check(db->usage().refusals_inside_writes == 0, "a write was refused after it had begun");
      // until the store is full: each of these needs four segments
      uint32_t refused = 0;
      for (int i = 0; i < 40 && refused < 3; ++i)
         refused += !store(70 * mib + i, i % 2, false);
      check(refused == 3, "a store of 1 GiB took forty values of 70 MiB");
      const auto u = db->usage();
      check(u.refusals_inside_writes == 0, "a write was refused after it had begun");
      {
         auto rs = db->start_read_session();
         auto c  = rs->create_cursor(0);
         for (auto& [key, v] : stored)
         {
            auto got = c.get<std::string>(key);
            check(got && *got == sweep_value(v.first, v.second), "a stored value is missing or changed");
         }
      }
      note(std::to_string(written) + " large values stored into full pages (at most " +
           std::to_string(most_passes) + " splits for one), at most " +
           std::to_string(most_allocated) + " bytes allocated beside the value; " +
           std::to_string(alloc.segments_taken_unannounced()) +
           " segments taken without a promise in all");
      ws.reset();
      audit_clean(*db, "after large values into full pages");
   }, 600);
   for (auto& n : notes)
      std::printf("announced writes: %s\n", n.c_str());
   REQUIRE(failure == "");
}

// The reserve is kept from every writer, also from one that never says what it will need:
// a session that takes a segment without a promise (a program on the allocator itself; a
// write that outgrew what it announced, if there were one) is given it by the same
// arithmetic as an announced write. Here a session allocates 1 MiB objects with no
// announcement until the store refuses, and the reserve is still there.
TEST_CASE("large engine: a session that announces nothing leaves the reserve alone",
          "[large-crash][full]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto  db    = database::open(dir.path, psitri::open_mode::create_or_open, full_config());
      auto& alloc = db->underlying_allocator();
      auto  ws    = db->start_write_session();
      auto& ses   = ws->allocator_session_for_testing();
      const std::string                              mib(size_t(1) << 20, 'm');
      std::vector<sal::smart_ptr<sal_art_ref::value_chunk>> held;
      bool                                                  refused = false;
      for (int i = 0; i < 4000 && !refused; ++i)
      {
         try
         {
            held.emplace_back(ses.smart_alloc<sal_art_ref::value_chunk>(
                sal::alloc_hint{},
                std::span<const uint8_t>(reinterpret_cast<const uint8_t*>(mib.data()), mib.size())));
         }
         catch (const psitri::storage_full&)
         {
            refused = true;
         }
      }
      check(refused, "4000 MiB fitted into a 512 MiB store");
      check(alloc.segments_taken_unannounced() > 0, "no segment was taken without a promise");
      const auto u = db->usage();
      check(u.available_segments >= int64_t(u.reserve_segments),
            "a session that announced nothing left " + std::to_string(u.available_segments) +
                " of the " + std::to_string(u.reserve_segments) + " segments of the reserve");
      check(held.size() > 300, "only " + std::to_string(held.size()) + " MiB fitted");
      // Given back, the room is the store's again. (The segments a session has filled
      // go to the compactor at its next sync, which a commit makes; nothing was
      // committed here.)
      held.clear();
      ses.sync(sal::sync_type::none);
      check(fill_patiently(*ws, 0, 0, 20, 60) == 20, "the store did not take writes again");
      ws.reset();
      audit_clean(*db, "after unannounced allocations to the limit");
   });
   REQUIRE(failure == "");
}

// A write that was refused before it began says so by leaving its transaction usable;
// one that fails after it began marks it. Which of the two a failure was is decided by
// where the write was when the exception left it, and by nothing an earlier write left
// behind: here a write fails before it begins with an error that is not storage_full (the
// file cannot be extended), and the next write of the same session is refused inside.
TEST_CASE("large engine: a write refused inside is marked whatever an earlier write was "
          "refused with",
          "[large-crash][full]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto  db    = database::open(dir.path, psitri::open_mode::create_or_open,
                                   full_config(int64_t(4) << 30));
      auto& alloc = db->underlying_allocator();
      auto  ws    = db->start_write_session();
      std::optional<psitri::storage_full> why;
      check(fill(*ws, 0, 0, 3, why) == 3 && !why, "the first writes were refused");
      // a value of more segments than exist, and a file that cannot be extended
      alloc.testing_fail_reservations(1u << 30, EIO);
      {
         auto              tx = ws->start_transaction(0);
         const std::string huge(size_t(600) << 20, 'h');
         int               code = 0;
         try
         {
            tx.upsert("huge", huge);
         }
         catch (const std::system_error& e)
         {
            code = e.code().value();
         }
         check(code == EIO, "the write that needed the growth did not get the I/O error");
         check(!tx.must_abort(), "a write that failed before it began marked its transaction");
         tx.abort();
      }
      alloc.testing_fail_reservations(0, 0);
      {
         auto             tx = ws->start_transaction(0);
         fault::installed hook;
         fault::countdown = 0;  // the next allocation: inside the write, after it was admitted
         bool refused     = false;
         try
         {
            tx.upsert("small", "value");
         }
         catch (const psitri::storage_full&)
         {
            refused = true;
         }
         fault::countdown = -1;
         check(refused, "the allocation was not refused");
         check(tx.must_abort(), "a write refused after it had begun did not mark its transaction");
         check(db->usage().refusals_inside_writes == 1,
               "the store counted " + std::to_string(db->usage().refusals_inside_writes) +
                   " refusals inside writes");
         bool committed = true;
         try
         {
            tx.commit();
         }
         catch (const psitri::storage_full&)
         {
            committed = false;
         }
         check(!committed, "the transaction committed");
      }
      g_failed_inside_expected = 1;
      check(fill_patiently(*ws, 0, 3, 5, 60) == 8, "writes did not resume");
      check(damaged_in(*db, 0, 0, 8) == 0, "values are damaged");
      ws.reset();
      audit_clean(*db, "after a refusal inside a write");
   });
   REQUIRE(failure == "");
}

// A frame of a detached editor (write_transaction::sub_transaction()) holds the tree as
// it was, whole: a write refused inside the frame may leave the working tree half
// changed, and aborting the frame gives exactly that tree up. The editor is usable
// again. A write that had failed before the frame was made still condemns the editor.
TEST_CASE("large engine: aborting a detached editor's frame takes a write refused inside it "
          "with it",
          "[large-crash][full][frame]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::create_or_open,
                               full_config(int64_t(4) << 30));
      auto ws = db->start_write_session();
      auto refuse_next = [&](auto&& write)
      {
         fault::installed hook;
         fault::countdown = 0;  // the next allocation: inside the write, after it was admitted
         bool refused     = false;
         try
         {
            write();
         }
         catch (const psitri::storage_full&)
         {
            refused = true;
         }
         fault::countdown = -1;
         return refused;
      };
      {
         auto edit = ws->start_write_transaction(ws->create_temporary_tree());
         for (int i = 0; i < 300; ++i)
            edit.upsert("before/" + std::to_string(i), std::string(40, 'b'));
         {
            auto frame = edit.sub_transaction();
            frame.upsert("in-frame", "given up");
            check(refuse_next([&] { frame.upsert("before/7", std::string(900, 'r')); }),
                  "the allocation was not refused");
            check(edit.must_abort(), "a write refused inside a frame did not mark the editor");
            frame.abort();
         }
         check(!edit.must_abort(), "aborting the frame did not clear the refusal");
         edit.upsert("after", "kept");
         auto built = edit.get_tree();  // throws if the editor were still condemned
         check(built.get("after") == std::optional<std::string>{"kept"}, "the write after is missing");
         check(!built.get("in-frame"), "a write of the aborted frame stayed");
         for (int i = 0; i < 300; ++i)
            check(built.get("before/" + std::to_string(i)) ==
                      std::optional<std::string>{std::string(40, 'b')},
                  "a value from before the frame is damaged");
         auto tx = ws->start_transaction(0);
         tx.upsert_subtree("built", std::move(built));
         tx.commit();
      }
      {
         auto edit = ws->start_write_transaction(ws->create_temporary_tree());
         for (int i = 0; i < 300; ++i)
            edit.upsert("before/" + std::to_string(i), std::string(40, 'b'));
         check(refuse_next([&] { edit.upsert("before/7", std::string(900, 'r')); }),
               "the second allocation was not refused");
         {
            auto frame = edit.sub_transaction();
            frame.upsert("in-frame", "given up");
            frame.abort();
         }
         check(edit.must_abort(), "a frame cleared a refusal from before it was made");
         bool handed = true;
         try
         {
            edit.get_tree();
         }
         catch (const psitri::storage_full&)
         {
            handed = false;
         }
         check(!handed, "a condemned editor handed its tree off");
      }
      g_failed_inside_expected = 2;
      ws.reset();
      audit_clean(*db, "after frames over refused writes");
   });
   REQUIRE(failure == "");
}

TEST_CASE("large engine: a write refused at any of its allocations leaves the transaction as "
          "it was and leaks nothing",
          "[large-crash][fault]")
{
   temporary_directory      dir;
   std::vector<std::string> notes;
   uint32_t                 unused = 0;
   const uint32_t           txns   = uint32_t(env_u64("LGE_FAULT_TXNS", 240));
   const auto failure = in_reporting_child(unused, notes, [&](auto) {
      fault::installed hook;
      // An exception that cannot be delivered (thrown through a function declared not to
      // throw, or out of a destructor) ends the process: say where.
      std::set_terminate([] {
         void* frames[48];
         ::backtrace_symbols_fd(frames, ::backtrace(frames, 48), 2);
         std::abort();
      });
      ::signal(SIGABRT, [](int) {
         void* frames[48];
         ::backtrace_symbols_fd(frames, ::backtrace(frames, 48), 2);
         ::_exit(3);
      });
      auto cfg              = store_config();
      cfg.max_database_size = int64_t(16) << 30;
      auto         db = database::open(dir.path, psitri::open_mode::create_only, cfg);
      sweep_totals totals;
      fault_sweep(*db, 0, env_u64("LGE_CRASH_SEED", 1), txns, true, totals);
      fault_sweep(*db, 1, env_u64("LGE_CRASH_SEED", 1) + 1, txns / 2, false, totals);
      note(std::to_string(totals.writes) + " writes, " + std::to_string(totals.throws) +
           " refused at an allocation (at most " + std::to_string(totals.most) +
           " in one write), " + std::to_string(totals.audits) + " audits; " +
           std::to_string(totals.changed) + " refusals left the transaction's tree changed, " +
           std::to_string(totals.leaking) + " left objects behind (" +
           std::to_string(totals.left_behind) + " objects)" +
           (totals.audit_said.empty() ? std::string("; the strict audit was satisfied")
                                      : "; the strict audit: " + totals.audit_said));
      check(totals.audit_said.empty(), "the audit: " + totals.audit_said);
      g_failed_inside_expected = totals.throws;
      check(db->usage().refusals_inside_writes == totals.throws,
            "the store counted " + std::to_string(db->usage().refusals_inside_writes) +
                " refusals inside writes, the test made " + std::to_string(totals.throws));
   }, fault_child_seconds);
   for (auto& n : notes)
      std::printf("fault sweep: %s\n", n.c_str());
   REQUIRE(failure == "");
}

// The same sweep with errors that are not a full store (std::bad_alloc, an I/O error), in
// writes that are not told an allocation can fail: page splits then change the path in
// place, and an exception between their steps leaves the transaction's tree half changed.
// What must hold then: the transaction knows it (must_abort), its commit is refused, the
// published root is untouched, and the abort gives back every object and leaves the tree
// that was committed.
TEST_CASE("large engine: a write ended by an error that is not a full store, at any of its "
          "allocations, can only be aborted and publishes nothing",
          "[large-crash][fault][fault-in-place]")
{
   temporary_directory      dir;
   std::vector<std::string> notes;
   uint32_t                 unused = 0;
   const uint32_t           txns   = uint32_t(env_u64("LGE_FAULT_TXNS", 240));
   const auto failure = in_reporting_child(unused, notes, [&](auto) {
      fault::installed hook(true);
      std::set_terminate([] {
         void* frames[48];
         ::backtrace_symbols_fd(frames, ::backtrace(frames, 48), 2);
         std::abort();
      });
      auto cfg              = store_config();
      cfg.max_database_size = int64_t(16) << 30;
      auto         db = database::open(dir.path, psitri::open_mode::create_only, cfg);
      sweep_totals totals;
      fault_sweep(*db, 0, env_u64("LGE_CRASH_SEED", 1) + 100, txns, false, totals, true);
      // long transactions: most of what they split is theirs, and is split in place
      const uint64_t changed_short = totals.changed;
      fault_sweep(*db, 1, env_u64("LGE_CRASH_SEED", 1) + 200, txns / 16, false, totals, true, 30);
      check(totals.changed > changed_short,
            "no write was left half done: the sweep did not reach a split in place");
      note(std::to_string(totals.writes) + " writes, " + std::to_string(totals.throws) +
           " ended by an error at an allocation (at most " + std::to_string(totals.most) +
           " in one write), " + std::to_string(totals.audits) + " audits; " +
           std::to_string(totals.changed) + " left the transaction's tree changed" +
           (totals.audit_said.empty() ? std::string("; the strict audit was satisfied")
                                      : "; the strict audit: " + totals.audit_said));
      check(totals.audit_said.empty(), "the audit: " + totals.audit_said);
      g_failed_inside_expected = totals.throws;
      check(db->usage().refusals_inside_writes == totals.throws,
            "the store counted " + std::to_string(db->usage().refusals_inside_writes) +
                " writes failed inside, the test made " + std::to_string(totals.throws));
   }, fault_child_seconds);
   for (auto& n : notes)
      std::printf("fault sweep in place: %s\n", n.c_str());
   REQUIRE(failure == "");
}


// What removes can and cannot do for a full store of some size. Keys are removed one per
// commit in random order. Each remove copies the page that held the key (and the routers
// above it) into the session's segment, taken from the removes' reserve; what it frees is a
// few hundred bytes in a page somewhere else. So the copies fill the reserve long before
// any one segment has much dead space in it, the compactor has nothing worth moving (it
// needs the 64 deadest segments to hold a segment's worth between them), and the removes
// are refused. This is measured here, not asserted to be otherwise: the test requires
// that it ends in an ordinary refusal with everything committed intact, that removing in
// key order (which empties whole pages and segments) or dropping the root still works,
// and prints the numbers the documentation quotes. LGE_FULL_RANDOM_MB sets the store's
// size (default 2048).
TEST_CASE("large engine: random single removes on a full store are refused once the reserve "
          "is used; ordered removes and dropping the root are not",
          "[large-crash][full]")
{
   temporary_directory      dir;
   std::vector<std::string> notes;
   uint32_t                 unused = 0;
   const int64_t            limit  = int64_t(env_u64("LGE_FULL_RANDOM_MB", 2048)) << 20;
   const auto failure = in_reporting_child(unused, notes, [&](auto) {
      auto db = database::open(dir.path, psitri::open_mode::create_or_open, full_config(limit));
      // LGE_FULL_RANDOM_WINDOW: the compactor's window of deadest segments (64). Narrowed,
      // a 2 GiB store behaves as a store that many times larger: 2 of 64 segments is the
      // share 64 are of a 64 GiB store.
      if (const auto window = env_u64("LGE_FULL_RANDOM_WINDOW", 0))
         db->underlying_allocator().testing_set_deadest_window(size_t(window));
      auto key = [](uint32_t i) {
         char k[24];
         std::snprintf(k, sizeof(k), "%08x%07x", uint32_t(mix(i, 5)), i);  // scattered, distinct
         return std::string(k);
      };
      auto     ws = db->start_write_session();
      uint32_t n  = 0;
      for (uint32_t batch = 4096; batch; batch = batch == 4096 ? 1 : 0)
         for (;;)
         {
            auto tx = ws->start_transaction(0);
            try
            {
               for (uint32_t i = 0; i < batch; ++i)
                  tx.upsert(key(n + i), std::string(200, char('a' + (n + i) % 26)));
            }
            catch (const psitri::storage_full&)
            {
               tx.abort();
               break;
            }
            tx.commit();
            n += batch;
         }
      const auto full = db->usage();
      // random order, one per commit, until one is refused
      std::mt19937_64 rng(7);
      std::vector<uint32_t> order(n);
      for (uint32_t i = 0; i < n; ++i)
         order[i] = i;
      std::shuffle(order.begin(), order.end(), rng);
      uint32_t   removed = 0;
      const auto t0      = std::chrono::steady_clock::now();
      std::optional<psitri::storage_full> why;
      for (; removed < n && !why; ++removed)
      {
         auto tx = ws->start_transaction(0);
         try
         {
            check(tx.remove(key(order[removed])) == 0, "a key is missing");
            tx.commit();
         }
         catch (const psitri::storage_full& e)
         {
            why = e;
            tx.abort();
            --removed;
         }
      }
      const double seconds =
          std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
      const auto   after = db->usage();
      note("a " + std::to_string(limit >> 20) + " MiB store filled with " + std::to_string(n) +
           " keys of 200 bytes (" + std::to_string(full.size_bytes >> 20) + " MiB); removed in "
           "random order, one per commit: " + std::to_string(removed) +
           (why ? " removes succeeded, then one was refused" : " (all of them) succeeded") +
           " after " + std::to_string(int(seconds)) + " s; segments available " +
           std::to_string(full.available_segments) + " -> " +
           std::to_string(after.available_segments));
      // whatever was not removed is intact
      {
         auto     rs  = db->start_read_session();
         auto     c   = rs->create_cursor(0);
         uint32_t bad = 0;
         for (uint32_t i = removed + (why ? 1 : 0); i < n; i += 97)
            bad += !c.template get<std::string>(key(order[i]));
         for (uint32_t i = 0; i < removed; i += 97)
            bad += bool(c.template get<std::string>(key(order[i])));
         check(bad == 0, std::to_string(bad) + " keys are wrong after the removes");
      }
      if (why)
      {
         // In key order whole pages go: a range per commit, sized to fit the reserve.
         uint64_t ranged = 0;
         bool     refused_range = false;
         for (uint32_t prefix = 0; prefix < 256 && !refused_range; ++prefix)
         {
            char lo[8], hi[8];
            std::snprintf(lo, sizeof(lo), "%02x", prefix);
            std::snprintf(hi, sizeof(hi), "%02x", prefix + 1);
            auto tx = ws->start_transaction(0);
            try
            {
               ranged += tx.remove_range_counted(lo, prefix == 255 ? std::string("g") : std::string(hi));
               tx.commit();
            }
            catch (const psitri::storage_full&)
            {
               tx.abort();
               refused_range = true;
            }
         }
         note(std::string("then removed in key order, a 256th of the key space per commit: ") +
              std::to_string(ranged) + " keys" +
              (refused_range ? ", until a range was refused" : ", all that was left"));
         // and the way that always works
         {
            auto tx = ws->start_transaction(0);
            tx.primary().set_root({});
            tx.commit();
         }
         std::optional<psitri::storage_full> again;
         const uint32_t back = fill_patiently(*ws, 1, 0, 64, 120);
         check(back == 64, "after the root was dropped the store took only " +
                               std::to_string(back) + " MiB");
      }
      ws.reset();
      audit_clean(*db, "after random removes on a full store");
   }, 900);
   for (auto& n : notes)
      std::printf("random removes: %s\n", n.c_str());
   REQUIRE(failure == "");
}


// "Stop, and start again when there is space": a store that could not grow keeps the
// blocks of the segments it empties, and must find them again at the next open, on a disk
// that is still full. (Where emptied segments are given back to the filesystem, Linux, an
// open used to take every free segment for one without blocks, and then refused to ask
// the full disk for them: writes were refused with gigabytes free inside the file.)
TEST_CASE("large engine: segments a full store kept are usable after a restart on a full disk",
          "[large-crash][full]")
{
   temporary_directory      dir;
   std::vector<std::string> notes;
   uint32_t                 n = 0;
   auto failure = in_reporting_child(n, notes, [&](auto report) {
      auto  db    = database::open(dir.path, psitri::open_mode::create_or_open,
                                   full_config(int64_t(4) << 30));
      auto& alloc = db->underlying_allocator();
      auto  ws    = db->start_write_session();
      std::optional<psitri::storage_full> why;
      uint32_t written = fill(*ws, 0, 0, 400, why);
      check(written == 400 && !why, "an empty store refused a write");
      alloc.testing_set_free_disk_space(0);  // the disk is full from here on
      written = fill(*ws, 0, written, 4000, why);
      check(why && why->which == psitri::storage_full::bound::disk_space, "the disk did not fill");
      // the oldest values go: their segments, at the start of the file, are emptied and kept
      for (uint32_t i = 0; i < 300; ++i)
      {
         auto tx = ws->start_transaction(0);
         check(tx.remove(big_key(i)) == 0, "a committed key cannot be removed");
         tx.commit();
      }
      const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(60);
      while (db->usage().available_segments < 8 && std::chrono::steady_clock::now() < deadline)
         std::this_thread::sleep_for(std::chrono::milliseconds(10));
      check(db->usage().available_segments >= 8, "the compactor returned too few segments");
      report(written);
   });
   REQUIRE(failure == "");
   wait_for_store_lock(dir.path);
   const auto size = fs::file_size(dir.path / "segs");
   failure = in_child([&] {
      auto  db    = database::open(dir.path, psitri::open_mode::open_existing,
                                   full_config(int64_t(4) << 30));
      auto& alloc = db->underlying_allocator();
      alloc.testing_set_free_disk_space(0);  // still full
      const auto u = db->usage();
      note("after the restart: " + std::to_string(u.available_segments) +
           " segments available, size " + std::to_string(u.size_bytes >> 20) + " MiB");
      check(u.available_segments >= 6,
            "the store found only " + std::to_string(u.available_segments) +
                " of the segments it had kept");
      auto ws = db->start_write_session();
      std::optional<psitri::storage_full> why;
      const uint32_t more = fill(*ws, 0, n, 4000, why) - n;
      check(why.has_value(), "the store grew on a full disk");
      check(more >= 30, "only " + std::to_string(more) +
                            " MiB could be written into the segments the store had kept");
      check(db->usage().size_bytes <= size + 4 * uint64_t(sal::segment_size),
            "the file grew on a full disk");
      check(damaged_in(*db, 0, 300, n + more) == 0, "values are damaged");
      ws.reset();
      audit_clean(*db, "after a restart on a full disk");
   });
   REQUIRE(failure == "");
}

// ── branch-set counters at their limit ──────────────────────────────────────────────────
// A version of a dense router shares each of its 16 ranges' branch sets with the versions
// it was cloned from, through one-byte counters. A commit that changes one key gives the
// new version its own set for one range and one more share of the other 15. With more than
// 255 versions alive those counters reach their limit (the code path of psibase#2268), and
// dropping versions in bursts has the release thread returning shares while the writer
// takes them. One root of 20,000 keys, one key changed per commit, 300 versions held.
namespace
{
   constexpr uint32_t narrow_keys = 20000;
   // Every commit changes a key of ONE of the router's 16 ranges (first key byte after "k/"
   // below 16), so the other 15 are shared by every version alive.
   std::string narrow_key(uint64_t j)
   {
      static const std::vector<uint32_t> in_range = [] {
         std::vector<uint32_t> v;
         for (uint32_t i = 0; i < narrow_keys; ++i)
            if (i % 9 != 0 && ((uint32_t(i * 2654435761u) >> 16) >> 8) < 16)
               v.push_back(i);
         return v;
      }();
      return key_of(in_range[mix(j, 1) % in_range.size()]);
   }
   model_map   narrow_model(uint64_t commits)
   {
      model_map m;
      for (uint32_t i = 0; i < narrow_keys; ++i)
         m[key_of(i)] = entry{std::make_shared<std::string>("base"), nullptr};
      for (uint64_t j = 0; j < commits; ++j)
         m[narrow_key(j)] = entry{std::make_shared<std::string>("v" + std::to_string(j)), nullptr};
      m[seq_key] = entry{std::make_shared<std::string>(reinterpret_cast<const char*>(&commits), 8),
                         nullptr};
      return m;
   }
   // One life: verify against `acked` commits (or one more), audit, then `more` commits with
   // versions held. Reports each returned commit through `fd`.
   void narrow_life(const fs::path& dir, uint64_t acked, uint32_t more, const std::string& point,
                    uint64_t at, int fd)
   {
      crash::install();
      crash::counting.store(true);
      if (arms_before_open(point))
         crash::arm(point, at);
      auto db = database::open(dir, psitri::open_mode::create_or_open, store_config());
      uint64_t found;
      {
         auto rs = db->start_read_session();
         auto c  = rs->create_cursor(0);
         found   = stored_u64(c, seq_key);
         if (found == 0 && !c.seek_begin())
         {
            auto ws = db->start_write_session();
            auto tx = ws->start_transaction(0);
            for (auto& [k, e] : narrow_model(0))
               tx.upsert(k, std::string_view(*e.value));
            tx.commit();
            c = rs->create_cursor(0);
         }
         check(found == acked || found == acked + 1,
               "the root is at commit " + std::to_string(found) + ", acknowledged " +
                   std::to_string(acked));
         if (auto d = compare_tree(c, narrow_model(found), found); !d.empty())
            child_fail("at commit " + std::to_string(found) + ": " + d);
      }
      const auto a = audit(*db, true);
      check(a.error.empty(), "audit: " + a.error);
      if (::write(fd, &found, 8) != 8)
         child_fail("cannot report");
      {
         auto ws = db->start_write_session();
         std::deque<decltype(ws->get_root(0))> versions;
         if (!arms_before_open(point))
            crash::arm(point, at);
         for (uint64_t j = found; j < found + more; ++j)
         {
            versions.push_back(ws->get_root(0));
            if (versions.size() > 300)
               versions.erase(versions.begin(), versions.begin() + (j % 97 == 0 ? 200 : 1));
            {
               auto tx = ws->start_transaction(0);
               tx.upsert(narrow_key(j), "v" + std::to_string(j));
               const uint64_t n = j + 1;
               tx.upsert(seq_key, std::string_view(reinterpret_cast<const char*>(&n), 8));
               tx.commit();
            }
            const uint64_t n = j + 1;
            if (::write(fd, &n, 8) != 8)
               child_fail("cannot report");
         }
      }  // the versions go at once: a long release queue for the close to finish
      db.reset();
      for (auto& [name, n] : crash::counts())
         if (name.starts_with("clone:") || name.starts_with("range:") ||
             name.starts_with("router:") || name.starts_with("close:queued") ||
             name.starts_with("recover:unreach") || name.starts_with("recover:free_word"))
            note(name + "=" + std::to_string(n));
   }
}  // namespace

TEST_CASE("large engine: death with more than 255 live versions sharing branch sets",
          "[large-crash][versions]")
{
   temporary_directory dir;
   uint64_t            acked = 0;
   std::map<std::string, uint64_t> passes, died;
   uint64_t            lives = 0, deaths = 0;
   std::mt19937_64     rng(env_u64("LGE_CRASH_SEED", 1) + 5);
   auto life = [&](const std::string& point, uint64_t at) {
      int fds[2];
      REQUIRE(::pipe(fds) == 0);
      std::vector<std::string> notes;
      g_notes            = &notes;
      wait_for_store_lock(dir.path);
      const auto failure = in_child([&] { narrow_life(dir.path, acked, 900, point, at, fds[1]); });
      g_notes            = nullptr;
      ::close(fds[1]);
      for (uint64_t n; ::read(fds[0], &n, 8) == 8;)
         acked = n;
      ::close(fds[0]);
      ++lives;
      for (auto& n : notes)
         if (auto eq = n.find('='); eq != std::string::npos)
            passes[n.substr(0, eq)] = std::max<uint64_t>(
                passes[n.substr(0, eq)], std::strtoull(n.c_str() + eq + 1, nullptr, 10));
      if (failure == "the child died of signal 9")
      {
         ++deaths;
         ++died[point];
         return std::string();
      }
      return failure;
   };
   REQUIRE(life("", 0) == "");
   REQUIRE(life("", 0) == "");
   const char* const wanted[] = {
       "clone:ranges_shared",             "clone:saturated_children_retained",
       "clone:saturated_shares_returned", "clone:saturated_reborn",
       "range:diverge_children_retained", "range:diverge_left_shared",
       "range:last_share_released",       "range:rehome_children_retained",
       "range:rehome_left_shared",        "range:rehomed",
       "router:grown",                    "close:queued_release_done",
       "recover:unreachable_cb_reset",    "recover:free_word_stored",
   };
   for (int round = 0; round < 2; ++round)
      for (const char* name : wanted)
      {
         const uint64_t seen = passes.count(name) ? passes[name] : 0;
         if (seen == 0)
            continue;
         if (std::string(name).starts_with("recover:"))
            REQUIRE(life("commit:published", 1 + rng() % 800) == "");  // a death to recover from
         REQUIRE(life(name, round == 0 ? 1 : 1 + rng() % seen) == "");
      }
   REQUIRE(life("", 0) == "");
   std::printf("more than 255 live versions: %llu lives, %llu deaths, %llu commits acknowledged; ",
               (unsigned long long)lives, (unsigned long long)deaths, (unsigned long long)acked);
   for (const char* name : wanted)
      std::printf("%s passed %llu died %llu; ", name,
                  (unsigned long long)(passes.count(name) ? passes[name] : 0),
                  (unsigned long long)(died.count(name) ? died[name] : 0));
   std::printf("\n");
   for (const char* name : {"clone:saturated_children_retained", "clone:saturated_shares_returned",
                            "clone:saturated_reborn", "range:diverge_children_retained",
                            "range:diverge_left_shared"})
   {
      INFO(name);
      CHECK(died[name] > 0);
   }
}


// A recovery that does not rebuild the segment states (an allocator opened without that
// hook) can leave the state `free` on a segment whose bytes it went on to use. The repair
// at open must not take the state word alone as proof that a segment is empty.
TEST_CASE("large engine: a segment with data and a stale free state is not handed out",
          "[large-crash][provider]")
{
   temporary_directory dir;
   int                 fds[2];
   REQUIRE(::pipe(fds) == 0);
   uint64_t content = 0;
   auto     failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::create_only, store_config());
      {
         auto ws = db->start_write_session();
         auto tx = ws->start_transaction(0);
         fill(tx, 0, 1, 1300);
         tx.commit();
      }
      const auto     img = image_of(*db, 0);
      const uint64_t report[2] = {img.objects.begin()->second.location * sal::cacheline_size /
                                      sal::segment_size,
                                  img.content};
      if (::write(fds[1], report, sizeof(report)) != ssize_t(sizeof(report)))
         child_fail("cannot report");
   });
   REQUIRE(failure == "");
   uint64_t report[2];
   REQUIRE(::read(fds[0], report, sizeof(report)) == ssize_t(sizeof(report)));
   content = report[1];
   wait_for_store_lock(dir.path);
   {
      // the state word of that segment: `free`
      using state = sal::mapped_memory::allocator_state;
      static_assert(sizeof(sal::mapped_memory::segment_meta) == 16);
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Winvalid-offsetof"
      const off_t at = off_t(offsetof(state, _segment_data) + report[0] * 16 + 12);
#pragma GCC diagnostic pop
      const int      fd       = ::open((dir.path / "header").c_str(), O_RDWR);
      const uint32_t free_bit = 1u << 4;
      REQUIRE(fd >= 0);
      REQUIRE(::pwrite(fd, &free_bit, 4, at) == 4);
      ::close(fd);
   }
   failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::open_existing, store_config());
      {
         // use the store: whatever the open handed out is written to
         auto ws = db->start_write_session();
         for (uint32_t n = 0; n < 40; ++n)
         {
            auto tx = ws->start_transaction(1);
            tx.upsert(big_key(n), std::string(size_t(1) << 20, 'z'));
            tx.commit();
         }
      }
      uint64_t keys = 0;
      {
         auto rs = db->start_read_session();
         auto c  = rs->create_cursor(0);
         check(content_hash(c, keys) == content, "root 0 changed");
      }
      const auto a = audit(*db, false);
      check(a.error.empty(), "audit: " + a.error);
   });
   REQUIRE(failure == "");
   ::close(fds[0]);
   ::close(fds[1]);
}

// OPEN DEFECT, not run by default (run it by name or with "[.bucket-fault]"). The bucket
// layout is an experiment of the engine, reached through the tree object and not through
// sessions and transactions, which the public engine does not use. Its inserts change
// nodes in place over several steps (a prefix split shortens a node's prefix before the
// node above it exists), and an insert refused between two of them loses keys: this case
// fails at "a key that was in the tree is gone or changed". What was fixed for it: the
// root is no longer dropped by a refused insert, and a bucket is kept until the insert
// into its replacement has succeeded. What it should hold when the layout is made safe:
// every key that was in stays, and the tree ends with the objects an unrefused run makes.
TEST_CASE("large engine: bucket-layout inserts refused at any allocation", "[.bucket-fault]")
{
   temporary_directory      dir, clean_dir;
   std::vector<std::string> notes;
   uint32_t                 unused = 0;
   const auto failure = in_reporting_child(unused, notes, [&](auto) {
      using sal_art_ref::radix::radix_tree;
      fault::installed hook;
      auto run = [&](const fs::path& path, bool refuse, uint64_t& throws) {
         radix_tree t(path);
         t.set_bucket_mode(true);
         std::map<std::string, std::string> model;
         std::mt19937_64                    rng(20240608);
         for (int i = 0; i < 12000; ++i)
         {
            std::string k;
            switch (int(rng() % 3))
            {
               case 0:
                  for (int j = 0, len = 1 + int(rng() % 12); j < len; ++j)
                     k.push_back(char(uint8_t(rng())));
                  break;
               case 1:
                  k = "pre";
                  for (int j = 0, len = 1 + int(rng() % 10); j < len; ++j)
                     k.push_back(char('a' + int(rng() % 6)));
                  break;
               default:
                  k = "commonprefix/";
                  for (int j = 0, len = 1 + int(rng() % 6); j < len; ++j)
                     k.push_back(char(uint8_t(rng())));
            }
            const std::string v = sweep_value(rng(), 8 + rng() % 40);
            if (model.count(k))
               continue;  // (the bucket layout takes each key once)
            auto present = [&](const char* when, uint64_t n) {
               sal_art_ref::radix::value_view got;
               if (t.find(k, got))
                  child_fail(std::string("the refused key is in the tree ") + when);
               std::mt19937_64 pick(n * 7919 + uint64_t(i));
               auto            it = model.begin();
               for (int s = 0; s < 40 && !model.empty(); ++s)
               {
                  it = model.lower_bound(std::string(1, char(pick())));
                  if (it == model.end())
                     it = model.begin();
                  if (!t.find(it->first, got) || std::string(got) != it->second)
                     child_fail(std::string("a key that was in the tree is gone or changed ") +
                                when + " (insert " + std::to_string(i) + ", allocation " +
                                std::to_string(n) + ")");
               }
            };
            if (refuse)
               throws += fault::sweep([&] { t.upsert(k, v); },
                                      [&](uint64_t n) { present("after a refusal", n); });
            else
               t.upsert(k, v);
            model.emplace(k, v);
         }
         for (auto& [k, v] : model)
         {
            sal_art_ref::radix::value_view got;
            if (!t.find(k, got) || std::string(got) != v)
               child_fail("a key is missing or changed at the end");
         }
         return t.object_count();
      };
      uint64_t       throws = 0, none = 0;
      const uint64_t refused = run(dir.path, true, throws);
      const uint64_t clean   = run(clean_dir.path, false, none);
      note(std::to_string(throws) + " refusals; objects " + std::to_string(refused) +
           " with them, " + std::to_string(clean) + " without");
      check(refused == clean, "the refused inserts left " +
                                  std::to_string(int64_t(refused) - int64_t(clean)) +
                                  " objects more than an unrefused run");
   }, 600);
   for (auto& n : notes)
      std::printf("bucket-layout sweep: %s\n", n.c_str());
   REQUIRE(failure == "");
}

// Roots written by sessions of their own, stored as subtrees by another session.
#include "subtree_sessions.inc"
