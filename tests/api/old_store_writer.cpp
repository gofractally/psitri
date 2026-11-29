// Writes a small Large Engine store and closes it cleanly. CMake compiles this file
// against the sources of main at 9337d4c (the commit before the mapped `header` file got
// its layout stamp, gofractally/psitri#48), so that the tests can open a store that
// commit really wrote: tests/api/large_engine_crash.cpp, "[format]".
#include <psitri/engines/big.hpp>

#include <cstdio>
#include <string>

int main(int argc, char** argv)
{
   if (argc != 2)
      return 2;
   try
   {
      using engine = psitri::big_engine;
      engine::config cfg;
      cfg.sync_mode                = psitri::sync_mode::none;
      cfg.enable_read_cache        = false;
      cfg.max_pinned_cache_size_mb = 0;
      cfg.max_database_size        = int64_t(1) << 30;
      auto db = psitri::database_for<engine>::open(argv[1], psitri::open_mode::create_only, cfg);
      auto ws = db->start_write_session();
      for (int commit = 0; commit < 20; ++commit)
      {
         auto tx = ws->start_transaction(0);
         for (int i = 0; i < 500; ++i)
            tx.upsert("key/" + std::to_string(commit) + "/" + std::to_string(i),
                      std::string(200 + i % 300, char('a' + i % 26)));
         tx.commit();
      }
   }
   catch (const std::exception& e)
   {
      std::fprintf(stderr, "old_store_writer: %s\n", e.what());
      return 1;
   }
   return 0;
}
