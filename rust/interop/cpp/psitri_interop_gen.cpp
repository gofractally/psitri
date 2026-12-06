// psitri_interop_gen: writes a Large Engine database through the public C++ API and an
// "expected" file that says what a reader must find in it. The Rust reader
// (rust/sal_art_ref) is checked against these in rust/sal_art_ref/tests/interop.rs.
//
//   psitri_interop_gen <dir> <seed> <shape>     create <dir>/db and <dir>/expected.txt
//   psitri_interop_gen --shapes                 list the shape names
//   psitri_interop_gen --bench-get <dir> <n>    time n random point reads of root 0 of
//                                               <dir>/db through the C++ reader
//   psitri_interop_gen --verify <db> <expected> check a store somebody else wrote (the Rust
//                                               writer) against an expected file: first as it
//                                               is (read-only: the control blocks as written),
//                                               then after recovery_mode::full_verify (control
//                                               blocks rebuilt from the segments; checksums of
//                                               reachable objects checked). The number of
//                                               objects allocated before must be the number
//                                               reachable after. Prints "objects <before>
//                                               <after>"; any difference is exit code 3.
//   psitri_interop_gen --check <db> <expected>  only the first part of --verify: the store
//                                               read as written, through a read-only open
//                                               that changes nothing in it
//   psitri_interop_gen --verify-power-loss <db> <expected>
//                                               the same with recovery_mode::power_loss
//                                               (the store opened with sync_mode fsync):
//                                               each segment is cut back to its last sync
//                                               header and the roots are rebuilt from the
//                                               root information the commits wrote into
//                                               the sync headers
//   psitri_interop_gen --continue <dir> <seed>  open <dir>/db read-write, apply random
//                                               upserts and removes to the roots listed in
//                                               <dir>/expected.txt, close, rewrite the file
//   psitri_interop_gen --bench-write <dir> <n>  time n inserts and n reads in a new store
//   psitri_interop_gen --fresh-header           the non-zero bytes of a new `header` file
//   psitri_interop_gen --crash-writer <dir> <seed> <fsync|msync|none> <commits>
//                                               the crash workload, until killed: each commit
//                                               acknowledged in <dir>/acked.log (fsynced)
//   psitri_interop_gen --recover <db> <expected> <auto|app_crash|power_loss|full_verify>
//                                <fsync|none>   open read-write with that recovery, check the
//                                               content, close cleanly
//   psitri_interop_gen --usage <db> <ro|rw> <max_database_size> <min_free_disk_space>
//                                               open and print database::usage()
//   psitri_interop_gen --health <db> <ro|rw>    open and print database::health() and the
//                                               segment map (the Rust port's are compared)
//   psitri_interop_gen --fill <dir> <max_database_size> <min_free_disk_space> <value size>
//                                               write a new store <dir>/db until a write is
//                                               refused; print the storage_full fields
//   psitri_interop_gen --delta-script <dir> <seed> <ops>
//                                               replay <ops> operations on a delta_transaction
//                                               in a new store <dir>/db and print every read
//                                               (delta_script.hpp)
//
// After writing, the database is closed, reopened read-only with the C++ reader and
// every root is scanned and compared with the model the expected file was written
// from; a difference is exit code 3. So the expected file is what the C++ reads.
//
// The expected file is text, one record per line:
//   shape <name> seed <n>
//   root <index>                 the lines up to the next root/tree line are its entries
//   tree <id>                    a subtree (referred to by a "sub" line), same content lines
//   kv <hexkey> <hexvalue>       in key order. "-" stands for the empty string.
//   kvh <hexkey> <len> <fnv1a64> a value too long to list: its length and FNV-1a 64 hash
//   typed <hexkey> <typenum> <hextoken>
//   sub <hexkey> <id>            the value is a subtree, listed under "tree <id>"
//   absent <hexkey>              a key the root (or tree) does not hold
//   end
//
// Build: see rust/interop/cpp/build.sh.
#include <psitri/api.hpp>

#include <fcntl.h>
#include <unistd.h>
// --delta-script: the transaction layer replayed from a seed (its own file)
#include "delta_script.hpp"

#include <algorithm>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <map>
#include <memory>
#include <random>
#include <set>
#include <sstream>
#include <stdexcept>
#include <string>
#include <vector>

namespace
{
   using engine   = psitri::big_engine;
   using database = psitri::database_for<engine>;
   namespace fs   = std::filesystem;

   struct rng
   {
      uint64_t s;
      explicit rng(uint64_t seed) : s(seed * 0x9E3779B97F4A7C15ull + 0x1234567ull) {}
      uint64_t next()
      {
         uint64_t z = (s += 0x9E3779B97F4A7C15ull);
         z          = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9ull;
         z          = (z ^ (z >> 27)) * 0x94D049BB133111EBull;
         return z ^ (z >> 31);
      }
      uint64_t below(uint64_t n) { return n ? next() % n : 0; }
      std::string bytes(size_t n)
      {
         std::string out(n, '\0');
         size_t      i = 0;
         while (i < n)
         {
            uint64_t v = next();
            for (int b = 0; b < 8 && i < n; ++b, ++i)
               out[i] = char(v >> (8 * b));
         }
         return out;
      }
      // bytes from a small alphabet: long runs of equal prefixes between keys
      std::string text(size_t n, unsigned alphabet)
      {
         std::string out(n, '\0');
         for (auto& c : out)
            c = char('a' + below(alphabet));
         return out;
      }
   };

   struct value
   {
      enum kind_t { bytes, typed, subtree } kind = bytes;
      std::string                           data;      // bytes, or a typed value's token
      uint16_t                              typenum = 0;
      uint32_t                              tree_id = 0;
   };
   using model = std::map<std::string, value>;

   struct expected
   {
      std::map<uint32_t, model>                 roots;
      std::map<uint32_t, model>                 trees;   // subtrees by id
      std::map<uint32_t, std::set<std::string>> absent;  // per root
   };

   std::string hex(std::string_view s)
   {
      if (s.empty())
         return "-";
      static const char* d = "0123456789abcdef";
      std::string        out(s.size() * 2, '0');
      for (size_t i = 0; i < s.size(); ++i)
      {
         out[2 * i]     = d[uint8_t(s[i]) >> 4];
         out[2 * i + 1] = d[uint8_t(s[i]) & 15];
      }
      return out;
   }
   uint64_t fnv1a(std::string_view s)
   {
      uint64_t h = 0xcbf29ce484222325ull;
      for (unsigned char c : s)
      {
         h ^= c;
         h *= 0x100000001b3ull;
      }
      return h;
   }

   void write_model(std::ofstream& out, const model& m)
   {
      for (const auto& [k, v] : m)
      {
         switch (v.kind)
         {
            case value::bytes:
               if (v.data.size() > 4096)
                  out << "kvh " << hex(k) << ' ' << v.data.size() << ' ' << fnv1a(v.data) << '\n';
               else
                  out << "kv " << hex(k) << ' ' << hex(v.data) << '\n';
               break;
            case value::typed:
               out << "typed " << hex(k) << ' ' << v.typenum << ' ' << hex(v.data) << '\n';
               break;
            case value::subtree:
               out << "sub " << hex(k) << ' ' << v.tree_id << '\n';
               break;
         }
      }
   }
   void write_expected(const fs::path& file, const std::string& shape, uint64_t seed,
                       const expected& e)
   {
      std::ofstream out(file, std::ios::binary | std::ios::trunc);
      out << "shape " << shape << " seed " << seed << '\n';
      for (const auto& [idx, m] : e.roots)
      {
         out << "root " << idx << '\n';
         write_model(out, m);
         if (auto a = e.absent.find(idx); a != e.absent.end())
            for (const auto& k : a->second)
               out << "absent " << hex(k) << '\n';
      }
      for (const auto& [id, m] : e.trees)
      {
         out << "tree " << id << '\n';
         write_model(out, m);
      }
      out << "end\n";
      if (!out.good())
         throw std::runtime_error("cannot write " + file.string());
   }

