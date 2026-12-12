// What psitri::delta_store (<psitri/transactions.hpp>: art::art_map over
// art::heap_arena) costs per operation, for comparison with the Rust
// psitri::DeltaStore (rust/psitri/examples/bench_delta_store.rs runs the same
// workloads on the same bytes; gofractally/psitri issue 60).
//
//   delta-store-bench <key_len> <value_len> <entries> [reps] [groups]
//
// The groups, the keys and the output lines are described at the top of the
// Rust file. Differences in what is reported: there is no allocation count
// (the store's memory is one region), and the memory lines are the region's
// bytes() and bytes_held().
#include <psitri/transactions.hpp>

#include <algorithm>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <string_view>
#include <vector>

namespace
{
   using u64 = std::uint64_t;
   using u32 = std::uint32_t;

   u64 splitmix64(u64& state)
   {
      state += 0x9E3779B97F4A7C15ull;
      u64 z = state;
      z     = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9ull;
      z     = (z ^ (z >> 27)) * 0x94D049BB133111EBull;
      return z ^ (z >> 31);
   }
   u32 fmix32(u32 h)
   {
      h ^= h >> 16;
      h *= 0x85EBCA6Bu;
      h ^= h >> 13;
      h *= 0xC2B2AE35u;
      return h ^ (h >> 16);
   }
   void fill(unsigned char* out, std::size_t len, u64 seed)
   {
      u64 st = seed;
      for (std::size_t at = 0; at < len; at += 8)
      {
         u64           w = splitmix64(st);
         unsigned char le[8];
         for (int i = 0; i < 8; ++i)
            le[i] = static_cast<unsigned char>(w >> (8 * i));
         std::memcpy(out + at, le, std::min<std::size_t>(8, len - at));
      }
   }
   const unsigned char common[9] = {0x01, 0x00, 0x00, 0x00, 0x00, 0x5A, 0x3C, 0x91, 0xE7};
   const u64           tables    = 16;
   std::size_t table_prefix_len(std::size_t key_len)
   {
      return key_len < 32 ? 2 : key_len < 96 ? 16 : 48;
   }
   void make_key(unsigned char* out, std::size_t len, u64 i)
   {
      std::size_t p = table_prefix_len(len);
      std::memcpy(out, common, 9);
      fill(out + 9, p, 0x7461626C0000ull + i % tables);
      u32 u        = fmix32(static_cast<u32>(i));
      out[9 + p]   = static_cast<unsigned char>(u >> 24);
      out[10 + p]  = static_cast<unsigned char>(u >> 16);
      out[11 + p]  = static_cast<unsigned char>(u >> 8);
      out[12 + p]  = static_cast<unsigned char>(u);
      fill(out + 13 + p, len - 13 - p, i * 0xD6E8FEB86659FD93ull + 1);
   }
   std::vector<u32> permutation(std::size_t n, u64 seed)
   {
      std::vector<u32> p(n);
      for (std::size_t i = 0; i < n; ++i)
         p[i] = static_cast<u32>(i);
      u64 st = seed;
      for (std::size_t i = n - 1; i >= 1; --i)
      {
         std::size_t j = splitmix64(st) % (i + 1);
         std::swap(p[i], p[j]);
      }
      return p;
   }
   void fnv(u64& h, const void* data, std::size_t len)
   {
      auto* b = static_cast<const unsigned char*>(data);
      for (std::size_t i = 0; i < len; ++i)
         h = (h ^ b[i]) * 0x00000100000001B3ull;
   }

   struct acc
   {
      const char* name;
      u64         ns    = 0;
      u64         ops   = 0;
      u64         check = 0;
   };
   struct recorder
   {
      std::vector<acc> accs;
      template <typename F>
      void timed(const char* name, u64 ops, F&& f)
      {
         auto t     = std::chrono::steady_clock::now();
         u64  check = f();
         u64  ns    = std::chrono::duration_cast<std::chrono::nanoseconds>(
                       std::chrono::steady_clock::now() - t)
                       .count();
         acc* a = nullptr;
         for (auto& x : accs)
            if (std::strcmp(x.name, name) == 0)
               a = &x;
         if (!a)
         {
            accs.push_back(acc{name});
            a = &accs.back();
         }
         a->ns += ns;
         a->ops += ops;
         a->check += check;
      }
   };
   struct memo
   {
      std::vector<std::pair<const char*, u64>> lines;
      void note(const char* what, u64 v)
      {
         for (auto& l : lines)
            if (std::strcmp(l.first, what) == 0)
               return;
         lines.emplace_back(what, v);
      }
   };
   // Keeps a value the optimizer could otherwise drop.
   template <typename T>
   void keep(const T& v)
   {
      asm volatile("" : : "g"(&v) : "memory");
   }
}  // namespace

