// What counting the engine's operations costs (gofractally/psibase#2396): a tight
// loop of upserts, point reads and cursor steps through the Large Engine's public
// interface, one thread, everything in memory. Run the same binary source built
// before and after a change to the counting and compare the rates.
//   op-count-cost-bench [keys=1000000] [repeats=5] [dir=/tmp/op_count_cost]
#include <psitri/engines/big.hpp>

#include <algorithm>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <string>
#include <vector>

using Clock = std::chrono::steady_clock;

static std::string key_of(uint64_t i)
{
   uint64_t h = (i + 0x9E3779B97F4A7C15ull) * 0xC2B2AE3D27D4EB4Full;
   char     b[8];
   std::memcpy(b, &h, 8);
   return std::string(b, 8);
}
static double rate(uint64_t ops, Clock::time_point from)
{
   return double(ops) / std::chrono::duration<double>(Clock::now() - from).count();
}
static double median(std::vector<double> v)
{
   std::sort(v.begin(), v.end());
   return v[v.size() / 2];
}

int main(int argc, char** argv)
{
   const uint64_t    keys    = argc > 1 ? strtoull(argv[1], nullptr, 10) : 1'000'000ull;
   const uint64_t    repeats = argc > 2 ? strtoull(argv[2], nullptr, 10) : 5ull;
   const std::string dir     = argc > 3 ? argv[3] : "/tmp/op_count_cost";

   std::vector<std::string> ks;
   ks.reserve(keys);
   for (uint64_t i = 0; i < keys; ++i)
      ks.push_back(key_of(i));

   std::vector<double> insert, update, get, next, lower;
   uint64_t            sink = 0;
   for (uint64_t r = 0; r < repeats; ++r)
   {
      std::filesystem::remove_all(dir);
      auto db = psitri::big_engine::database::open(dir);
      auto ws = db->start_write_session();
      const std::string val(16, char('a' + r));
      for (int pass = 0; pass < 2; ++pass)
      {
         auto t0 = Clock::now();
         for (uint64_t i = 0; i < keys;)
         {
            auto           tx  = ws->start_transaction(0);
            const uint64_t end = std::min(keys, i + 1000);
            for (; i < end; ++i)
               tx.upsert(ks[i], val);
            tx.commit();
         }
         (pass ? update : insert).push_back(rate(keys, t0));
      }
      auto rs = db->start_read_session();
      {
         auto c  = rs->create_cursor(0);
         auto t0 = Clock::now();
         for (int pass = 0; pass < 4; ++pass)
            for (uint64_t i = 0; i < keys; ++i)
               c.get(ks[(i * 7919) % keys], [&](std::string_view v) { sink += v.size(); });
         get.push_back(rate(keys * 4, t0));
      }
      {
         auto     c   = rs->create_cursor(0);
         auto     t0  = Clock::now();
         uint64_t ops = 0;
         for (int pass = 0; pass < 8; ++pass)
            for (bool ok = c.seek_begin(); ok; ok = c.next())
            {
               sink += c.key().size();
               ++ops;
            }
         next.push_back(rate(ops, t0));
      }
      {
         auto c  = rs->create_cursor(0);
         auto t0 = Clock::now();
         for (uint64_t i = 0; i < keys; ++i)
            sink += c.lower_bound(ks[(i * 104729) % keys]);
         lower.push_back(rate(keys, t0));
      }
      std::printf("run %llu: insert %.0f  update %.0f  get %.0f  next %.0f  lower_bound %.0f ops/s\n",
                  (unsigned long long)r, insert.back(), update.back(), get.back(), next.back(),
                  lower.back());
      std::fflush(stdout);
   }
   std::printf("median: insert %.0f  update %.0f  get %.0f  next %.0f  lower_bound %.0f ops/s (sink %llu)\n",
               median(insert), median(update), median(get), median(next), median(lower),
               (unsigned long long)sink);
   std::filesystem::remove_all(dir);
   return 0;
}
