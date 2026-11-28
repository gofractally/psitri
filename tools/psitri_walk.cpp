// psitri-walk: a deterministic fingerprint of the logical content of a Large Engine store,
// so that two copies of a database (or one copy before and after a kill) can be compared.
//
//   psitri-walk <db-dir> [--root N]... [--under <hex-key>] [--depth D] [--list] [--recover]
//   psitri-walk --self-test
//
// For each root (default: every root that is not empty) it walks every key in order with
// the engine's cursor. An ordinary value contributes its key and its bytes (read in ranges
// of 1 MiB, never a whole value at once); a subtree entry contributes its key and then,
// recursively, the subtree. The hash is XXH3-64 over a stream with a marker and a length
// before every key, value and subtree and a marker after every subtree, so the same bytes
// in another structure hash differently.
//
//   --root N        only this root (may be repeated)
//   --under HEX     only the subtree stored at this key of the root (needs one --root)
//   --depth D       do not enter subtrees more than D levels below the start; such a
//                   subtree counts as an entry and contributes its key only
//   --list          print the entries directly under the root (or under --under), keys in
//                   hex with their kind and size, without entering subtrees
//   --recover       open read-write, so that a store its owner did not close is recovered
//                   first. THIS MODIFIES THE DIRECTORY: use it on a copy.
//
// Without --recover the store is opened read-only, which the engine refuses after an
// unclean stop; that is reported and the exit status is 2. The exit status is 0 only if
// the whole walk completed; an error names the root and the key path where it happened.
#include <psitri/engines/big.hpp>

#include <unistd.h>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <optional>
#include <stdexcept>
#include <string>
#include <vector>

namespace
{
   using engine = psitri::big_engine;
   constexpr uint64_t range_bytes = 1 << 20;

   std::string hex(std::string_view s)
   {
      static const char* d = "0123456789abcdef";
      std::string        out;
      for (unsigned char c : s)
         out += d[c >> 4], out += d[c & 15];
      return out;
   }
   std::string unhex(std::string_view s)
   {
      if (s.size() % 2)
         throw std::invalid_argument("a hex key needs an even number of digits");
      std::string out;
      for (size_t i = 0; i < s.size(); i += 2)
         out += char(std::stoi(std::string(s.substr(i, 2)), nullptr, 16));
      return out;
   }

   struct fingerprint
   {
      uint64_t      plain = 0, subtrees = 0, key_bytes = 0, value_bytes = 0, max_depth = 0;
      XXH3_state_t* state = XXH3_createState();
      fingerprint() { XXH3_64bits_reset(state); }
      fingerprint(const fingerprint&)            = delete;
      fingerprint& operator=(const fingerprint&) = delete;
      ~fingerprint() { XXH3_freeState(state); }
      void mark(char what, uint64_t n)
      {
         char buf[9] = {what};
         std::memcpy(buf + 1, &n, 8);
         XXH3_64bits_update(state, buf, sizeof(buf));
      }
      void     bytes(std::string_view b) { XXH3_64bits_update(state, b.data(), b.size()); }
      uint64_t hash() const { return XXH3_64bits_digest(state); }
   };

   struct walker
   {
      uint64_t                 max_depth = UINT64_MAX;
      std::vector<std::string> path;  // hex keys from the root to where the walk is

      // The value under the cursor, in ranges; its size. `fp` null: only measure.
      template <class Cursor>
      uint64_t value(Cursor& c, fingerprint* fp)
      {
         uint64_t size = 0;
         for (;;)
         {
            auto part = c.template value<std::string>(size, range_bytes);
            if (!part)
            {
               if (size == 0)
                  throw std::runtime_error("the key has no readable value");
               break;
            }
            if (fp)
               fp->bytes(*part);
            size += part->size();
            if (part->size() < range_bytes)
               break;
         }
         return size;
      }
      template <class Cursor>
      void walk(Cursor& c, fingerprint& fp, uint64_t depth)
      {
         fp.max_depth = std::max(fp.max_depth, depth);
         for (bool ok = c.seek_begin(); ok; ok = c.next())
         {
            const std::string key(c.key());
            path.push_back(hex(key));
            fp.key_bytes += key.size();
            fp.mark('K', key.size());
            fp.bytes(key);
            if (c.is_subtree())
            {
               ++fp.subtrees;
               if (depth < max_depth)
               {
                  fp.mark('S', 0);
                  auto sub = c.subtree().snapshot_cursor();
                  walk(sub, fp, depth + 1);
                  fp.mark('s', 0);
               }
               else
                  fp.mark('N', 0);  // a subtree that was not entered
            }
            else
            {
               ++fp.plain;
               fp.mark('V', 0);
               const uint64_t size = value(c, &fp);
               fp.mark('v', size);
               fp.value_bytes += size;
            }
            path.pop_back();
         }
      }
      template <class Cursor>
      void list(Cursor& c)
      {
         for (bool ok = c.seek_begin(); ok; ok = c.next())
         {
            const std::string key(c.key());
            path.push_back(hex(key));
            if (c.is_subtree())
               std::printf("  %s subtree\n", hex(key).c_str());
            else
               std::printf("  %s value %llu\n", hex(key).c_str(),
                           (unsigned long long)value(c, nullptr));
            path.pop_back();
         }
      }
   };