int main(int argc, char** argv)
{
   if (argc < 4)
   {
      std::fprintf(stderr,
                   "usage: delta-store-bench <key_len> <value_len> <entries> [reps] [groups]\n");
      return 2;
   }
   const std::size_t kl     = std::strtoull(argv[1], nullptr, 10);
   const std::size_t vl     = std::strtoull(argv[2], nullptr, 10);
   const std::size_t n      = std::strtoull(argv[3], nullptr, 10);
   const std::size_t reps   = argc > 4 ? std::strtoull(argv[4], nullptr, 10) : 5;
   const std::string groups = argc > 5 ? argv[5] : "ABCDEFHI";
   if (kl < 16 || vl < 1 || vl > 256 || n < 2)
      return 2;
   const std::size_t rounds  = std::max<std::size_t>(100'000 / n, 1);
   const u64         freezes = 100;

   std::vector<unsigned char> keys(2 * n * kl);
   for (std::size_t i = 0; i < 2 * n; ++i)
      make_key(keys.data() + i * kl, kl, i);
   auto a = [&](std::size_t i) {
      return std::string_view(reinterpret_cast<const char*>(keys.data()) + i * kl, kl);
   };
   auto b = [&](std::size_t i) {
      return std::string_view(reinterpret_cast<const char*>(keys.data()) + (n + i) * kl, kl);
   };
   std::vector<unsigned char> pool(4096 + 256);
   fill(pool.data(), pool.size(), 0x76616Cull);
   auto val = [&](std::size_t i) {
      return std::string_view(reinterpret_cast<const char*>(pool.data()) + (i * 7) % 4096, vl);
   };
   auto u8 = [](char c) { return static_cast<u64>(static_cast<unsigned char>(c)); };
   const auto       perm1 = permutation(n, 1);
   const auto       perm2 = permutation(n, 2);
   std::vector<u32> sorted(n);
   for (std::size_t i = 0; i < n; ++i)
      sorted[i] = static_cast<u32>(i);
   std::sort(sorted.begin(), sorted.end(), [&](u32 x, u32 y) { return a(x) < a(y); });
   u64 h = 0xCBF29CE484222325ull;
   fnv(h, keys.data(), keys.size());
   for (std::size_t i = 0; i < n; ++i)
      fnv(h, val(i).data(), vl);
   for (std::size_t i = 0; i < n; ++i)
   {
      fnv(h, &perm1[i], 4);
      fnv(h, &perm2[i], 4);
      fnv(h, &sorted[i], 4);
   }
   std::printf("I,cpp,%zu,%zu,%zu,input_fnv,%016llx,rounds,%zu\n", kl, vl, n,
               static_cast<unsigned long long>(h), rounds);

   auto has = [&](char g) { return groups.find(g) != std::string::npos; };
   const u64 nn = n;
   for (std::size_t rep = 0; rep < reps; ++rep)
   {
      recorder r;
      memo     mem;
      // A store that has never been frozen or saved, and one that has.
      psitri::delta_store plain;
      psitri::delta_store cow;
      auto                prefill = [&](psitri::delta_store& s) {
         s.clear();
         for (std::size_t i = 0; i < n; ++i)
            s.put(a(i), val(i));
      };
      for (std::size_t round = 0; round < rounds; ++round)
      {
         if (has('A'))
         {
            auto& s = plain;
            s.clear();
            r.timed("put_new_random", nn, [&] {
               for (std::size_t i = 0; i < n; ++i)
                  s.put(a(i), val(i));
               return u64(s.size());
            });
            mem.note("bytes_after_fill", s.bytes());
            mem.note("bytes_held_after_fill", s.bytes_held());
            r.timed("find_hit", nn, [&] {
               u64 sum = 0;
               for (u32 j : perm1)
               {
                  auto* e = s.find(a(j));
                  sum += u8(e->value()[0]) + e->size;
               }
               return sum;
            });
            r.timed("find_miss", nn, [&] {
               u64 sum = 0;
               for (std::size_t i = 0; i < n; ++i)
                  sum += s.find(b(i)) == nullptr;
               return sum;
            });
            r.timed("replace", nn, [&] {
               for (u32 j : perm1)
                  s.put(a(j), val(j + 1));
               return u64(s.size());
            });
            mem.note("bytes_after_fill_replace", s.bytes());
            r.timed("erase_existing", nn, [&] {
               for (u32 j : perm2)
                  s.erase(a(j));
               return u64(s.size());
            });
            r.timed("erase_absent", nn, [&] {
               for (std::size_t i = 0; i < n; ++i)
                  s.erase(b(i));
               return u64(s.size());
            });
            mem.note("bytes_after_fill_replace_erase_erase", s.bytes());
            r.timed("clear_per_entry", 2 * nn, [&] {
               s.clear();
               return u64(s.size());
            });
         }
         if (has('B'))
         {
            auto& s = plain;
            s.clear();
            r.timed("put_new_ascending", nn, [&] {
               for (u32 j : sorted)
                  s.put(a(j), val(j));
               return u64(s.size());
            });
            mem.note("bytes_after_ascending_fill", s.bytes());
            s.clear();
         }
         if (has('C'))
         {
            auto& s = cow;
            prefill(s);
            r.timed("freeze", freezes, [&] {
               u64 sum = 0;
               for (u64 i = 0; i < freezes; ++i)
               {
                  auto v = s.freeze();
                  keep(v);
                  sum += s.empty();
               }
               return sum;
            });
            r.timed("save", freezes, [&] {
               u64 sum = 0;
               for (u64 i = 0; i < freezes; ++i)
               {
                  auto m = s.save();
                  keep(m);
                  sum += m.size;
               }
               return sum;
            });
            auto       v   = s.freeze();
            const auto end = v.end();
            r.timed("at_or_after_absent", nn, [&] {
               u64 sum = 0;
               for (std::size_t i = 0; i < n; ++i)
               {
                  auto it = v.at_or_after(b(i));
                  if (it != end)
                     sum += u8(it.key()[kl - 1]) + 1;
               }
               return sum;
            });
            r.timed("at_or_after_present", nn, [&] {
               u64 sum = 0;
               for (u32 j : perm1)
               {
                  auto it = v.at_or_after(a(j));
                  if (it != end)
                     sum += u8(it.key()[kl - 1]) + 1;
               }
               return sum;
            });
            r.timed("walk_forward", nn, [&] {
               u64 sum = 0;
               for (auto it = v.begin(); it != end; ++it)
                  sum += u8(it.key()[kl - 1]) + u8(it.value().value()[0]) + 1;
               return sum;
            });
            r.timed("walk_reverse", nn, [&] {
               u64  sum = 0;
               auto it  = v.end();
               for (--it; it != end; --it)
                  sum += u8(it.key()[kl - 1]) + u8(it.value().value()[0]) + 1;
               return sum;
            });
         }
         if (has('D'))
         {
            auto& s = cow;
            prefill(s);
            u64  before = s.bytes();
            auto v      = s.freeze();
            r.timed("view_put_new_random", nn, [&] {
               for (std::size_t i = 0; i < n; ++i)
                  s.put(b(i), val(i));
               return u64(s.size());
            });
            mem.note("view_put_new_bytes_added", s.bytes() - before);
            keep(v);
         }
         if (has('E'))
         {
            auto& s = cow;
            prefill(s);
            u64  before = s.bytes();
            auto v      = s.freeze();
            r.timed("view_replace", nn, [&] {
               for (u32 j : perm1)
                  s.put(a(j), val(j + 1));
               return u64(s.size());
            });
            mem.note("view_replace_bytes_added", s.bytes() - before);
            keep(v);
         }
         if (has('F'))
         {
            auto& s = cow;
            prefill(s);
            u64  before = s.bytes();
            auto v      = s.freeze();
            r.timed("view_erase_existing", nn, [&] {
               for (u32 j : perm2)
                  s.erase(a(j));
               return u64(s.size());
            });
            mem.note("view_erase_bytes_added", s.bytes() - before);
            keep(v);
         }
         if (has('H'))
         {
            auto& s = cow;
            prefill(s);
            u64  before = s.bytes();
            auto mark   = s.save();
            r.timed("save16_put_new_random", nn, [&] {
               for (std::size_t i = 0; i < n; ++i)
               {
                  if (i % 16 == 0)
                     mark = s.save();
                  s.put(b(i), val(i));
               }
               return u64(s.size()) + mark.size;
            });
            mem.note("save16_put_new_bytes_added", s.bytes() - before);
         }
         if (has('I'))
         {
            auto& s = cow;
            prefill(s);
            u64  before = s.bytes();
            auto mark   = s.save();
            r.timed("save16_replace", nn, [&] {
               for (std::size_t i = 0; i < n; ++i)
               {
                  if (i % 16 == 0)
                     mark = s.save();
                  u32 j = perm1[i];
                  s.put(a(j), val(j + 1));
               }
               return u64(s.size()) + mark.size;
            });
            mem.note("save16_replace_bytes_added", s.bytes() - before);
         }
      }
      mem.note("bytes_held_plain_store_end", plain.bytes_held());
      mem.note("bytes_held_cow_store_end", cow.bytes_held());
      for (auto& x : r.accs)
         std::printf("R,cpp,%zu,%zu,%zu,%s,%zu,%.2f,%llu,,,%llu\n", kl, vl, n, x.name, rep,
                     double(x.ns) / double(x.ops), static_cast<unsigned long long>(x.ops),
                     static_cast<unsigned long long>(x.check));
      for (auto& l : mem.lines)
         std::printf("M,cpp,%zu,%zu,%zu,%s,%zu,%llu\n", kl, vl, n, l.first, rep,
                     static_cast<unsigned long long>(l.second));
      std::fflush(stdout);
   }
   return 0;
}
