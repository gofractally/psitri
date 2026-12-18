// get_point: the point read with three outcomes (gofractally/psibase#2402). What
// get(key, callback) does, and a key that holds a subtree is reported as such instead
// of as not found; no cursor is positioned, and it counts as the callback get does.
#include <psitri_test/scratch.hpp>
#include <catch2/catch_test_macros.hpp>

#include <array>
#include <filesystem>
#include <string>
#include <string_view>

#include <adb/concepts.hpp>
#include <sal_art_ref/engine.hpp>

namespace
{
   using engine = sal_art_ref::radix::engine;
   using sal_art_ref::radix::point_result;
   using op    = sal::mapped_memory::session_operation;
   using ops_t = std::array<uint64_t, sal::mapped_memory::session_operation_count>;

   // an optional capability of the engine, on every type that has the callback get
   static_assert(adb::point_reader<sal_art_ref::radix::radix_tree::cursor>);
   static_assert(adb::point_reader<const sal_art_ref::radix::radix_tree::tree>);
   static_assert(adb::point_reader<const sal_art_ref::radix::radix_tree::read_handle>);
   static_assert(adb::point_reader<const sal_art_ref::radix::radix_tree::tree_handle>);
   static_assert(adb::point_reader<sal_art_ref::radix::radix_tree::transaction>);
   static_assert(adb::point_reader<sal_art_ref::radix::radix_tree::frame>);
   static_assert(adb::point_reader<const sal_art_ref::radix::radix_tree::write_transaction>);

   struct temp_dir
   {
      std::filesystem::path path;
      explicit temp_dir(const char* name)
          : path(psitri_test::scratch() / (std::string("large_engine_point_read_") + name))
      {
         std::filesystem::remove_all(path);
      }
      ~temp_dir() { std::filesystem::remove_all(path); }
   };

   // The outcome, and the bytes the callback was given (untouched when it was not called).
   struct read
   {
      point_result result;
      std::string  value;
      unsigned     calls = 0;
      bool operator==(const read&) const = default;
   };
   template <class R>
   read point(R&& reader, std::string_view key)
   {
      read r{point_result::not_found, "(callback not called)"};
      r.result = reader.get_point(key, [&](std::string_view v) {
         r.value.assign(v);
         ++r.calls;
      });
      return r;
   }
   read found(std::string_view v) { return {point_result::found, std::string(v), 1}; }
   const read missing{point_result::not_found, "(callback not called)", 0};
   const read a_subtree{point_result::subtree, "(callback not called)", 0};