   // Keys the model does not hold: random ones, and near misses of keys it does hold.
   void add_absent(expected& e, uint32_t root, rng& r, size_t want = 400)
   {
      const model& m   = e.roots[root];
      auto&        out = e.absent[root];
      auto         add = [&](std::string k)
      {
         if (k.size() <= 1024 && !m.count(k))
            out.insert(std::move(k));
      };
      add("");
      add(std::string(1, '\0'));
      add(std::string(1, '\xff'));
      add(std::string(1024, '\xff'));
      add(std::string(1024, '\0'));
      for (size_t i = 0; i < want / 4; ++i)
         add(r.bytes(r.below(40)));
      if (!m.empty())
      {
         std::vector<const std::string*> keys;
         keys.reserve(m.size());
         for (const auto& kv : m)
            keys.push_back(&kv.first);
         for (size_t i = 0; i < want; ++i)
         {
            std::string k = *keys[r.below(keys.size())];
            switch (r.below(5))
            {
               case 0: k.push_back('\0'); break;
               case 1: if (!k.empty()) k.pop_back(); break;
               case 2: if (!k.empty()) k.back() = char(k.back() + 1); break;
               case 3: if (!k.empty()) k[r.below(k.size())] ^= char(1 + r.below(255)); break;
               default: k.push_back(char(r.below(256))); break;
            }
            add(std::move(k));
         }
      }
   }

   // PSITRI_INTEROP_READ_CACHE=1: the writers open with the read cache on and a
   // pinned cache of two segments, and with a difficulty at which every sampled
   // read of a small object is a candidate, so that promotions and pinning
   // happen in stores as small as the tests'. (The Rust tests' writers do the same.)
   inline bool read_cache_rounds()
   {
      const char* v = std::getenv("PSITRI_INTEROP_READ_CACHE");
      return v && *v && *v != '0';
   }
   inline void read_cache_config(engine::config& cfg)
   {
      if (!read_cache_rounds())
         return;
      cfg.enable_read_cache        = true;
      cfg.max_pinned_cache_size_mb = 64;
   }
   inline void read_cache_opened(database& db)
   {
      if (read_cache_rounds())
         db.underlying_allocator().set_read_cache_difficulty(0);
   }

   struct store
   {
      fs::path                               dir;
      std::shared_ptr<database>              db;
      std::shared_ptr<engine::write_session> ws;
      explicit store(fs::path d) : dir(std::move(d)) { open(); }
      void open()
      {
         engine::config cfg;
         read_cache_config(cfg);
         db = database::open(dir, psitri::open_mode::create_or_open, cfg);
         read_cache_opened(*db);
         ws = db->start_write_session();
      }
      void close()
      {
         ws.reset();
         db.reset();
      }
      void reopen()
      {
         close();
         open();
      }
   };

   // Applies a batch to the database and to the model in one transaction.
   struct batch
   {
      store&              st;
      model&              m;
      engine::transaction tx;
      batch(store& s, uint32_t root, model& mod) : st(s), m(mod), tx(s.ws->start_transaction(root)) {}
      void put(const std::string& k, const std::string& v)
      {
         tx.upsert(k, v);
         m[k] = value{value::bytes, v, 0, 0};
      }
      void del(const std::string& k)
      {
         const int r = tx.remove(k);
         if ((r >= 0) != (m.erase(k) == 1))
            throw std::runtime_error("remove disagrees with the model");
      }
      void commit() { tx.commit(); }
   };

   std::string be32(uint32_t v)
   {
      char b[4] = {char(v >> 24), char(v >> 16), char(v >> 8), char(v)};
      return std::string(b, 4);
   }
   std::string be64(uint64_t v)
   {
      return be32(uint32_t(v >> 32)) + be32(uint32_t(v));
   }

   size_t mixed_key_len(rng& r)
   {
      const uint64_t c = r.below(100);
      if (c < 50)
         return r.below(33);
      if (c < 80)
         return r.below(129);
      return r.below(1025);
   }