   struct options
   {
      std::filesystem::path    dir;
      std::vector<uint32_t>    roots;
      std::optional<std::string> under;
      uint64_t                 depth   = UINT64_MAX;
      bool                     list    = false;
      bool                     recover = false;
   };

   engine::config node_config()
   {
      engine::config cfg;  // as the node opens it
      cfg.sync_mode                = psitri::sync_mode::none;
      cfg.enable_read_cache        = false;
      cfg.max_pinned_cache_size_mb = 0;
      return cfg;
   }

   // 0: walked; 1: error during the walk; 2: could not open
   int run(const options& opt, std::vector<uint64_t>* hashes = nullptr)
   {
      std::shared_ptr<engine::database> db;
      try
      {
         db = engine::database::open(
             opt.dir, opt.recover ? psitri::open_mode::open_existing : psitri::open_mode::read_only,
             node_config());
      }
      catch (const std::exception& e)
      {
         std::fprintf(stderr, "psitri-walk: cannot open %s%s: %s\n", opt.dir.c_str(),
                      opt.recover ? " read-write" : " read-only", e.what());
         if (!opt.recover && std::strstr(e.what(), "not shut down cleanly"))
            std::fprintf(stderr, "psitri-walk: its owner did not close it. On a COPY, run again "
                                 "with --recover (which opens read-write and modifies the "
                                 "directory).\n");
         return 2;
      }
      if (opt.recover)
         std::printf("opened read-write; recovery mode run: %d\n", int(db->recovery_performed()));
      auto                  reader = db->start_read_session();
      std::vector<uint32_t> roots  = opt.roots;
      if (roots.empty())
         for (uint32_t r = 0; r < 1024; ++r)
            if (reader->create_cursor(r).seek_begin())
               roots.push_back(r);
      walker   w;
      w.max_depth = opt.depth;
      uint32_t root = 0;
      try
      {
         for (uint32_t r : roots)
         {
            root   = r;
            w.path = {};
            auto c = reader->create_cursor(r);
            std::string where = "root " + std::to_string(r);
            if (opt.under)
            {
               if (!c.find(*opt.under) || !c.is_subtree())
                  throw std::runtime_error("no subtree at key " + hex(*opt.under));
               w.path.push_back(hex(*opt.under));
               where += " under " + hex(*opt.under);
               auto sub = c.subtree().snapshot_cursor();
               if (opt.list)
               {
                  std::printf("%s:\n", where.c_str());
                  w.list(sub);
                  continue;
               }
               fingerprint fp;
               w.walk(sub, fp, 0);
               std::printf("%s: keys %llu subtrees %llu key_bytes %llu value_bytes %llu "
                           "max_depth %llu hash %016llx\n",
                           where.c_str(), (unsigned long long)fp.plain,
                           (unsigned long long)fp.subtrees, (unsigned long long)fp.key_bytes,
                           (unsigned long long)fp.value_bytes, (unsigned long long)fp.max_depth,
                           (unsigned long long)fp.hash());
               if (hashes)
                  hashes->push_back(fp.hash());
               continue;
            }
            if (opt.list)
            {
               std::printf("%s:\n", where.c_str());
               w.list(c);
               continue;
            }
            fingerprint fp;
            w.walk(c, fp, 0);
            std::printf("%s: keys %llu subtrees %llu key_bytes %llu value_bytes %llu max_depth "
                        "%llu hash %016llx\n",
                        where.c_str(), (unsigned long long)fp.plain,
                        (unsigned long long)fp.subtrees, (unsigned long long)fp.key_bytes,
                        (unsigned long long)fp.value_bytes, (unsigned long long)fp.max_depth,
                        (unsigned long long)fp.hash());
            if (hashes)
               hashes->push_back(fp.hash());
         }
      }
      catch (const std::exception& e)
      {
         std::string at = "root " + std::to_string(root);
         for (auto& k : w.path)
            at += " / " + k;
         std::fprintf(stderr, "psitri-walk: the walk stopped at %s: %s\n", at.c_str(), e.what());
         return 1;
      }
      return 0;
   }

