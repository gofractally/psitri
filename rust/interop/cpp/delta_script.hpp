// psitri_interop_gen --delta-script <dir> <seed> <ops>
//
// Replays a sequence of operations on psitri::delta_transaction<big_engine>, decided
// by a seed, and prints the result of every read and, at the end, the committed
// state. The Rust test rust/psitri/tests/delta_interop.rs makes the same sequence
// from the same seed, replays it through DeltaTransaction<BigEngine> and requires
// the same text, line for line.
//
// The sequence: upserts (some with a key over the limit, which is refused), removes,
// point reads, lower_bound / upper_bound followed by steps in both directions (also
// past either end), range removes of every kind (both bounds, wide and narrow, which goes to the
// engine's transaction when no savepoint is open; an empty lower bound; "to the end"
// with above_every_key; an empty upper bound; an inverted range), savepoints saved,
// rolled back, released and closed out of order (refused), scans in both directions,
// changed_keys, commits and aborts (each followed by a scan of the committed root and
// a new transaction), a cursor held across later writes, and a point read through a
// positioned cursor followed by a step.
//
// Both sides draw from the same generator (splitmix64) in the same order; every draw
// is a statement of its own so that no order of evaluation is left to the compiler.
//
// Kept apart from psitri_interop_gen.cpp so that modes added there by others do not
// meet this one in a merge.
#pragma once
#include <psitri/api.hpp>
#include <psitri/transactions.hpp>

#include <cstdint>
#include <cstdio>
#include <filesystem>
#include <optional>
#include <stdexcept>
#include <string>
#include <string_view>
#include <vector>

namespace delta_script
{
   struct splitmix
   {
      uint64_t s;
      uint64_t next()
      {
         uint64_t z = (s += 0x9E3779B97F4A7C15ull);
         z          = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9ull;
         z          = (z ^ (z >> 27)) * 0x94D049BB133111EBull;
         return z ^ (z >> 31);
      }
      uint64_t below(uint64_t n) { return next() % n; }
   };

   inline std::string key(splitmix& r)
   {
      static const std::string prefixes[] = {"", "a", "a/", "ab", "b/", "b/x/", "zz", "\xff\xff"};
      const uint64_t           p          = r.below(8);
      std::string              k          = prefixes[p];
      const uint64_t           n          = r.below(400);
      if (n < 360)
         k += std::to_string(n);
      const uint64_t zero = r.below(9);
      if (zero == 0)
         k.push_back('\0');
      const uint64_t lengthen = r.below(50);
      if (lengthen == 0)
      {
         const uint64_t extra = 200 + r.below(800);
         k.append(extra, 'k');
      }
      return k;
   }
   inline std::string value(splitmix& r)
   {
      const uint64_t kind = r.below(5);
      uint64_t       len;
      if (kind == 0)
         len = 300 + r.below(400);
      else
         len = r.below(12);
      const uint64_t large = r.below(200);
      if (large == 0)
         len = 70000 + r.below(5000) * 13;
      const char  fill = char('A' + r.below(26));
      std::string v(len, fill);
      for (size_t i = 0; i < v.size(); i += 97)
         v[i] = char('a' + (i / 97) % 26);
      return v;
   }

   inline constexpr uint64_t fnv_offset = 14695981039346656037ull;
   inline void               mix(uint64_t& h, std::string_view bytes)
   {
      auto byte = [&](unsigned char b)
      {
         h ^= b;
         h *= 1099511628211ull;
      };
      const uint32_t n = uint32_t(bytes.size());
      for (int i = 0; i < 4; ++i)
         byte((unsigned char)(n >> (8 * i)));
      for (char c : bytes)
         byte((unsigned char)c);
   }
   inline std::string K(std::string_view key)
   {
      if (key.empty())
         return "-";
      if (key.size() > 40)
      {
         // a long key: its length and hash
         uint64_t h = fnv_offset;
         mix(h, key);
         char buffer[64];
         std::snprintf(buffer, sizeof(buffer), "L%zu:%016llx", key.size(), (unsigned long long)h);
         return buffer;
      }
      static const char* digits = "0123456789abcdef";
      std::string        out;
      for (unsigned char c : key)
      {
         out.push_back(digits[c >> 4]);
         out.push_back(digits[c & 15]);
      }
      return out;
   }
   inline std::string V(std::string_view value)
   {
      uint64_t h = fnv_offset;
      mix(h, value);
      char buffer[64];
      std::snprintf(buffer, sizeof(buffer), "%zu:%016llx", value.size(), (unsigned long long)h);
      return buffer;
   }