   // ── shapes ──────────────────────────────────────────────────────────────────────────
   void shape_empty(store& st, expected& e, rng& r)
   {
      e.roots[0];  // never written
      // root 1: written, then emptied again
      model& m = e.roots[1];
      {
         batch b(st, 1, m);
         for (int i = 0; i < 500; ++i)
            b.put(r.bytes(1 + r.below(20)), r.bytes(r.below(50)));
         b.commit();
      }
      {
         batch                    b(st, 1, m);
         std::vector<std::string> keys;
         for (auto& kv : m)
            keys.push_back(kv.first);
         for (auto& k : keys)
            b.del(k);
         b.commit();
      }
      // root 2: a transaction that commits nothing
      e.roots[2];
      {
         auto tx = st.ws->start_transaction(2);
         tx.commit();
      }
   }
   void shape_one(store& st, expected& e, rng& r)
   {
      // one key per root, of several kinds
      const std::string keys[] = {std::string("k"), std::string(), r.bytes(1024), r.bytes(300),
                                  std::string(1, '\0')};
      const size_t vals[]      = {5, 0, 10, 200, 300};
      for (uint32_t i = 0; i < 5; ++i)
      {
         batch b(st, i, e.roots[i]);
         b.put(keys[i], r.bytes(vals[i]));
         b.commit();
      }
   }
   void shape_prefix(store& st, expected& e, rng& r)
   {
      model& m = e.roots[0];
      batch  b(st, 0, m);
      // groups of keys under long shared prefixes, of several lengths, some nested
      for (int g = 0; g < 24; ++g)
      {
         const size_t      plen   = size_t(20 + r.below(980));
         const std::string prefix = g % 3 == 0 ? r.text(plen, 2) : r.bytes(plen);
         const int         n      = int(40 + r.below(300));
         for (int i = 0; i < n; ++i)
         {
            const size_t room = 1024 - plen;
            const size_t tail = room ? r.below(std::min<size_t>(room, 40) + 1) : 0;
            b.put(prefix + (r.below(2) ? r.text(tail, 3) : r.bytes(tail)), r.bytes(r.below(120)));
         }
         b.put(prefix, "the prefix itself");
         // a chain: every prefix of one long key
         if (g % 6 == 0)
            for (size_t n2 = 0; n2 <= plen; n2 += 1 + r.below(7))
               b.put(prefix.substr(0, n2), r.bytes(r.below(30)));
      }
      // one-byte-alphabet keys: every length of "aaaa..."
      for (size_t n = 0; n <= 1024; n += 1 + r.below(3))
         b.put(std::string(n, 'a'), r.bytes(r.below(10)));
      b.commit();
   }
   void shape_random100k(store& st, expected& e, rng& r)
   {
      model&                   m = e.roots[0];
      std::vector<std::string> recent;
      for (int round = 0; round < 10; ++round)
      {
         batch b(st, 0, m);
         if (round == 0)
            b.put(std::string(), r.bytes(17));  // the empty key
         for (int i = 0; i < 10000; ++i)
         {
            std::string k;
            if (!recent.empty() && r.below(10) == 0)
            {
               // an extension or a truncation of an earlier key
               k = recent[r.below(recent.size())];
               if (r.below(2))
                  k.resize(r.below(k.size() + 1));
               k += r.bytes(r.below(12));
               if (k.size() > 1024)
                  k.resize(1024);
            }
            else
               k = r.bytes(mixed_key_len(r));
            b.put(k, r.bytes(r.below(301)));
            if (recent.size() < 4096)
               recent.push_back(k);
            else
               recent[r.below(recent.size())] = k;
         }
         b.commit();
      }
   }
   void shape_dense(store& st, expected& e, rng& r)
   {
      model& m = e.roots[0];
      {
         // 4-byte big-endian counters: every router fan-out up to 256
         batch b(st, 0, m);
         for (uint32_t i = 0; i < 300000; ++i)
            b.put(be32(i), r.bytes(r.below(24)));
         b.commit();
      }
      {
         // 8-byte counters from several bases, with gaps of several sizes: fan-outs
         // between the sparse and the full tiers
         batch b(st, 0, m);
         for (uint32_t g = 0; g < 48; ++g)
         {
            const uint64_t base = (uint64_t(0x80 + g) << 56) | (r.next() & 0x00FFFFFF00000000ull);
            const uint32_t step = 1u << (g % 12);
            const uint32_t n    = 2000 + uint32_t(r.below(6000));
            for (uint32_t i = 0; i < n; ++i)
               b.put(be64(base + uint64_t(i) * step), r.bytes(r.below(40)));
         }
         b.commit();
      }
      {
         // 2-byte keys: all 65536
         batch b(st, 1, e.roots[1]);
         for (uint32_t i = 0; i < 65536; ++i)
            b.put(be32(i).substr(2), be32(i));
         b.commit();
      }
      {
         // fan-outs of every size 1..256 at one level, each child a few pages
         batch b(st, 2, e.roots[2]);
         for (uint32_t fan = 1; fan <= 256; fan += (fan < 40 ? 1 : 9))
         {
            std::vector<uint8_t> bytes(256);
            for (int i = 0; i < 256; ++i)
               bytes[size_t(i)] = uint8_t(i);
            for (int i = 255; i > 0; --i)
               std::swap(bytes[size_t(i)], bytes[r.below(uint64_t(i) + 1)]);
            // a narrow window for some, scattered for others
            if (fan % 2)
               std::sort(bytes.begin(), bytes.end());
            const uint32_t at = uint32_t(r.below(257 - fan));
            for (uint32_t c = 0; c < fan; ++c)
            {
               std::string head = be32(fan);
               head.push_back(char(fan % 2 ? uint8_t(at + c) : bytes[c]));
               for (uint32_t i = 0; i < 150; ++i)
                  b.put(head + be32(i), r.bytes(8 + r.below(24)));
            }
         }
         b.commit();
      }
      {
         // 20 to 23 children spread over a window of bytes: the one-cacheline window
         // nodes (stride 1: 32 wide, 2 and 3: 64 wide, 4 to 6: 128 wide)
         batch b(st, 3, e.roots[3]);
         for (uint32_t stride = 1; stride <= 6; ++stride)
            for (uint32_t count = 20; count <= 23; ++count)
            {
               const uint32_t at = uint32_t(r.below(257 - stride * count));
               for (uint32_t c = 0; c < count; ++c)
               {
                  std::string head = "w";
                  head.push_back(char(stride));
                  head.push_back(char(count));
                  head.push_back(char(at + c * stride));
                  for (uint32_t i = 0; i < 150; ++i)
                     b.put(head + be32(i), r.bytes(8 + r.below(24)));
               }
            }
         // two runs of adjacent bytes a distance apart: about 20 children in a window
         // wider than 32 (distance 40) or than 64 (distance 100). A divider between the
         // runs may add a branch, so several sizes are written.
         const uint32_t sizes[][2] = {{10, 10}, {10, 9}, {9, 10}, {9, 9}, {11, 9}, {8, 11},
                                      {10, 8},  {12, 8}, {11, 10}, {7, 12}};
         uint32_t       id         = 0;
         for (uint32_t distance : {40u, 100u})
            for (const auto& size : sizes)
            {
               const uint32_t at = uint32_t(r.below(256 - distance - size[1]));
               for (uint32_t c = 0; c < size[0] + size[1]; ++c)
               {
                  std::string head = "g";
                  head.push_back(char(id));
                  head.push_back(char(c < size[0] ? at + c : at + distance + (c - size[0])));
                  for (uint32_t i = 0; i < 150; ++i)
                     b.put(head + be32(i), r.bytes(8 + r.below(24)));
               }
               ++id;
            }
         b.commit();
      }
   }
   void shape_large(store& st, expected& e, rng& r)
   {
      model& m = e.roots[0];
      {
         batch b(st, 0, m);
         b.put("v/64k", r.bytes(64 * 1024));
         b.put("v/3m", r.bytes(3 * 1024 * 1024));
         b.put("v/empty", "");
         b.put("v/128", r.bytes(128));
         b.put("v/129", r.bytes(129));
         b.put("v/4096", r.bytes(4096));
         b.put("v/4097", r.bytes(4097));
         b.put("v/2m", r.bytes(2 * 1024 * 1024));
         b.put("v/2m+1", r.bytes(2 * 1024 * 1024 + 1));
         b.commit();
      }
      {
         batch b(st, 0, m);
         // more than a segment: must be chunked
         b.put("v/33m", r.bytes(33 * 1024 * 1024 + 7));
         b.put("v/70m", r.bytes(70 * 1024 * 1024 + 12345));
         // long keys with large and medium values: the key is stored with the value
         b.put(r.bytes(1024), r.bytes(64 * 1024));
         b.put(r.bytes(700), r.bytes(3 * 1024 * 1024));
         b.put(std::string(300, 'k'), r.bytes(40 * 1024 * 1024));
         for (int i = 0; i < 200; ++i)
            b.put("m/" + r.bytes(r.below(400)), r.bytes(100 + r.below(9000)));
         b.commit();
      }
      {
         // replace a large value by a small one and a small one by a large one
         batch b(st, 0, m);
         b.put("v/64k", "small now");
         b.put("v/128", r.bytes(5 * 1024 * 1024));
         b.commit();
      }
      // a second root whose only content is one large value
      {
         batch b(st, 1, e.roots[1]);
         b.put("", r.bytes(3 * 1024 * 1024));
         b.commit();
      }
   }
   void shape_multiroot(store& st, expected& e, rng& r)
   {
      const uint32_t roots[] = {0, 1, 2, 5, 17, 511, 1023};
      for (uint32_t root : roots)
      {
         batch     b(st, root, e.roots[root]);
         const int n = root == 2 ? 0 : int(1 + r.below(root == 1023 ? 20000 : 3000));
         for (int i = 0; i < n; ++i)
            b.put("root" + std::to_string(root) + "/" + r.bytes(r.below(60)),
                  r.bytes(r.below(200)));
         b.commit();
      }
   }
   void shape_churn(store& st, expected& e, rng& r)
   {
      model&                   m = e.roots[0];
      std::vector<std::string> keys;
      {
         batch b(st, 0, m);
         for (uint32_t i = 0; i < 120000; ++i)
         {
            std::string k = i % 3 == 0 ? be32(uint32_t(r.below(400000)))
                                       : r.bytes(1 + r.below(i % 7 == 0 ? 300 : 24));
            b.put(k, r.bytes(r.below(i % 11 == 0 ? 2000 : 150)));
         }
         b.commit();
      }
      for (auto& kv : m)
         keys.push_back(kv.first);
      // remove most of it, in several commits and in a scattered order
      for (size_t i = keys.size() - 1; i > 0; --i)
         std::swap(keys[i], keys[r.below(i + 1)]);
      const size_t remove_n = keys.size() * 9 / 10;
      for (size_t at = 0; at < remove_n;)
      {
         batch        b(st, 0, m);
         const size_t stop = std::min(remove_n, at + 20000);
         for (; at < stop; ++at)
            b.del(keys[at]);
         b.commit();
      }
      // a contiguous range gone entirely: whole pages and routers drop out
      {
         batch                    b(st, 0, m);
         std::vector<std::string> gone;
         for (auto it = m.lower_bound(std::string(1, '\x40'));
              it != m.end() && it->first < std::string(1, '\x90'); ++it)
            gone.push_back(it->first);
         for (auto& k : gone)
            b.del(k);
         b.commit();
      }
      // reinsert: half of the removed keys with new values, and new keys
      {
         batch b(st, 0, m);
         for (size_t i = 0; i < remove_n / 2; ++i)
            b.put(keys[i], r.bytes(r.below(100)));
         for (uint32_t i = 0; i < 30000; ++i)
            b.put(r.bytes(1 + r.below(40)), r.bytes(r.below(200)));
         b.commit();
      }
      // root 1: filled, emptied, filled again with other keys
      model& m1 = e.roots[1];
      {
         batch b(st, 1, m1);
         for (uint32_t i = 0; i < 20000; ++i)
            b.put(be32(i * 7), "first");
         b.commit();
      }
      {
         batch b(st, 1, m1);
         for (uint32_t i = 0; i < 20000; ++i)
            b.del(be32(i * 7));
         b.commit();
      }
      {
         batch b(st, 1, m1);
         for (uint32_t i = 0; i < 5000; ++i)
            b.put(be32(i * 13 + 1), "second");
         b.commit();
      }
      // root 2: the smallest keys removed. The leftmost page is never dropped while
      // other pages remain, so it stays, empty, in front of the first key.
      model& m2 = e.roots[2];
      {
         batch b(st, 2, m2);
         for (uint32_t i = 0; i < 30000; ++i)
            b.put(be32(i * 3), r.bytes(r.below(40)));
         b.commit();
      }
      {
         batch b(st, 2, m2);
         for (uint32_t i = 0; i < 4000 + uint32_t(r.below(500)); ++i)
            b.del(be32(i * 3));
         b.commit();
      }
   }
   void shape_commits(store& st, expected& e, rng& r)
   {
      model& m0 = e.roots[0];
      model& m3 = e.roots[3];
      for (int round = 0; round < 8; ++round)
      {
         for (int c = 0; c < 3; ++c)
         {
            batch b(st, 0, m0);
            for (int i = 0; i < 4000; ++i)
               b.put(r.bytes(1 + r.below(30)), r.bytes(r.below(250)));
            // update and remove some of what earlier commits wrote
            int n = 0;
            for (auto it = m0.begin(); it != m0.end() && n < 600; ++n)
            {
               std::string k = it->first;
               std::advance(it, std::min<size_t>(1 + r.below(40), size_t(std::distance(it, m0.end()))));
               if (n % 3 == 0)
                  b.del(k);
               else
                  b.put(k, r.bytes(r.below(600)));
            }
            b.commit();
         }
         {
            batch b(st, 3, m3);
            for (int i = 0; i < 1000; ++i)
               b.put(be64(uint64_t(round) * 1000 + uint64_t(i)), r.bytes(r.below(64)));
            if (round == 4)
               b.put("big", r.bytes(1024 * 1024));
            b.commit();
         }
         {
            // an aborted transaction leaves nothing
            auto tx = st.ws->start_transaction(0);
            tx.upsert("aborted/" + std::to_string(round), "never committed");
            tx.abort();
         }
         st.reopen();
      }
   }
   void shape_subtree_typed(store& st, expected& e, rng& r)
   {
      model& m = e.roots[0];
      auto   tx = st.ws->start_transaction(0);
      for (int i = 0; i < 3000; ++i)
      {
         std::string k = "plain/" + r.bytes(r.below(30));
         std::string v = r.bytes(r.below(100));
         tx.upsert(k, v);
         m[k] = value{value::bytes, v, 0, 0};
      }
      // typed values: small (in the page) and large tokens (in a record of their own)
      for (int i = 0; i < 400; ++i)
      {
         std::string    k    = "typed/" + r.bytes(r.below(i % 9 == 0 ? 300 : 20));
         const uint16_t type = uint16_t(1 + r.below(60000));
         std::string    tok  = r.bytes(i % 5 == 0 ? 130 + r.below(120) : r.below(40));
         tx.upsert_typed(k, type, tok);
         m[k] = value{value::typed, tok, type, 0};
      }
      // subtrees: empty, small, large (many pages), and one under a long key
      const size_t sizes[] = {0, 1, 7, 300, 20000};
      uint32_t     id      = 1;
      for (size_t n : sizes)
      {
         std::string k = "sub/" + std::to_string(n);
         if (n == 300)
            k += std::string(400, '/');  // a long key: the record is external
         auto&  s  = tx.create_subtree(k);
         model& sm = e.trees[id];
         for (size_t i = 0; i < n; ++i)
         {
            std::string sk = r.bytes(r.below(24));
            std::string sv = r.bytes(r.below(n == 7 ? 4000 : 80));
            s.upsert(sk, sv);
            sm[sk] = value{value::bytes, sv, 0, 0};
         }
         m[k] = value{value::subtree, {}, 0, id};
         ++id;
      }
      tx.commit();
   }