   // Build a store shaped like a node's (subtrees in subtrees, values from empty to several
   // MiB), walk it twice, change one byte deep inside, walk again.
   int self_test()
   {
      std::string pattern = (std::filesystem::temp_directory_path() / "psitri-walk-XXXXXX").string();
      const std::filesystem::path dir = ::mkdtemp(pattern.data());
      auto check = [&](bool ok, const char* what) {
         if (!ok)
         {
            std::fprintf(stderr, "psitri-walk self-test FAILED: %s\n", what);
            std::filesystem::remove_all(dir);
            std::exit(1);
         }
      };
      const std::string block(33, '\x07');
      auto write = [&](char deep_byte, bool create) {
         auto cfg              = node_config();
         cfg.max_database_size = int64_t(1) << 30;
         auto db = engine::database::open(
             dir, create ? psitri::open_mode::create_only : psitri::open_mode::open_existing, cfg);
         auto ws = db->start_write_session();
         auto rows = [&](int service) {
            auto wt = ws->start_write_transaction(ws->create_temporary_tree());
            for (int i = 0; i < 200; ++i)
               wt.upsert("row" + std::to_string(i), std::string(size_t(i * 7 % 300), char('a' + service)));
            std::string big(size_t(3 << 20) + 17, 'B');
            big[2000000] = service == 2 ? deep_byte : 'B';
            wt.upsert("big", big);
            wt.upsert("exact", std::string(size_t(2 << 20), 'E'));  // a multiple of the range
            wt.upsert("empty", "");
            return wt.get_tree();
         };
         auto index = [&] {
            auto wt = ws->start_write_transaction(ws->create_temporary_tree());
            for (uint32_t s = 0; s < 4; ++s)
               wt.upsert_subtree(std::string(reinterpret_cast<const char*>(&s), 4), rows(int(s)));
            return wt.get_tree();
         };
         auto tx = ws->start_transaction(0);
         tx.upsert("identity", "self-test");
         tx.upsert_subtree(block, index());
         tx.upsert_subtree("other", rows(9));
         tx.commit();
         auto t1 = ws->start_transaction(5);
         t1.upsert("local", "root");
         t1.commit();
      };
      write('B', true);
      options opt;
      opt.dir = dir;
      std::vector<uint64_t> a, b, c, under_a, under_c, other_a, other_c, shallow;
      check(run(opt, &a) == 0 && a.size() == 2, "the first walk");
      check(run(opt, &b) == 0 && a == b, "two walks of the same store give the same fingerprint");
      opt.roots = {0};
      opt.under = block;
      check(run(opt, &under_a) == 0, "--under the block key");
      opt.under = "other";
      check(run(opt, &other_a) == 0, "--under another key");
      opt.under.reset();
      opt.depth = 1;
      check(run(opt, &shallow) == 0 && shallow[0] != a[0], "--depth changes what is hashed");
      opt.depth = UINT64_MAX;
      opt.list  = true;
      check(run(opt) == 0, "--list");
      opt.list  = false;
      opt.roots = {};
      write('X', false);  // one byte, in a 3 MiB value, two subtrees down
      check(run(opt, &c) == 0 && c.size() == 2, "the walk after the change");
      check(c[0] != a[0], "one changed byte deep inside changes the root's fingerprint");
      check(c[1] == a[1], "the other root's fingerprint is unchanged");
      opt.roots = {0};
      opt.under = block;
      check(run(opt, &under_c) == 0 && under_c != under_a, "--under sees the change below it");
      opt.under = "other";
      check(run(opt, &other_c) == 0 && other_c == other_a, "--under elsewhere does not");
      opt.under = "missing";
      check(run(opt) == 1, "a missing --under key is an error");
      std::filesystem::remove_all(dir);
      std::printf("psitri-walk self-test passed\n");
      return 0;
   }
}  // namespace

int main(int argc, char** argv)
{
   try
   {
      options opt;
      for (int i = 1; i < argc; ++i)
      {
         const std::string arg = argv[i];
         auto next = [&]() -> std::string {
            if (i + 1 >= argc)
               throw std::invalid_argument(arg + " needs a value");
            return argv[++i];
         };
         if (arg == "--self-test")
            return self_test();
         else if (arg == "--root")
            opt.roots.push_back(uint32_t(std::stoul(next())));
         else if (arg == "--under")
            opt.under = unhex(next());
         else if (arg == "--depth")
            opt.depth = std::stoull(next());
         else if (arg == "--list")
            opt.list = true;
         else if (arg == "--recover")
            opt.recover = true;
         else if (!arg.empty() && arg[0] != '-' && opt.dir.empty())
            opt.dir = arg;
         else
            throw std::invalid_argument("unknown argument " + arg);
      }
      if (opt.dir.empty())
         throw std::invalid_argument("no database directory");
      if (opt.under && opt.roots.size() != 1)
         throw std::invalid_argument("--under needs exactly one --root");
      return run(opt);
   }
   catch (const std::exception& e)
   {
      std::fprintf(stderr,
                   "psitri-walk: %s\nusage: psitri-walk <db-dir> [--root N]... [--under <hex-key>] "
                   "[--depth D] [--list] [--recover]\n       psitri-walk --self-test\n",
                   e.what());
      return 2;
   }
}