   std::string pattern(size_t n, char seed)
   {
      std::string s(n, '\0');
      for (size_t i = 0; i < n; ++i)
         s[i] = char(seed + i % 23 + i / 4096 % 7);
      return s;
   }
   const std::string small    = "a small value";
   const std::string external = pattern(4'000, 'a');           // out of line, one allocation
   const std::string chunked  = pattern(80u << 20, 'A');       // out of line, several allocations
   const std::string long_key = "long/" + std::string(700, 'k');  // a key stored out of line

   // The same checks through any reader of the tree the tests build.
   template <class R>
   void check_committed(R&& r)
   {
      CHECK(point(r, "small") == found(small));
      CHECK(point(r, "external") == found(external));
      CHECK(point(r, "chunked") == found(chunked));
      CHECK(point(r, "empty") == found(""));
      CHECK(point(r, long_key) == found("under a long key"));
      CHECK(point(r, "absent") == missing);
      CHECK(point(r, "") == missing);
      CHECK(point(r, "sma") == missing);        // a prefix of an existing key
      CHECK(point(r, "small/more") == missing);  // extends an existing key
      CHECK(point(r, "sub") == a_subtree);
      CHECK(point(r, "subtree") == missing);     // extends the subtree's key
      CHECK(point(r, "su") == missing);          // a prefix of the subtree's key
      CHECK(point(r, long_key + "/sub") == a_subtree);  // a subtree under an out-of-line key
      // every existing read answers as it did: a subtree is not found
      CHECK(!r.get("sub", [](std::string_view) {}));
      CHECK(r.get("small", [](std::string_view) {}));
   }

   template <class WS>
   auto build_subtree(WS& ws)
   {
      auto edit = ws.start_write_transaction(ws.create_temporary_tree());
      edit.upsert("inner", "inner value");
      edit.upsert("inner/sub-empty", "");
      return edit.get_tree();
   }
   template <class WS>
   void build(WS& ws)
   {
      auto tx = ws.start_transaction(0);
      for (unsigned i = 0; i < 2'000; ++i)  // enough keys for more than one page
         tx.upsert("filler/" + std::to_string(i), "filler value " + std::to_string(i));
      tx.upsert("small", small);
      tx.upsert("external", external);
      tx.upsert("chunked", chunked);
      tx.upsert("empty", "");
      tx.upsert(long_key, "under a long key");
      tx.upsert_subtree("sub", build_subtree(ws));
      tx.upsert_subtree(long_key + "/sub", build_subtree(ws));
      tx.commit();
   }
}  // namespace

TEST_CASE("get_point: bytes, not found and subtree through every read handle", "[point_read]")
{
   temp_dir dir("handles");
   auto     db = engine::database::open(dir.path);
   auto     ws = db->start_write_session();
   build(*ws);

   SECTION("a read session's cursor, which keeps its position")
   {
      auto rs = db->start_read_session();
      auto c  = rs->create_cursor(0);
      check_committed(c);
      REQUIRE(c.lower_bound("filler/5"));
      const std::string at(c.key());
      CHECK(point(c, "small") == found(small));
      CHECK(point(c, "sub") == a_subtree);
      CHECK(point(c, "absent") == missing);
      CHECK(c.key() == at);
      REQUIRE(c.next());
      CHECK(c.key() > at);
   }
   SECTION("a borrowed cursor on a shared tree")
   {
      auto rs     = db->start_read_session();
      auto shared = rs->get_root(0);
      auto c      = rs->borrow_cursor(shared);
      check_committed(c);
   }
   SECTION("a tree")
   {
      const auto t = ws->get_root(0);
      check_committed(t);
      CHECK(point(sal_art_ref::radix::radix_tree::tree{}, "small") == missing);  // the empty tree
   }
   SECTION("the subtree's own handle")
   {
      auto rs = db->start_read_session();
      auto c  = rs->create_cursor(0);
      REQUIRE(c.find("sub"));
      REQUIRE(c.is_subtree());
      const auto sub = c.subtree();
      CHECK(point(sub, "inner") == found("inner value"));
      CHECK(point(sub, "inner/sub-empty") == found(""));
      CHECK(point(sub, "inner/") == missing);
      CHECK(point(sub, "small") == missing);
      const auto inner = ws->get_root(0).get_subtree("sub");
      CHECK(point(inner, "inner") == found("inner value"));
   }
   SECTION("a transaction with nothing written yet, its primary handle and a frame")
   {
      auto tx = ws->start_transaction(0);
      check_committed(tx);
      check_committed(tx.primary());
      auto frame = tx.sub_transaction();
      check_committed(frame);
      frame.abort();
      tx.abort();
   }
}

TEST_CASE("get_point: a transaction reads its uncommitted changes", "[point_read]")
{
   temp_dir dir("uncommitted");
   auto     db = engine::database::open(dir.path);
   auto     ws = db->start_write_session();
   build(*ws);

   const auto uncommitted = [&](auto& tx) {
      tx.upsert("new", "inserted");                  // insert
      tx.upsert("new-external", external);
      tx.upsert("small", "overwritten");            // overwrite, bytes by bytes
      tx.upsert("external", "now small");
      tx.upsert("empty", chunked);
      REQUIRE(tx.remove("chunked") == 0);            // remove
      REQUIRE(tx.remove("sub") == 0);                // remove a subtree
      tx.upsert_subtree("new-sub", build_subtree(*ws));        // subtree insert
      tx.upsert_subtree("filler/7", build_subtree(*ws));       // a subtree over bytes
      tx.upsert(long_key + "/sub", "bytes over a subtree");
   };
   const auto check = [&](auto&& r) {
      CHECK(point(r, "new") == found("inserted"));
      CHECK(point(r, "new-external") == found(external));
      CHECK(point(r, "small") == found("overwritten"));
      CHECK(point(r, "external") == found("now small"));
      CHECK(point(r, "empty") == found(chunked));
      CHECK(point(r, "chunked") == missing);
      CHECK(point(r, "sub") == missing);
      CHECK(point(r, "new-sub") == a_subtree);
      CHECK(point(r, "new-su") == missing);
      CHECK(point(r, "new-sub/") == missing);
      CHECK(point(r, "filler/7") == a_subtree);
      CHECK(point(r, "filler/70") == found("filler value 70"));
      CHECK(point(r, long_key + "/sub") == found("bytes over a subtree"));
      CHECK(point(r, long_key) == found("under a long key"));
   };

   SECTION("transaction")
   {
      auto tx = ws->start_transaction(0);
      uncommitted(tx);
      check(tx);
      check(tx.primary());
      // nobody else sees them
      auto rs = db->start_read_session();
      check_committed(rs->create_cursor(0));
      // a frame: its own changes, and after its abort the transaction's
      {
         auto frame = tx.sub_transaction();
         check(frame);
         frame.upsert("new", "in the frame");
         REQUIRE(frame.remove("new-sub") == 0);
         CHECK(point(frame, "new") == found("in the frame"));
         CHECK(point(frame, "new-sub") == missing);
         frame.abort();
      }
      check(tx);
      // a subtree opened for editing reads its own working tree
      auto& sub = tx.open_subtree("new-sub");
      sub.upsert("added", "in the open subtree");
      sub.upsert_subtree("nested", build_subtree(*ws));
      CHECK(point(sub, "added") == found("in the open subtree"));
      CHECK(point(sub, "inner") == found("inner value"));
      CHECK(point(sub, "nested") == a_subtree);
      CHECK(point(sub, "absent") == missing);
      tx.commit();
      check(rs->create_cursor(0));  // committed: a new snapshot has them
      check(ws->get_root(0));
   }
   SECTION("write_transaction (a tree in no root)")
   {
      auto wt = ws->start_write_transaction(ws->get_root(0));
      check_committed(wt);
      uncommitted(wt);
      check(wt);
      const auto built = wt.get_tree();
      check(built);
      check_committed(ws->get_root(0));  // the root was not touched
   }
   SECTION("aborted")
   {
      {
         auto tx = ws->start_transaction(0);
         uncommitted(tx);
         check(tx);
         tx.abort();
      }
      auto tx = ws->start_transaction(0);
      check_committed(tx);
   }
}

TEST_CASE("get_point: counted as the callback get, and as no cursor operation", "[point_read]")
{
   temp_dir dir("counts");
   auto     db = engine::database::open(dir.path);
   auto     ws = db->start_write_session();
   build(*ws);
   const ops_t before = db->health().operations;
   ops_t       expect = before;
   const auto  add    = [&](op o, uint64_t n) { expect[size_t(o)] += n; };
   const auto  same   = [&] {
      const auto now = db->health().operations;
      for (size_t i = 0; i < expect.size(); ++i)
      {
         INFO(sal::mapped_memory::session_operation_names[i]);
         CHECK(now[i] == expect[i]);
      }
   };
   const auto three = [](auto&& r) {  // found, not found, subtree: one count each
      CHECK(point(r, "small") == found(small));
      CHECK(point(r, "absent") == missing);
      CHECK(point(r, "sub") == a_subtree);
   };

   auto rs = db->start_read_session();
   {
      auto c = rs->create_cursor(0);
      three(c);
      add(op::cursor_get, 3);
      same();
      // the callback get, for comparison: the same kind
      CHECK(c.get("small", [](std::string_view) {}));
      CHECK(!c.get("sub", [](std::string_view) {}));
      add(op::cursor_get, 2);
      same();
   }
   {
      auto shared = rs->get_root(0);
      auto c      = rs->borrow_cursor(shared);
      three(c);
      add(op::cursor_get, 3);
   }
   three(ws->get_root(0));
   add(op::cursor_get, 3);
   // the empty tree: no read, no count (as the callback get)
   CHECK(point(sal_art_ref::radix::radix_tree::tree{}, "small") == missing);
   same();
   {
      auto tx = ws->start_transaction(0);
      three(tx);
      three(tx.primary());
      auto frame = tx.sub_transaction();
      three(frame);
      frame.abort();
      add(op::txn_get, 9);
      // the callback get of a transaction, for comparison
      CHECK(tx.get("small", [](std::string_view) {}));
      add(op::txn_get, 1);
      tx.abort();
   }
   {
      auto wt = ws->start_write_transaction(ws->get_root(0));
      three(wt);
      add(op::txn_get, 3);
   }
   same();
   // and nothing else moved: no find, no lower bound, no seek, no value read
   const auto now = db->health().operations;
   for (op o : {op::cursor_find, op::cursor_lower_bound, op::cursor_upper_bound, op::cursor_seek,
                op::cursor_next, op::cursor_prev, op::cursor_value, op::cursor_value_size})
   {
      INFO(sal::mapped_memory::session_operation_names[size_t(o)]);
      CHECK(now[size_t(o)] == before[size_t(o)]);
   }
}

// The pre-page layouts (a knob of the tests and benchmarks; a database is never in one):
// their lookup cannot say why it missed, so get_point asks a cursor of its own on a miss.
TEST_CASE("get_point: the legacy layouts give the same three answers", "[point_read]")
{
   using sal_art_ref::radix::radix_tree;
   temp_dir   dir("legacy");
   radix_tree t(dir.path);
   t.set_page_mode(false);
   for (unsigned i = 0; i < 500; ++i)
      t.upsert("filler/" + std::to_string(i), "filler value " + std::to_string(i));
   t.upsert("small", small);
   t.upsert("empty", "");
   auto sub = t.create_subtree();
   sub.upsert("inner", "inner value");
   t.upsert_subtree("sub", std::move(sub));

   radix_tree::cursor c(&t);
   REQUIRE(c.lower_bound("filler/5"));
   const std::string at(c.key());
   CHECK(point(c, "small") == found(small));
   CHECK(point(c, "empty") == found(""));
   CHECK(point(c, "filler/77") == found("filler value 77"));
   CHECK(point(c, "absent") == missing);
   CHECK(point(c, "sma") == missing);
   CHECK(point(c, "small/more") == missing);
   CHECK(point(c, "sub") == a_subtree);
   CHECK(point(c, "su") == missing);
   CHECK(point(c, "subtree") == missing);
   CHECK(c.key() == at);  // the cursor did not move
}