   struct shape_entry
   {
      const char* name;
      void (*fn)(store&, expected&, rng&);
   };
   const shape_entry shapes[] = {
       {"empty", shape_empty},           {"one", shape_one},
       {"prefix", shape_prefix},         {"random100k", shape_random100k},
       {"dense", shape_dense},           {"large", shape_large},
       {"multiroot", shape_multiroot},   {"churn", shape_churn},
       {"commits", shape_commits},       {"subtree_typed", shape_subtree_typed},
   };

   // ── the C++ reader's view, compared with the model ──────────────────────────────────
   template <class Cursor>
   void check_tree(Cursor c, const model& m, const expected& e, const std::string& what)
   {
      auto fail = [&](const std::string& why)
      { throw std::runtime_error("C++ reader disagrees with the model (" + what + "): " + why); };
      auto it = m.begin();
      for (bool ok = c.seek_begin(); ok; ok = c.next(), ++it)
      {
         if (it == m.end())
            fail("the scan has more keys than the model");
         if (std::string(c.key()) != it->first)
            fail("key order differs at " + hex(it->first));
         switch (it->second.kind)
         {
            case value::bytes:
            {
               auto v = c.template value<std::string>();
               if (!v || *v != it->second.data)
                  fail("value of " + hex(it->first));
               break;
            }
            case value::typed:
            {
               bool same = false;
               c.value_any([&](uint16_t t, std::string_view tok)
                           { same = t == it->second.typenum && tok == it->second.data; });
               if (!same)
                  fail("typed value of " + hex(it->first));
               break;
            }
            case value::subtree:
               if (!c.is_subtree())
                  fail("not a subtree: " + hex(it->first));
               check_tree(c.subtree_cursor(), e.trees.at(it->second.tree_id), e,
                          what + " subtree " + std::to_string(it->second.tree_id));
               break;
         }
      }
      if (it != m.end())
         fail("the scan ends before " + hex(it->first));
   }
   void verify(const fs::path& dir, const expected& e)
   {
      auto db = database::open(dir, psitri::open_mode::read_only);
      auto rs = db->start_read_session();
      for (const auto& [idx, m] : e.roots)
      {
         check_tree(rs->create_cursor(idx), m, e, "root " + std::to_string(idx));
         auto c = rs->create_cursor(idx);
         if (auto a = e.absent.find(idx); a != e.absent.end())
            for (const auto& k : a->second)
               if (c.template get<std::string>(k))
                  throw std::runtime_error("C++ reader finds an absent key");
      }
   }

   std::string unhex(const std::string& h)
   {
      if (h == "-")
         return {};
      auto nib = [](char c) { return c <= '9' ? c - '0' : c - 'a' + 10; };
      std::string out(h.size() / 2, '\0');
      for (size_t i = 0; i < out.size(); ++i)
         out[i] = char((nib(h[2 * i]) << 4) | nib(h[2 * i + 1]));
      return out;
   }
   // A value the expected file only gives the length and hash of.
   struct hashed
   {
      uint64_t len, hash;
   };
   struct loaded
   {
      std::string                                              shape;
      uint64_t                                                 seed = 0;
      expected                                                 e;
      std::map<std::pair<bool, uint32_t>, std::map<std::string, hashed>> hashed_values;
   };
   loaded read_expected(const fs::path& file)
   {
      std::ifstream in(file, std::ios::binary);
      if (!in)
         throw std::runtime_error("cannot read " + file.string());
      loaded      l;
      std::string line;
      model*      cur      = nullptr;
      bool        is_tree  = false;
      uint32_t    cur_id   = 0;
      bool        finished = false;
      while (std::getline(in, line))
      {
         std::istringstream ls(line);
         std::string        tag;
         ls >> tag;
         if (tag == "shape")
         {
            std::string seed_word;
            ls >> l.shape >> seed_word >> l.seed;
         }
         else if (tag == "root" || tag == "tree")
         {
            ls >> cur_id;
            is_tree = tag == "tree";
            cur     = is_tree ? &l.e.trees[cur_id] : &l.e.roots[cur_id];
         }
         else if (tag == "end")
            finished = true;
         else if (!cur)
            throw std::runtime_error("expected file: an entry before any root");
         else if (tag == "kv")
         {
            std::string k, v;
            ls >> k >> v;
            (*cur)[unhex(k)] = value{value::bytes, unhex(v), 0, 0};
         }
         else if (tag == "kvh")
         {
            std::string k;
            hashed      h{};
            ls >> k >> h.len >> h.hash;
            (*cur)[unhex(k)]                               = value{value::bytes, {}, 0, 0};
            l.hashed_values[{is_tree, cur_id}][unhex(k)] = h;
         }
         else if (tag == "typed")
         {
            std::string k, tok;
            uint32_t    type = 0;
            ls >> k >> type >> tok;
            (*cur)[unhex(k)] = value{value::typed, unhex(tok), uint16_t(type), 0};
         }
         else if (tag == "sub")
         {
            std::string k;
            uint32_t    id = 0;
            ls >> k >> id;
            (*cur)[unhex(k)] = value{value::subtree, {}, 0, id};
         }
         else if (tag == "absent")
         {
            std::string k;
            ls >> k;
            l.e.absent[cur_id].insert(unhex(k));
         }
         else
            throw std::runtime_error("expected file: unknown line " + line);
      }
      if (!finished)
         throw std::runtime_error("expected file is incomplete: " + file.string());
      return l;
   }