   // Where a cursor is, and what it shows there.
   template <class Cursor>
   std::string at(Cursor& c)
   {
      if (c.is_end())
         return "end";
      if (c.is_rend())
         return "rend";
      std::string out = "k=" + K(c.key()) + " v=";
      std::string v   = "!";
      c.get_value([&](std::string_view bytes) { v = V(bytes); });
      return out + v;
   }
   template <class Cursor>
   std::string scan(Cursor& c, bool forward)
   {
      uint64_t h     = fnv_offset;
      uint64_t count = 0;
      for (bool more = forward ? c.seek_begin() : c.seek_last(); more;
           more      = forward ? c.next() : c.prev())
      {
         mix(h, c.key());
         c.get_value([&](std::string_view bytes) { mix(h, bytes); });
         ++count;
      }
      char buffer[64];
      std::snprintf(buffer, sizeof(buffer), "%llu %016llx", (unsigned long long)count,
                    (unsigned long long)h);
      return buffer;
   }

   inline int run(const std::filesystem::path& dir, uint64_t seed, uint64_t ops)
   {
      using E  = psitri::big_engine;
      using tx_type = psitri::delta_transaction<E>;
      std::filesystem::create_directories(dir);
      std::filesystem::remove_all(dir / "db");
      E::config cfg;
      cfg.sync_mode = psitri::sync_mode::none;
      auto db       = E::database::open(dir / "db", psitri::open_mode::create_only, cfg);
      auto ws       = db->start_write_session();
      const uint32_t root = 2;
      splitmix       r{seed};
      std::optional<tx_type>          tx;
      std::vector<tx_type::savepoint> saved;
      tx.emplace(*ws, root);
      auto committed = [&]
      {
         auto c = ws->get_root(root).snapshot_cursor();
         std::printf("root %s\n", scan(c, true).c_str());
      };
      std::printf("delta-script seed %llu ops %llu\n", (unsigned long long)seed,
                  (unsigned long long)ops);
      for (uint64_t i = 0; i < ops; ++i)
      {
         const uint64_t op = r.below(100);
         std::string    k  = key(r);
         if (op < 30)
         {
            const std::string v    = value(r);
            const uint64_t    over = r.below(300);
            if (over == 0)
            {
               const uint64_t extra = r.below(10);
               k.assign(1025 + extra, 'K');
            }
            try
            {
               tx->upsert(k, v);
               std::printf("up %s %s\n", K(k).c_str(), V(v).c_str());
            }
            catch (const std::invalid_argument&)
            {
               std::printf("up E %zu\n", k.size());
            }
         }
         else if (op < 42)
         {
            const int rc = tx->remove(k);
            std::printf("rm %s %d\n", K(k).c_str(), rc);
         }
         else if (op < 52)
         {
            std::string out   = "-";
            const bool  found = tx->get(k, [&](std::string_view v) { out = V(v); });
            std::printf("get %s %d %s\n", K(k).c_str(), int(found), out.c_str());
         }
         else if (op < 62)
         {
            auto       c     = tx->snapshot_cursor();
            const bool lower = op < 58;
            bool       ok    = lower ? c.lower_bound(k) : c.upper_bound(k);
            std::printf("%s %s %d %s", lower ? "lb" : "ub", K(k).c_str(), int(ok), at(c).c_str());
            const uint64_t steps = r.below(5);
            for (uint64_t s = 0; s < steps; ++s)
            {
               const uint64_t forward = r.below(2);
               ok                     = forward ? c.next() : c.prev();
               std::printf(" | %s %d %s", forward ? "n" : "p", int(ok), at(c).c_str());
            }
            std::printf("\n");
         }
         else if (op < 70)
         {
            // 0..51: both bounds (fifteen in sixteen of them a narrow range just above `lo`);
            // 52: from the beginning; 53: to the end (these two empty about half the
            // tree, so they are rare); 54..58: an empty upper bound; 59..63: inverted
            // (or empty)
            const uint64_t variant = r.below(64);
            std::string    lo      = k;
            std::string    hi      = key(r);
            bool           to_end  = false;
            if (variant < 52)
            {
               const uint64_t narrow = r.below(16);
               if (narrow != 0)
               {
                  const uint64_t digit = r.below(10);
                  hi                   = lo;
                  hi.push_back(char('0' + digit));
               }
               if (hi < lo)
                  std::swap(lo, hi);
            }
            else if (variant == 52)
               lo.clear();
            else if (variant == 53)
               to_end = true;
            else if (variant < 59)
               hi.clear();
            else if (lo < hi)
               std::swap(lo, hi);
            const uint64_t count =
                tx->remove_range(lo, to_end ? psitri::above_every_key : std::string_view(hi));
            std::printf("rr %llu %s %s %llu\n", (unsigned long long)variant, K(lo).c_str(),
                        to_end ? "MAX" : K(hi).c_str(), (unsigned long long)count);
         }
         else if (op < 76)
         {
            if (saved.size() < 4)
            {
               saved.push_back(tx->save());
               std::printf("save %zu\n", saved.size());
            }
            else
               std::printf("save -\n");
         }
         else if (op < 80)
         {
            if (!saved.empty())
            {
               tx->rollback(saved.back());
               saved.pop_back();
               std::printf("rollback %zu\n", saved.size());
            }
            else
               std::printf("rollback -\n");
         }
         else if (op < 83)
         {
            if (!saved.empty())
            {
               tx->release(saved.back());
               saved.pop_back();
               std::printf("release %zu\n", saved.size());
            }
            else
               std::printf("release -\n");
         }
         else if (op < 84)
         {
            if (saved.size() >= 2)
            {
               try
               {
                  tx->rollback(saved[saved.size() - 2]);
                  std::printf("order accepted\n");
               }
               catch (const std::logic_error&)
               {
                  std::printf("order E\n");
               }
            }
            else
               std::printf("order -\n");
         }
         else if (op < 87)
         {
            auto              c       = tx->snapshot_cursor();
            const std::string forward = scan(c, true);
            const std::string reverse = scan(c, false);
            std::printf("scan %s | %s\n", forward.c_str(), reverse.c_str());
         }
         else if (op < 90)
         {
            std::printf("ck %u\n", unsigned(tx->changed_keys()));
         }
         else if (op < 95)
         {
            // one in five of these ends the transaction, so that trees grow between commits
            const uint64_t really = r.below(5);
            if (really != 0)
            {
               std::string out   = "-";
               const bool  found = tx->get(k, [&](std::string_view v) { out = V(v); });
               std::printf("get %s %d %s\n", K(k).c_str(), int(found), out.c_str());
               continue;
            }
            const bool keep = op < 93;
            if (keep)
               tx->commit();
            else
               tx->abort();
            tx.reset();
            saved.clear();
            std::printf("%s\n", keep ? "commit" : "abort");
            committed();
            tx.emplace(*ws, root);
         }
         else if (op < 97)
         {
            // a cursor keeps showing the state it was created on
            auto c = tx->snapshot_cursor();
            for (int w = 0; w < 2; ++w)
            {
               const std::string other = key(r);
               const uint64_t    write = r.below(2);
               if (write)
               {
                  const std::string v = value(r);
                  tx->upsert(other, v);
               }
               else
                  tx->remove(other);
            }
            std::printf("held %s\n", scan(c, true).c_str());
         }
         else
         {
            // a point read through a positioned cursor, then a step
            auto              c     = tx->snapshot_cursor();
            bool              ok    = c.lower_bound(k);
            const std::string first = at(c);
            const std::string other = key(r);
            std::string       out   = "-";
            const bool        found = c.get(other, [&](std::string_view v) { out = V(v); });
            const std::string still = at(c);
            const uint64_t    forward = r.below(2);
            ok                        = forward ? c.next() : c.prev();
            std::printf("cget %s %s | %s %d %s | %s | %s %d %s\n", K(k).c_str(), first.c_str(),
                        K(other).c_str(), int(found), out.c_str(), still.c_str(),
                        forward ? "n" : "p", int(ok), at(c).c_str());
         }
      }
      tx->commit();
      tx.reset();
      std::printf("final\n");
      committed();
      {
         auto c = ws->get_root(root).snapshot_cursor();
         for (bool more = c.seek_begin(); more; more = c.next())
         {
            std::string v = "!";
            c.get_value([&](std::string_view bytes)
                        { v = bytes.size() <= 32 ? "=" + K(bytes) : V(bytes); });
            std::printf("kv %s %s\n", K(c.key()).c_str(), v.c_str());
         }
      }
      std::printf("end\n");
      std::fflush(stdout);
      return 0;
   }
}  // namespace delta_script