   // check_tree for a model some of whose values are known by length and hash only.
   template <class Cursor>
   void check_loaded(Cursor c, const loaded& l, bool is_tree, uint32_t id, const model& m,
                     const std::string& what)
   {
      auto fail = [&](const std::string& why)
      { throw std::runtime_error("C++ reads something else (" + what + "): " + why); };
      const auto  hv_it = l.hashed_values.find({is_tree, id});
      auto        it    = m.begin();
      for (bool ok = c.seek_begin(); ok; ok = c.next(), ++it)
      {
         if (it == m.end())
            fail("the store has more keys than expected, first " + hex(c.key()));
         if (std::string(c.key()) != it->first)
            fail("found key " + hex(c.key()) + " where " + hex(it->first) + " was expected");
         switch (it->second.kind)
         {
            case value::bytes:
            {
               auto v = c.template value<std::string>();
               if (!v)
                  fail("no plain value at " + hex(it->first));
               const hashed* h = nullptr;
               if (hv_it != l.hashed_values.end())
                  if (auto f = hv_it->second.find(it->first); f != hv_it->second.end())
                     h = &f->second;
               if (h ? (v->size() != h->len || fnv1a(*v) != h->hash) : *v != it->second.data)
                  fail("value of " + hex(it->first));
               break;
            }
            case value::typed:
            {
               bool same = false;
               c.value_any([&](uint16_t t, std::string_view tok)
                           { same = t == it->second.typenum && tok == it->second.data; });
               if (!same)
                  fail("typed value of " + hex(it->first));
               break;
            }
            case value::subtree:
               if (!c.is_subtree())
                  fail("not a subtree: " + hex(it->first));
               check_loaded(c.subtree_cursor(), l, true, it->second.tree_id,
                            l.e.trees.at(it->second.tree_id),
                            what + " subtree " + std::to_string(it->second.tree_id));
               break;
         }
      }
      if (it != m.end())
         fail("the store ends before " + hex(it->first));
   }
   template <class Session>
   void check_store(Session& rs, const loaded& l, const std::string& when)
   {
      // every root: those the file lists must match, the others must be empty
      for (uint32_t idx = 0; idx < 1024; ++idx)
      {
         auto r = l.e.roots.find(idx);
         if (r == l.e.roots.end())
         {
            auto c = rs->create_cursor(idx);
            if (c.seek_begin())
               throw std::runtime_error(when + ": root " + std::to_string(idx) +
                                        " holds keys and the expected file does not list it");
            continue;
         }
         check_loaded(rs->create_cursor(idx), l, false, idx, r->second,
                      when + ", root " + std::to_string(idx));
         auto c = rs->create_cursor(idx);
         for (const auto& [k, v] : r->second)
            if (v.kind == value::bytes && !c.template get<std::string>(k))
               throw std::runtime_error(when + ": get misses " + hex(k));
         if (auto a = l.e.absent.find(idx); a != l.e.absent.end())
            for (const auto& k : a->second)
               if (c.template get<std::string>(k))
                  throw std::runtime_error(when + ": get finds the absent key " + hex(k));
      }
   }
   int verify_foreign(const fs::path& dir, const fs::path& expected_file,
                      sal::recovery_mode recovery = sal::recovery_mode::full_verify,
                      bool               recover  = true)
   {
      const char* name =
          recovery == sal::recovery_mode::power_loss ? "power-loss recovery" : "full_verify";
      const loaded l = read_expected(expected_file);
      if (!database::closed_cleanly(dir))
         throw std::runtime_error("the store was not closed cleanly");
      uint64_t before = 0, after = 0;
      {
         auto db = database::open(dir, psitri::open_mode::read_only);
         before  = db->underlying_allocator().total_allocated_objects();
         auto rs = db->start_read_session();
         check_store(rs, l, "as written");
      }
      if (!recover)
      {
         // (read-only: nothing in the store was changed, and the next owner finds the
         // control blocks, the free maps and the segment metadata as its writer left them)
         std::printf("objects %llu %llu\n", (unsigned long long)before,
                     (unsigned long long)before);
         return 0;
      }
      {
         engine::config cfg;
         // (power-loss recovery keeps only what a commit flushed, which it takes
         // every commit to have synced: the store is opened as a durable one)
         if (recovery == sal::recovery_mode::power_loss)
            cfg.sync_mode = sal::sync_type::fsync;
         read_cache_config(cfg);
         auto db = database::open(dir, psitri::open_mode::open_existing, cfg, recovery);
         read_cache_opened(*db);
         if (db->recovery_performed() != recovery)
            throw std::runtime_error(std::string(name) + " did not run");
         {
            auto rs = db->start_read_session();
            check_store(rs, l, std::string("after ") + name);
         }
         db->wait_for_compactor();
         after = db->underlying_allocator().total_allocated_objects();
      }
      std::printf("objects %llu %llu\n", (unsigned long long)before, (unsigned long long)after);
      if (before != after)
         throw std::runtime_error(
             "the store had " + std::to_string(before) + " objects allocated and " +
             std::to_string(after) + " are reachable from its roots (" +
             (before > after ? "objects were leaked" : "reference counts were short") + ")");
      // and once more as the recovery left it, read-only
      {
         auto db = database::open(dir, psitri::open_mode::read_only);
         auto rs = db->start_read_session();
         check_store(rs, l, std::string("after ") + name + ", reopened");
      }
      return 0;
   }

   // Random upserts and removes on every root the expected file lists (and one it may
   // not), through the C++ writer, on a store somebody else may have written.
   int continue_store(const fs::path& dir, uint64_t seed)
   {
      loaded l = read_expected(dir / "expected.txt");
      rng    r(seed * 7919ull + 0xC0FFEEull + l.seed);
      // values known only by hash cannot be carried over unless they are read back
      {
         auto db = database::open(dir / "db", psitri::open_mode::read_only);
         auto rs = db->start_read_session();
         for (auto& [where, values] : l.hashed_values)
         {
            if (where.first)
               continue;  // (a subtree's large values are left as they are: see below)
            auto c = rs->create_cursor(where.second);
            for (auto& [k, h] : values)
            {
               auto v = c.template get<std::string>(k);
               if (!v || v->size() != h.len || fnv1a(*v) != h.hash)
                  throw std::runtime_error("continue: cannot read back " + hex(k));
               l.e.roots[where.second][k].data = std::move(*v);
            }
         }
      }
      bool tree_hashes = false;
      for (auto& [where, values] : l.hashed_values)
         tree_hashes |= where.first && !values.empty();
      if (tree_hashes)
         throw std::runtime_error("continue: a subtree holds a value listed by hash only");
      {
         store st(dir / "db");
         std::vector<uint32_t> roots;
         for (auto& [idx, m] : l.e.roots)
            roots.push_back(idx);
         const uint32_t extra = uint32_t(600 + r.below(300));
         if (!l.e.roots.count(extra))
            roots.push_back(extra);
         for (uint32_t idx : roots)
         {
            model& m = l.e.roots[idx];
            std::vector<std::string> keys;
            for (auto& kv : m)
               keys.push_back(kv.first);
            const int commits = 1 + int(r.below(3));
            for (int c = 0; c < commits; ++c)
            {
               batch     b(st, idx, m);
               const int ops = int(200 + r.below(1500));
               for (int i = 0; i < ops; ++i)
               {
                  std::string k;
                  const auto  pick = r.below(10);
                  if (!keys.empty() && pick < 6)
                  {
                     k = keys[r.below(keys.size())];
                     if (pick >= 4)
                     {  // a neighbour of an existing key
                        if (r.below(2) && !k.empty())
                           k.pop_back();
                        k += r.bytes(r.below(6));
                        if (k.size() > 1024)
                           k.resize(1024);
                     }
                  }
                  else
                     k = pick == 9 ? r.text(r.below(40), 3) : r.bytes(mixed_key_len(r));
                  auto have = m.find(k);
                  if (have != m.end() && r.below(3) == 0)
                  {
                     b.del(k);
                     continue;
                  }
                  if (have != m.end() && have->second.kind != value::bytes)
                     continue;  // subtrees and typed values are replaced by nobody here
                  size_t vlen = r.below(120);
                  if (const auto big = r.below(1000); big < 20)
                     vlen = 129 + r.below(4000);
                  else if (big == 20)
                     vlen = 70000 + r.below(300000);
                  else if (big == 21 && i % 7 == 0)
                     vlen = 2 * 1024 * 1024 + r.below(1024 * 1024);
                  b.put(k, r.bytes(vlen));
                  keys.push_back(k);
               }
               b.commit();
            }
         }
         st.close();
      }
      l.e.absent.clear();
      for (auto& [idx, m] : l.e.roots)
         add_absent(l.e, idx, r);
      if (!database::closed_cleanly(dir / "db"))
         throw std::runtime_error("the database was not closed cleanly");
      verify(dir / "db", l.e);
      fs::remove(dir / "expected.txt");
      write_expected(dir / "expected.txt", l.shape, l.seed, l.e);
      return 0;
   }

   // Smoke timing of the write path: n inserts of 8-byte big-endian keys in a random
   // order with 24-byte values, committed every 10,000, then n point reads.
   int bench_write(const fs::path& dir, uint64_t n)
   {
      fs::remove_all(dir / "db");
      fs::create_directories(dir);
      rng                   r(42);
      std::vector<uint64_t> order(n);
      for (uint64_t i = 0; i < n; ++i)
         order[i] = i * 0x9E3779B97F4A7C15ull;
      for (uint64_t i = n; i > 1; --i)
         std::swap(order[i - 1], order[r.below(i)]);
      const std::string val(24, 'v');
      store             st(dir / "db");
      auto              t0 = std::chrono::steady_clock::now();
      for (uint64_t at = 0; at < n;)
      {
         auto           tx   = st.ws->start_transaction(0);
         const uint64_t stop = std::min(n, at + 10000);
         for (; at < stop; ++at)
            tx.upsert(be64(order[at]), val);
         tx.commit();
      }
      auto t1 = std::chrono::steady_clock::now();
      uint64_t found = 0;
      {
         auto tx = st.ws->start_transaction(0);
         for (uint64_t i = 0; i < n; ++i)
            found += tx.get<std::string>(be64(order[(i * 7919) % n])).has_value();
         tx.abort();
      }
      auto t2  = std::chrono::steady_clock::now();
      auto sec = [](auto a, auto b) { return std::chrono::duration<double>(b - a).count(); };
      std::printf("cpp write: %llu inserts in %.3f s (%.0f/s), %llu gets in %.3f s (%.0f/s), found %llu\n",
                  (unsigned long long)n, sec(t0, t1), double(n) / sec(t0, t1),
                  (unsigned long long)n, sec(t1, t2), double(n) / sec(t1, t2),
                  (unsigned long long)found);
      st.close();
      return 0;
   }

   // ── crash and recovery (rust/sal_art_ref/tests/crash.rs) ──────────────────────
   //
   // The crash workload is one deterministic stream of transactions on root 0, a function
   // of the seed alone, written the same way in the Rust test (`CrashWorkload`): the test
   // replays it to know what the store must hold after any number of commits.
   //
   //   per transaction:  n = 1 + below(30) operations, then abort if below(10) == 0
   //   per operation:    kind = below(100)
   //                     kind < 72: upsert(key, bytes(below(big) == 0 ? 2000 + below(4000)
   //                                                                  : below(100)))
   //                                with big = 4 for an even seed (megabytes a second:
   //                                segments fill, the compactor works), else 50
   //                     else:      remove(key)
   //   key:              below(8) < 7 ? be32(below(20000))
   //                                  : 'L' x (150 + below(200)) + be32(below(300))
   struct crash_workload
   {
      rng      r;
      uint64_t big;
      explicit crash_workload(uint64_t seed) : r(seed), big(seed % 2 == 0 ? 4 : 50) {}
      static std::string be32(uint32_t v)
      {
         std::string k(4, '\0');
         for (int i = 0; i < 4; ++i)
            k[i] = char(v >> (8 * (3 - i)));
         return k;
      }
      std::string key()
      {
         if (r.below(8) < 7)
            return be32(uint32_t(r.below(20000)));
         std::string k(150 + r.below(200), 'L');
         return k + be32(uint32_t(r.below(300)));
      }
      // One transaction: its operations are applied through `put` and `del`. Returns
      // whether it commits.
      template <typename Put, typename Del>
      bool transaction(Put&& put, Del&& del)
      {
         const uint64_t n = 1 + r.below(30);
         for (uint64_t i = 0; i < n; ++i)
         {
            if (r.below(100) < 72)
            {
               std::string       k    = key();
               const uint64_t    vlen = r.below(big) == 0 ? 2000 + r.below(4000) : r.below(100);
               const std::string v    = r.bytes(vlen);
               put(k, v);
            }
            else
               del(key());
         }
         return r.below(10) != 0;
      }
   };

   // `--crash-writer <dir> <seed> <sync> <commits>`: creates <dir>/db and runs the crash
   // workload until it is killed (or <commits> commits were made: it then closes
   // cleanly). After each commit returns, its number is appended to <dir>/acked.log and
   // the log is fsynced: a number in the log is a commit the writer was told is done.
   int crash_writer(const fs::path& dir, uint64_t seed, const std::string& sync, uint64_t commits)
   {
      fs::create_directories(dir);
      engine::config cfg;
      cfg.sync_mode = sync == "fsync"  ? sal::sync_type::fsync
                      : sync == "msync" ? sal::sync_type::msync_sync
                                        : sal::sync_type::none;
      const int log = ::open((dir / "acked.log").c_str(), O_WRONLY | O_CREAT | O_APPEND, 0644);
      if (log < 0)
         throw std::runtime_error("cannot open acked.log");
      auto           db = database::open(dir / "db", psitri::open_mode::create_or_open, cfg);
      auto           ws = db->start_write_session();
      crash_workload w(seed);
      // a store that is being continued: the stream is replayed up to its last commit
      // (not needed by the tests, which start from nothing)
      uint64_t done = 0;
      while (done < commits)
      {
         auto tx = ws->start_transaction(0);
         const bool commit = w.transaction(
             [&](const std::string& k, const std::string& v) { tx.upsert(k, v); },
             [&](const std::string& k) { (void)tx.remove(k); });
         if (!commit)
         {
            tx.abort();
            continue;
         }
         tx.commit();
         ++done;
         char       line[32];
         const int  n = std::snprintf(line, sizeof(line), "%llu\n", (unsigned long long)done);
         if (::write(log, line, size_t(n)) != n || ::fsync(log) != 0)
            throw std::runtime_error("cannot write acked.log");
      }
      ::close(log);
      ws.reset();
      db.reset();
      return 0;
   }

   // `--recover <db> <expected file> <mode>`: opens a store read-write, running the
   // recovery <mode> names ("auto": what the shutdown record and the configuration say;
   // "app_crash", "power_loss", "full_verify"), checks every root against the expected
   // file, and closes cleanly. Prints "recovered <mode> objects <allocated>". <sync>
   // is the store's sync mode ("fsync" makes a power-loss recovery keep only what a
   // commit flushed).
   int recover_foreign(const fs::path& dir, const fs::path& expected_file,
                       const std::string& mode, const std::string& sync)
   {
      const loaded   l = read_expected(expected_file);
      engine::config cfg;
      cfg.sync_mode = sync == "fsync" ? sal::sync_type::fsync : sal::sync_type::none;
      const auto requested = mode == "app_crash"     ? sal::recovery_mode::app_crash
                             : mode == "power_loss"  ? sal::recovery_mode::power_loss
                             : mode == "full_verify" ? sal::recovery_mode::full_verify
                                                     : sal::recovery_mode::none;
      const bool was_clean = database::closed_cleanly(dir);
      uint64_t   objects   = 0;
      const char* ran      = "none";
      {
         auto db = database::open(dir, psitri::open_mode::open_existing, cfg, requested);
         switch (db->recovery_performed())
         {
            case sal::recovery_mode::none:             ran = "none"; break;
            case sal::recovery_mode::deferred_cleanup: ran = "deferred_cleanup"; break;
            case sal::recovery_mode::app_crash:        ran = "app_crash"; break;
            case sal::recovery_mode::power_loss:       ran = "power_loss"; break;
            case sal::recovery_mode::full_verify:      ran = "full_verify"; break;
         }
         {
            auto rs = db->start_read_session();
            check_store(rs, l, std::string("after recovery (") + ran + ")");
         }
         db->wait_for_compactor();
         objects = db->underlying_allocator().total_allocated_objects();
      }
      std::printf("recovered %s objects %llu was_clean %d\n", ran, (unsigned long long)objects,
                  int(was_clean));
      if (!database::closed_cleanly(dir))
         throw std::runtime_error("the store was not closed cleanly after recovery");
      return 0;
   }

   // ── limits (rust/psitri/tests/limits.rs) ───────────────────────────────────────
   //
   // What psitri::storage_full and database::usage() say, for the Rust port's public
   // interface to be held against: the same workload is run there on a store of its own,
   // and each store is then read by the other side.
   const char* bound_name(sal::storage_full::bound b)
   {
      return b == sal::storage_full::bound::disk_space ? "disk_space" : "configured_size";
   }
   void print_usage(const sal::storage_usage& u)
   {
      std::printf(
          "usage size_bytes %llu limit_bytes %llu max_database_size %llu min_free_disk_space %llu "
          "disk_free_bytes %llu disk_free_known %d bound %s cannot_grow %d "
          "last_reservation_error %d blocks_reserved %d available_segments %lld "
          "promised_segments %lld ordinary_segments_left %llu reserve_segments %u "
          "growable_segments %llu address_space_bytes %llu segment_bytes %llu store_bytes %llu\n",
          (unsigned long long)u.size_bytes, (unsigned long long)u.limit_bytes,
          (unsigned long long)u.max_database_size, (unsigned long long)u.min_free_disk_space,
          (unsigned long long)u.disk_free_bytes, int(u.disk_free_known), bound_name(u.bound),
          int(u.cannot_grow), u.last_reservation_error, int(u.blocks_reserved),
          (long long)u.available_segments, (long long)u.promised_segments,
          (unsigned long long)u.ordinary_segments_left, unsigned(u.reserve_segments),
          (unsigned long long)u.growable_segments, (unsigned long long)u.address_space_bytes,
          (unsigned long long)u.segment_bytes, (unsigned long long)u.store_bytes);
   }
   // The value of the n-th key of the fill workload (the Rust test builds the same).
   std::string fill_value(uint32_t n, size_t size)
   {
      std::string v(size, '\0');
      for (size_t i = 0; i < size; ++i)
         v[i] = char(uint8_t(n * 31u + uint32_t(i) * 7u));
      return v;
   }
   // --usage <db> <ro|rw> <max_database_size> <min_free_disk_space>: open (read-only, or
   // read-write with these limits) and print usage().
   int usage_of(const fs::path& dir, const std::string& how, int64_t max_size, int64_t min_free)
   {
      engine::config cfg;
      cfg.max_database_size   = max_size;
      cfg.min_free_disk_space = min_free;
      auto db = database::open(
          dir, how == "ro" ? psitri::open_mode::read_only : psitri::open_mode::open_existing, cfg);
      print_usage(db->usage());
      return 0;
   }
   // --health <db> <ro|rw>: open (read-only, or read-write) and print database::health()
   // as `name=value` lines, then the segment map as `seg <n> <flags> <freed> <vage>`:
   // what the Rust port's health figures of the same store are compared with.
   int health_of(const fs::path& dir, const std::string& how)
   {
      auto db = database::open(
          dir, how == "ro" ? psitri::open_mode::read_only : psitri::open_mode::open_existing);
      const sal::store_health h = db->health();
      std::printf("store_bytes=%llu\n", (unsigned long long)h.store_bytes);
      std::printf("limit_bytes=%llu\n", (unsigned long long)h.limit_bytes);
      std::printf("limit_kind=%u\n", unsigned(h.limit_kind));
      std::printf("cannot_grow=%u\n", unsigned(h.cannot_grow));
      std::printf("compactor_running=%u\n", unsigned(h.compactor_running));
      std::printf("prior_shutdown=%u\n", unsigned(h.prior_shutdown));
      std::printf("segment_count=%u\n", h.segment_count);
      std::printf("segments_free=%u\n", h.segments_free);
      std::printf("segments_active=%u\n", h.segments_active);
      std::printf("segments_read_only=%u\n", h.segments_read_only);
      std::printf("segments_pending=%u\n", h.segments_pending);
      std::printf("segments_queued=%u\n", h.segments_queued);
      std::printf("segments_pinned=%u\n", h.segments_pinned);
      std::printf("segments_compactable=%u\n", h.segments_compactable);
      std::printf("reclaimable_bytes=%llu\n", (unsigned long long)h.reclaimable_bytes);
      std::printf("oldest_reader_lag=%u\n", h.oldest_reader_lag);
      std::printf("sessions=%u\n", h.sessions);
      std::printf("recycled_queue_depth=%u\n", h.recycled_queue_depth);
      std::printf("control_block_zones=%u\n", h.control_block_zones);
      std::printf("compactor_last_alive_ms=%lld\n", (long long)h.compactor_last_alive_ms);
      std::printf("bytes_written=%llu\n", (unsigned long long)h.bytes_written);
      std::printf("mlock_failures=%llu\n", (unsigned long long)h.mlock_failures);
      std::printf("cache_difficulty=%llu\n", (unsigned long long)h.cache_difficulty);
      std::printf("segment_bytes=%llu\n", (unsigned long long)h.segment_bytes);
      std::printf("compact_unpinned_threshold_bytes=%llu\n",
                  (unsigned long long)h.compact_unpinned_threshold_bytes);
      std::printf("compact_pinned_threshold_bytes=%llu\n",
                  (unsigned long long)h.compact_pinned_threshold_bytes);
      std::printf("address_space_asked_bytes=%llu\n",
                  (unsigned long long)h.address_space_asked_bytes);
      std::printf("address_space_granted_bytes=%llu\n",
                  (unsigned long long)h.address_space_granted_bytes);
      std::printf("compactor_bytes_copied=%llu\n", (unsigned long long)h.compactor_bytes_copied);
      std::printf("syncs=%llu\n", (unsigned long long)h.syncs);
      std::printf("sync_padding_bytes=%llu\n", (unsigned long long)h.sync_padding_bytes);
      std::printf("max_database_size_bytes=%llu\n",
                  (unsigned long long)h.max_database_size_bytes);
      for (size_t i = 0; i < h.operations.size(); ++i)
         std::printf("op.%s=%llu\n", std::string(sal::mapped_memory::session_operation_names[i]).c_str(),
                     (unsigned long long)h.operations[i]);
      std::vector<sal::segment_health> map(h.segment_count);
      const uint32_t n = db->health_segments(map.data(), uint32_t(map.size()));
      for (uint32_t i = 0; i < n; ++i)
         std::printf("seg %u %u %u %llu\n", i, map[i].flags, map[i].freed,
                     (unsigned long long)map[i].vage);
      return 0;
   }
   // --fill <dir> <max_database_size> <min_free_disk_space> <value size>: a new store
   // <dir>/db with these limits; keys 0, 1, 2, ... (4 bytes big-endian) with values of
   // that size are written to root 0, a commit after every fourth, until a write is
   // refused. Prints the refusal's fields, how many values were written, and usage();
   // what was written is committed and the store closed.
   int fill_until_full(const fs::path& dir, int64_t max_size, int64_t min_free, size_t value_size)
   {
      fs::remove_all(dir / "db");
      fs::create_directories(dir);
      engine::config cfg;
      cfg.max_database_size   = max_size;
      cfg.min_free_disk_space = min_free;
      auto     db      = database::open(dir / "db", psitri::open_mode::create_only, cfg);
      auto     ws      = db->start_write_session();
      uint32_t written = 0;
      bool     full    = false;
      while (!full)
      {
         auto tx = ws->start_transaction(0);
         for (int i = 0; i < 4 && !full; ++i)
         {
            try
            {
               char key[4] = {char(written >> 24), char(written >> 16), char(written >> 8),
                              char(written)};
               tx.upsert(std::string_view(key, 4), fill_value(written, value_size));
               ++written;
            }
            catch (const psitri::storage_full& e)
            {
               full = true;
               std::printf("full which %s limit_bytes %llu size_bytes %llu disk_free_bytes %llu "
                           "disk_margin_bytes %llu os_error %d written %u\n",
                           bound_name(e.which), (unsigned long long)e.limit_bytes,
                           (unsigned long long)e.size_bytes, (unsigned long long)e.disk_free_bytes,
                           (unsigned long long)e.disk_margin_bytes, e.os_error, written);
            }
            if (written > 100000)
               throw std::runtime_error("the store never filled");
         }
         tx.commit();
      }
      print_usage(db->usage());
      return 0;
   }

   // What `new (zeroed memory) allocator_state()` leaves that is not zero: the initial
   // content of a `header` file, as runs of "<offset> <hex bytes>". The Rust allocator
   // builds the same bytes when it creates a store (rust/sal/src/mapped_memory).
   int fresh_header()
   {
      using state      = sal::mapped_memory::allocator_state;
      const size_t n   = sizeof(state);
      auto*        mem = static_cast<unsigned char*>(std::calloc(n + 128, 1));
      auto*        at  = mem + ((128 - (reinterpret_cast<uintptr_t>(mem) & 127)) & 127);
      new (at) state();
      std::printf("size %zu\n", n);
      for (size_t i = 0; i < n;)
      {
         if (at[i] == 0)
         {
            ++i;
            continue;
         }
         size_t j = i;
         while (j < n && j - i < 64 && at[j] != 0)
            ++j;
         std::printf("%zu ", i);
         for (size_t k = i; k < j; ++k)
            std::printf("%02x", at[k]);
         std::printf("\n");
         i = j;
      }
      std::free(mem);
      return 0;
   }

   int bench_get(const fs::path& dir, uint64_t n)
   {
      auto                     db = database::open(dir / "db", psitri::open_mode::read_only);
      auto                     rs = db->start_read_session();
      auto                     c  = rs->create_cursor(0);
      std::vector<std::string> keys;
      for (bool ok = c.seek_begin(); ok; ok = c.next())
         keys.emplace_back(c.key());
      if (keys.empty())
      {
         std::fprintf(stderr, "root 0 is empty\n");
         return 2;
      }
      rng                   r(42);
      std::vector<uint32_t> order(n);
      for (auto& o : order)
         o = uint32_t(r.below(keys.size()));
      uint64_t bytes = 0;
      for (int pass = 0; pass < 3; ++pass)
      {
         bytes            = 0;
         const auto start = std::chrono::steady_clock::now();
         for (uint32_t o : order)
            c.get(keys[o], [&](std::string_view v) { bytes += v.size(); });
         const auto ns = std::chrono::duration_cast<std::chrono::nanoseconds>(
                             std::chrono::steady_clock::now() - start)
                             .count();
         std::printf("cpp get pass %d: %llu keys, %llu reads, %.1f ns/op, %llu value bytes\n", pass,
                     (unsigned long long)keys.size(), (unsigned long long)n, double(ns) / double(n),
                     (unsigned long long)bytes);
      }
      return 0;
   }
}  // namespace

int main(int argc, char** argv)
{
   try
   {
      if (argc == 2 && std::string(argv[1]) == "--shapes")
      {
         for (const auto& s : shapes)
            std::printf("%s\n", s.name);
         return 0;
      }
      if (argc == 4 && std::string(argv[1]) == "--bench-get")
         return bench_get(argv[2], std::stoull(argv[3]));
      if (argc == 2 && std::string(argv[1]) == "--fresh-header")
         return fresh_header();
      if (argc == 4 && std::string(argv[1]) == "--verify")
         return verify_foreign(argv[2], argv[3]);
      if (argc == 4 && std::string(argv[1]) == "--check")
         return verify_foreign(argv[2], argv[3], sal::recovery_mode::none, false);
      if (argc == 4 && std::string(argv[1]) == "--verify-power-loss")
         return verify_foreign(argv[2], argv[3], sal::recovery_mode::power_loss);
      if (argc == 4 && std::string(argv[1]) == "--continue")
         return continue_store(argv[2], std::stoull(argv[3]));
      if (argc == 4 && std::string(argv[1]) == "--bench-write")
         return bench_write(argv[2], std::stoull(argv[3]));
      if (argc == 6 && std::string(argv[1]) == "--crash-writer")
         return crash_writer(argv[2], std::stoull(argv[3]), argv[4], std::stoull(argv[5]));
      if (argc == 6 && std::string(argv[1]) == "--recover")
         return recover_foreign(argv[2], argv[3], argv[4], argv[5]);
      if (argc == 6 && std::string(argv[1]) == "--usage")
         return usage_of(argv[2], argv[3], std::stoll(argv[4]), std::stoll(argv[5]));
      if (argc == 4 && std::string(argv[1]) == "--health")
         return health_of(argv[2], argv[3]);
      if (argc == 6 && std::string(argv[1]) == "--fill")
         return fill_until_full(argv[2], std::stoll(argv[3]), std::stoll(argv[4]),
                                std::stoull(argv[5]));
      if (argc == 5 && std::string(argv[1]) == "--delta-script")
         return delta_script::run(argv[2], std::stoull(argv[3]), std::stoull(argv[4]));
      if (argc != 4)
      {
         std::fprintf(stderr,
                      "usage: %s <dir> <seed> <shape>\n       %s --shapes\n"
                      "       %s --bench-get <dir> <reads>\n"
                      "       %s --verify[-power-loss] <db> <expected file>\n"
                      "       %s --check <db> <expected file>\n"
                      "       %s --continue <dir> <seed>\n"
                      "       %s --bench-write <dir> <inserts>\n",
                      argv[0], argv[0], argv[0], argv[0], argv[0], argv[0], argv[0]);
         return 2;
      }
      const fs::path    dir   = argv[1];
      const uint64_t    seed  = std::stoull(argv[2]);
      const std::string shape = argv[3];
      const shape_entry* which = nullptr;
      for (const auto& s : shapes)
         if (shape == s.name)
            which = &s;
      if (!which)
      {
         std::fprintf(stderr, "unknown shape %s\n", shape.c_str());
         return 2;
      }
      fs::create_directories(dir);
      fs::remove_all(dir / "db");
      fs::remove(dir / "expected.txt");
      expected e;
      rng      r(seed * 1000003ull + fnv1a(shape));
      {
         store st(dir / "db");
         which->fn(st, e, r);
         st.close();
      }
      for (auto& [idx, m] : e.roots)
         add_absent(e, idx, r);
      if (!database::closed_cleanly(dir / "db"))
         throw std::runtime_error("the database was not closed cleanly");
      verify(dir / "db", e);
      // written last: its presence says the directory is complete
      write_expected(dir / "expected.txt", shape, seed, e);
      return 0;
   }
   catch (const std::exception& ex)
   {
      std::fprintf(stderr, "psitri_interop_gen: %s\n", ex.what());
      return 3;
   }
}
