// The searches of a range, first(lower, upper) and last(lower, upper), on
// every kind of cursor: a list's (which has only what adb::mergeable_cursor
// asks for, so the searches are the ones adb provides), each engine's, a merge
// over each of them and a merge over a merge.
//
// One check holds all of them to a std::map: the first and the last key the
// map has in [lower, upper), nothing where the map has nothing there, and a
// step from a key found as from any other key. A second test counts the steps
// a merge makes its base take: none over the removed rows outside the range.

#include <psitri/api.hpp>
#include <psitri/transactions.hpp>

#include <catch2/catch_template_test_macros.hpp>
#include <catch2/catch_test_macros.hpp>

#include <array>
#include <cstdlib>
#include <filesystem>
#include <iterator>
#include <map>
#include <optional>
#include <random>
#include <string>
#include <string_view>
#include <utility>

namespace
{
   struct temporary_directory
   {
      std::filesystem::path path;
      temporary_directory()
      {
         std::string pattern =
             (std::filesystem::temp_directory_path() / "psitri-range-XXXXXX").string();
         auto* result = ::mkdtemp(pattern.data());
         if (!result)
            throw std::runtime_error("mkdtemp failed");
         path = result;
      }
      ~temporary_directory()
      {
         std::error_code ignored;
         std::filesystem::remove_all(path, ignored);
      }
   };

   template <psitri::engine E>
   typename E::config config()
   {
      typename E::config cfg;
      cfg.sync_mode = psitri::sync_mode::none;
      if constexpr (std::same_as<E, psitri::small_engine>)
         cfg.max_segments = 32;
      else
         cfg.max_pinned_cache_size_mb = 128;
      return cfg;
   }

   using model = std::map<std::string, std::string, std::less<>>;

   // A cursor over a std::map with the searches adb::mergeable_cursor asks for
   // and no others.
   class list_cursor
   {
     public:
      explicit list_cursor(const model& rows) : _rows(&rows), _it(rows.end()) {}

      bool seek_begin() { return at(_rows->begin()); }
      bool lower_bound(std::string_view key) { return at(_rows->lower_bound(key)); }
      bool next()
      {
         if (_rend)
            return seek_begin();
         if (_it == _rows->end())
            return false;
         return at(std::next(_it));
      }
      bool is_end() const { return !_rend && _it == _rows->end(); }
      std::string_view key() const { return _it->first; }
      template <class T = std::string>
      std::optional<T> value()
      {
         if (!on_key())
            return std::nullopt;
         return T(_it->second.begin(), _it->second.end());
      }

      bool seek_last() { return before(_rows->end()); }
      // The last key at or before `key`.
      bool upper_bound(std::string_view key) { return before(_rows->upper_bound(key)); }
      bool prev()
      {
         if (_rend)
            return false;
         return before(_it);
      }
      bool is_rend() const { return _rend; }
      bool is_subtree() { return false; }
      template <class F>
      bool get_value(F&& callback)
      {
         if (!on_key())
            return false;
         callback(std::string_view(_it->second));
         return true;
      }
      template <class F>
      bool get(std::string_view key, F&& callback)
      {
         auto found = _rows->find(key);
         if (found == _rows->end())
            return false;
         callback(std::string_view(found->second));
         return true;
      }
      template <class T = std::string>
      std::optional<T> get(std::string_view key)
      {
         auto found = _rows->find(key);
         if (found == _rows->end())
            return std::nullopt;
         return T(found->second.begin(), found->second.end());
      }

     private:
      bool on_key() const { return !_rend && _it != _rows->end(); }
      bool at(model::const_iterator it)
      {
         _rend = false;
         _it   = it;
         return _it != _rows->end();
      }
      // On the entry before `it`, or before the first.
      bool before(model::const_iterator it)
      {
         _rend = it == _rows->begin();
         _it   = _rend ? _rows->end() : std::prev(it);
         return !_rend;
      }

      const model*          _rows;
      model::const_iterator _it;
      bool                  _rend = true;
   };
   static_assert(adb::mergeable_cursor<list_cursor>);
   static_assert(!adb::ranged_cursor<list_cursor>);

   // Any cursor, counting the steps it is made to take. It has the searches of
   // a range where the cursor it wraps has them.
   template <adb::mergeable_cursor C>
   struct stepped
   {
      C            c;
      std::size_t* steps;

      bool seek_begin() { return c.seek_begin(); }
      bool lower_bound(std::string_view key) { return c.lower_bound(key); }
      bool seek_last() { return c.seek_last(); }
      bool upper_bound(std::string_view key) { return c.upper_bound(key); }
      bool first(std::string_view lower, std::string_view upper)
         requires adb::ranged_cursor<C>
      {
         return c.first(lower, upper);
      }
      bool last(std::string_view lower, std::string_view upper)
         requires adb::ranged_cursor<C>
      {
         return c.last(lower, upper);
      }
      bool next()
      {
         ++*steps;
         return c.next();
      }
      bool prev()
      {
         ++*steps;
         return c.prev();
      }
      bool             is_end() const { return c.is_end(); }
      bool             is_rend() const { return c.is_rend(); }
      bool             is_subtree() { return c.is_subtree(); }
      std::string_view key() const { return c.key(); }
      template <class T = std::string>
      std::optional<T> value()
      {
         return c.template value<T>();
      }
      template <class F>
      bool get_value(F&& callback)
      {
         return c.get_value(std::forward<F>(callback));
      }
      template <class F>
      bool get(std::string_view key, F&& callback)
      {
         return c.get(key, std::forward<F>(callback));
      }
      template <class T = std::string>
      std::optional<T> get(std::string_view key)
      {
         return c.template get<T>(key);
      }
   };

   using merge_over_list  = psitri::merged_cursor<list_cursor>;
   using merge_over_merge = psitri::merged_cursor<merge_over_list>;
   static_assert(adb::ranged_cursor<psitri::big_engine::cursor>);
   static_assert(adb::ranged_cursor<psitri::small_engine::cursor>);
   static_assert(adb::ranged_cursor<merge_over_list>);
   static_assert(adb::ranged_cursor<merge_over_merge>);
   static_assert(adb::ranged_cursor<psitri::merged_cursor<psitri::big_engine::cursor>>);
   static_assert(!adb::ranged_cursor<stepped<list_cursor>>);
   static_assert(adb::ranged_cursor<stepped<psitri::big_engine::cursor>>);
   static_assert(adb::ranged_cursor<psitri::merged_cursor<stepped<list_cursor>>>);

   inline constexpr std::size_t longest_key = 1024;

   // Keys cluster under a few prefixes so that ranges and neighbours matter.
   std::string ordinary_key(std::mt19937& rng)
   {
      static const char* prefixes[] = {"", "a", "a/", "ab", "b/", "b/x/", "zz"};
      std::string        key        = prefixes[rng() % 7];
      auto               n          = rng() % 40;
      if (n < 36)
         key += std::to_string(n);
      if (rng() % 9 == 0)
         key.push_back('\0');
      return key;
   }
   std::string probe_key(std::mt19937& rng)
   {
      switch (rng() % 14)
      {
         case 0:
            return {};
         case 1:
            return std::string(1 + rng() % 3, '\xFF');
         case 2:
         {
            // just below or above an ordinary key
            auto key = ordinary_key(rng);
            key.push_back(rng() % 2 ? '\0' : '\xFF');
            return key;
         }
         case 3:
         {
            // of the longest length, a few of them, next to each other
            auto key = ordinary_key(rng);
            key.resize(longest_key - 1, rng() % 2 ? 'k' : '\xFF');
            key.push_back("\x00y\xFF"[rng() % 3]);
            return key;
         }
         default:
            return ordinary_key(rng);
      }
   }
   std::string random_value(std::mt19937& rng)
   {
      return std::string(rng() % 5 == 0 ? 300 + rng() % 400 : rng() % 12, char('A' + rng() % 26));
   }

   struct changes
   {
      psitri::delta_store store;
      model               merged;
   };
   // A delta over `base`, and what the merge must show.
   void random_changes(changes& out, std::mt19937& rng, const model& base, int writes)
   {
      out.merged = base;
      for (int i = 0; i < writes; ++i)
      {
         // mostly keys near the base's, some the base has, some new
         std::string key;
         if (!base.empty() && rng() % 3 == 0)
            key = std::next(base.begin(), rng() % base.size())->first;
         else
            key = probe_key(rng);
         if (rng() % 5 < 2)
         {
            out.store.erase(key);
            out.merged.erase(key);
         }
         else
         {
            auto value = random_value(rng);
            out.store.put(key, value);
            out.merged[key] = value;
         }
      }
   }

   using outcomes = std::array<std::size_t, 2>;  // searches that found nothing, that found a key

   // first(lower, upper) and last(lower, upper) on any cursor: the first and the
   // last key `expected` has in [lower, upper), and nothing when it has nothing
   // there, whatever lies outside the range. From a key that was found the
   // cursor steps on as from any other, out of the range too.
   template <class Make>
   outcomes check_ranges(Make&& make, const model& expected, std::mt19937& rng, int probes)
   {
      outcomes count{};
      auto     model_key = [&]
      {
         return expected.empty() ? probe_key(rng)
                                 : std::next(expected.begin(), rng() % expected.size())->first;
      };
      for (int probe = 0; probe < probes; ++probe)
      {
         // the two ends: ordinary keys, keys of the model, none; in order
         // mostly, sometimes equal or the wrong way round
         std::string lower, upper;
         switch (rng() % 6)
         {
            case 0:
               break;
            case 1:
            case 2:
               lower = model_key();
               break;
            default:
               lower = probe_key(rng);
         }
         switch (rng() % 6)
         {
            case 0:
               break;
            case 1:
               upper = model_key();
               break;
            case 2:
               upper = lower;
               break;
            default:
               upper = probe_key(rng);
         }
         if (!upper.empty() && lower > upper && rng() % 8 != 0)
            std::swap(lower, upper);
         CAPTURE(lower, upper);

         // the model's answer: an iterator, end() for none
         auto from = expected.lower_bound(lower);
         auto to   = upper.empty() ? expected.end() : expected.lower_bound(upper);
         bool any  = from != expected.end() && (upper.empty() || from->first < upper);
         auto want_first = any ? from : expected.end();
         auto want_last  = any ? std::prev(to) : expected.end();

         // what the cursor is on after a search that said `has`; then a step
         auto found = [&](auto& cursor, bool has, model::const_iterator want)
         {
            REQUIRE(has == (want != expected.end()));
            ++count[has];
            if (!has)
               return;
            REQUIRE(cursor.key() == want->first);
            REQUIRE(cursor.template value<std::string>() == std::optional<std::string>{want->second});
            if (probe % 2 == 0)
            {
               auto next = std::next(want);
               REQUIRE(cursor.next() == (next != expected.end()));
               if (next != expected.end())
                  REQUIRE(cursor.key() == next->first);
               else
                  REQUIRE(cursor.is_end());
            }
            else
            {
               REQUIRE(cursor.prev() == (want != expected.begin()));
               if (want != expected.begin())
                  REQUIRE(cursor.key() == std::prev(want)->first);
               else
                  REQUIRE(cursor.is_rend());
            }
         };
         {
            auto cursor = make();
            bool has    = adb::first_in(cursor, lower, upper);
            found(cursor, has, want_first);
         }
         {
            // the same on a cursor that was somewhere else
            auto cursor = make();
            cursor.seek_last();
            bool has = adb::first_in(cursor, lower, upper);
            found(cursor, has, want_first);
         }
         {
            auto cursor = make();
            bool has    = adb::last_in(cursor, lower, upper);
            found(cursor, has, want_last);
         }
         {
            auto cursor = make();
            cursor.seek_begin();
            bool has = adb::last_in(cursor, lower, upper);
            found(cursor, has, want_last);
         }
         {
            // searches that may have found nothing, then ones that find:
            // nothing is left of the earlier ones
            auto cursor = make();
            adb::first_in(cursor, lower, upper);
            adb::last_in(cursor, lower, upper);
            REQUIRE(cursor.seek_begin() == !expected.empty());
            if (!expected.empty())
               REQUIRE(cursor.key() == expected.begin()->first);
            adb::last_in(cursor, lower, upper);
            adb::first_in(cursor, lower, upper);
            REQUIRE(cursor.seek_last() == !expected.empty());
            if (!expected.empty())
               REQUIRE(cursor.key() == expected.rbegin()->first);
         }
      }
      return count;
   }

   // The ends that are easy to get wrong, each against the model: the first
   // key and the last, a key itself as either end, the key after it, a prefix
   // of keys and the end of that prefix, no bound, the bound above every key.
   template <class Make>
   void check_named_ranges(Make&& make, const model& expected)
   {
      auto in = [&](std::string_view lower, std::string_view upper)
      {
         CAPTURE(std::string(lower), std::string(upper));
         auto from = expected.lower_bound(lower);
         auto to   = upper.empty() ? expected.end() : expected.lower_bound(upper);
         bool any  = (upper.empty() || lower < upper) && from != to;
         {
            auto cursor = make();
            REQUIRE(adb::first_in(cursor, lower, upper) == any);
            if (any)
               REQUIRE(cursor.key() == from->first);
         }
         {
            auto cursor = make();
            REQUIRE(adb::last_in(cursor, lower, upper) == any);
            if (any)
               REQUIRE(cursor.key() == std::prev(to)->first);
         }
      };
      in("", "");
      in("", psitri::above_every_key);
      in(psitri::above_every_key, "");
      in(std::string(longest_key, '\xFF'), "");
      in("", std::string(1, '\0'));
      if (expected.empty())
         return;
      const std::string first = expected.begin()->first;
      const std::string last  = expected.rbegin()->first;
      for (const auto& key : {first, last, std::next(expected.begin(), expected.size() / 2)->first})
      {
         const std::string after = key + '\0';  // the smallest key above `key`
         in(key, after);                        // the key alone
         in(key, key);                          // nothing
         in(after, key);                        // the wrong way round
         in("", key);                           // everything below it
         in("", after);                         // everything up to it
         in(key, "");                           // everything from it
         in(after, "");                         // everything above it
         in(key, psitri::above_every_key);
         in(first, key);
         in(key, last);
         // the keys it is a prefix of: [key, key with its last byte one higher)
         for (std::size_t length = 0; length <= key.size() && length <= 4; ++length)
         {
            std::string prefix = key.substr(0, length);
            std::string end    = prefix;
            while (!end.empty() && end.back() == '\xFF')
               end.pop_back();
            if (!end.empty())
               ++end.back();
            in(prefix, end);  // an empty end: nothing is above the prefix's keys
            in("", prefix);
            in(end, "");
         }
      }
   }

   void add(outcomes& total, outcomes more)
   {
      total[0] += more[0];
      total[1] += more[1];
   }
}  // namespace

TEST_CASE("Ranges: first and last of a range equal the model on a list and on merges over it",
          "[api][range-searches]")
{
   std::mt19937 rng(20261212);
   outcomes     total{};
   for (int round = 0; round < 400; ++round)
   {
      const int base_size = std::array{0, 0, 1, 3, 20, 80}[rng() % 6];
      const int writes    = std::array{0, 1, 4, 30, 120}[rng() % 5];
      model     base;
      for (int i = 0; i < base_size; ++i)
         base[probe_key(rng)] = random_value(rng);
      auto list = [&] { return list_cursor(base); };
      add(total, check_ranges(list, base, rng, 10));
      check_named_ranges(list, base);

      changes lower;
      random_changes(lower, rng, base, writes);
      if (round % 29 == 0)
         for (const auto& row : base)
         {
            lower.store.erase(row.first);
            lower.merged.erase(row.first);
         }
      auto lower_view = lower.store.freeze();
      auto merge      = [&] { return merge_over_list(lower_view, list_cursor(base)); };
      add(total, check_ranges(merge, lower.merged, rng, 40));
      check_named_ranges(merge, lower.merged);

      changes upper;
      random_changes(upper, rng, lower.merged, writes / 2);
      auto upper_view = upper.store.freeze();
      auto stacked    = [&]
      { return merge_over_merge(upper_view, merge_over_list(lower_view, list_cursor(base))); };
      add(total, check_ranges(stacked, upper.merged, rng, 20));
      check_named_ranges(stacked, upper.merged);
   }
   INFO("found nothing " << total[0] << ", found a key " << total[1]);
   REQUIRE(total[0] > 10'000);
   REQUIRE(total[1] > 10'000);
}

TEMPLATE_TEST_CASE("Ranges: first and last of a range equal the model on an engine's cursor and on merges over it",
                   "[api][range-searches]",
                   psitri::small_engine,
                   psitri::big_engine)
{
   using E  = TestType;
   using DB = psitri::database_for<E>;
   temporary_directory temp;
   auto                db = DB::open(temp.path / "db", psitri::open_mode::create_only, config<E>());
   auto                writer = db->start_write_session();
   std::mt19937        rng(78);
   outcomes            total{};
   for (int round = 0; round < 40; ++round)
   {
      model base;
      {
         auto tx = writer->start_transaction(0);
         tx.remove_range_counted("", psitri::above_every_key);
         for (int i = std::array{0, 2, 40, 400}[round % 4]; i > 0; --i)
         {
            auto key  = probe_key(rng);
            base[key] = random_value(rng);
            tx.upsert(key, base[key]);
         }
         tx.commit();
      }
      auto snapshot = writer->get_root(0);
      auto tree     = [&] { return snapshot.snapshot_cursor(); };
      add(total, check_ranges(tree, base, rng, 25));
      check_named_ranges(tree, base);

      changes lower;
      random_changes(lower, rng, base, 60);
      auto lower_view = lower.store.freeze();
      auto merge      = [&]
      { return psitri::merged_cursor<typename E::cursor>(lower_view, snapshot.snapshot_cursor()); };
      add(total, check_ranges(merge, lower.merged, rng, 25));
      check_named_ranges(merge, lower.merged);

      changes upper;
      random_changes(upper, rng, lower.merged, 40);
      auto upper_view = upper.store.freeze();
      auto stacked    = [&]
      {
         return psitri::merged_cursor<psitri::merged_cursor<typename E::cursor>>(
             upper_view,
             psitri::merged_cursor<typename E::cursor>(lower_view, snapshot.snapshot_cursor()));
      };
      add(total, check_ranges(stacked, upper.merged, rng, 25));
      check_named_ranges(stacked, upper.merged);
   }
   INFO("found nothing " << total[0] << ", found a key " << total[1]);
   REQUIRE(total[0] > 1'000);
   REQUIRE(total[1] > 1'000);
}

// Three tables of rows in the base; the delta removes every row of the first
// and of the last. A search of the middle table's range does not step over
// the removed rows of its neighbours; the same search without bounds steps
// over every one.
TEST_CASE("Ranges: a search of a range does not step over the removals outside it", "[api][range-searches]")
{
   constexpr std::size_t rows = 3000;
   model                 base;
   psitri::delta_store   store;
   for (char table : {'a', 'c'})
      for (std::size_t row = 0; row < rows; ++row)
      {
         std::string key{table, char(row >> 24), char(row >> 16), char(row >> 8), char(row)};
         store.erase(key);
         base[key] = "row";
      }
   // the middle table has no row at all
   std::size_t steps = 0;
   auto        view  = store.freeze();
   auto        make  = [&]
   {
      steps = 0;
      return psitri::merged_cursor<stepped<list_cursor>>(view, {list_cursor(base), &steps});
   };

   SECTION("forwards from the start of the middle table")
   {
      auto unbounded = make();
      REQUIRE(!unbounded.lower_bound("b"));
      REQUIRE(steps >= rows);
      auto cursor = make();
      REQUIRE(!cursor.first("b", "c"));
      REQUIRE(cursor.is_end());
      REQUIRE(steps == 0);
   }
   SECTION("backwards from the end of the middle table")
   {
      auto unbounded = make();
      REQUIRE(!unbounded.upper_bound("c"));
      REQUIRE(steps >= rows);
      auto cursor = make();
      REQUIRE(!cursor.last("b", "c"));
      REQUIRE(cursor.is_rend());
      REQUIRE(steps <= 1);
   }
   SECTION("the last table is the last of all: from the very end")
   {
      auto cursor = make();
      REQUIRE(!cursor.last("d", ""));
      REQUIRE(steps == 0);
      auto inside = make();
      REQUIRE(!inside.last("c", ""));
      REQUIRE(steps >= rows - 1);  // the removals inside the range are stepped over
      auto first = make();
      REQUIRE(!first.first("", "b"));
      REQUIRE(steps >= rows - 1);
      auto before = make();
      REQUIRE(!before.first("", "a"));
      REQUIRE(steps == 0);
   }
   SECTION("a range that holds nothing is not searched")
   {
      auto cursor = make();
      REQUIRE(!cursor.first("c", "b"));
      REQUIRE(!cursor.last("c", "c"));
      REQUIRE(steps == 0);
   }
   SECTION("what a search went over: every removal on its way, none outside its range")
   {
      auto cursor = make();
      REQUIRE(!cursor.lower_bound("b"));
      REQUIRE(cursor.skipped() == rows);
      REQUIRE(!cursor.first("b", "c"));
      REQUIRE(cursor.skipped() == 0);
      REQUIRE(!cursor.last("a", "b"));
      REQUIRE(cursor.skipped() == rows);
      REQUIRE(!cursor.upper_bound("c"));
      REQUIRE(cursor.skipped() == rows);
      REQUIRE(!cursor.first("c", "b"));  // not searched
      REQUIRE(cursor.skipped() == 0);
      REQUIRE(!cursor.seek_begin());
      REQUIRE(cursor.skipped() == 2 * rows);
      REQUIRE(!cursor.last("c", "c"));
      REQUIRE(cursor.skipped() == 0);
      // a step from an end goes over nothing, and says so
      REQUIRE(!cursor.lower_bound("b"));
      REQUIRE(cursor.skipped() == rows);
      REQUIRE(!cursor.next());
      REQUIRE(cursor.skipped() == 0);
      REQUIRE(!cursor.upper_bound("c"));
      REQUIRE(cursor.skipped() == rows);
      REQUIRE(!cursor.prev());
      REQUIRE(cursor.skipped() == 0);

      // whether or not the base has the key: these it never had
      psitri::delta_store never;
      for (int row = 0; row < 100; ++row)
      {
         auto key = "never in the base " + std::to_string(1000 + row);
         never.put(key, "x");
         never.erase(key);
      }
      never.put("z", "left");
      model       empty;
      std::size_t none = 0;
      psitri::merged_cursor<stepped<list_cursor>> over(never.freeze(), {list_cursor(empty), &none});
      REQUIRE(over.first("n", ""));
      REQUIRE(over.key() == "z");
      REQUIRE(over.skipped() == 100);
      REQUIRE(!over.first("n", "o"));
      REQUIRE(over.skipped() == 100);
      REQUIRE(over.last("n", ""));
      REQUIRE(over.skipped() == 0);
      REQUIRE(!over.prev());  // a step counts what it went over, too
      REQUIRE(over.skipped() == 100);
      REQUIRE(over.last("", ""));
      REQUIRE(over.key() == "z");
      REQUIRE(over.skipped() == 0);
      REQUIRE(none == 0);  // and the base was not turned to for any of it
   }
   SECTION("a row put in the middle table is found by all of them")
   {
      store.put("b-row", "here");
      view = store.freeze();
      {
         auto cursor = make();
         REQUIRE(cursor.first("b", "c"));
         REQUIRE(cursor.key() == "b-row");
         REQUIRE(steps == 0);
      }
      {
         auto cursor = make();
         REQUIRE(cursor.last("b", "c"));
         REQUIRE(cursor.key() == "b-row");
         REQUIRE(cursor.template value<std::string>() == std::optional<std::string>{"here"});
         REQUIRE(steps <= 1);
      }
      {
         auto cursor = make();
         REQUIRE(cursor.lower_bound("b"));
         REQUIRE(cursor.key() == "b-row");
         REQUIRE(steps == 0);  // the row is before the removals
         REQUIRE(cursor.upper_bound("c"));
         REQUIRE(cursor.key() == "b-row");
      }
      {
         // from the key found the cursor steps as from any key: out of the
         // range, over every removal, to the end
         auto cursor = make();
         REQUIRE(cursor.first("b", "c"));
         REQUIRE(!cursor.next());
         REQUIRE(cursor.is_end());
         REQUIRE(steps >= rows);
         auto back = make();
         REQUIRE(back.last("b", "c"));
         REQUIRE(!back.prev());
         REQUIRE(back.is_rend());
         REQUIRE(steps >= rows);
      }
   }
}

// The range is passed to the base: where that is a merge too, it stops at the
// ends of the range as the merge over it does. Here the removals are the lower
// merge's and the upper one has changes of its own elsewhere.
TEST_CASE("Ranges: a merge over a merge does not step over the lower one's removals outside the range",
          "[api][range-searches]")
{
   constexpr std::size_t rows = 3000;
   model                 base;
   psitri::delta_store   lower;
   for (char table : {'a', 'c'})
      for (std::size_t row = 0; row < rows; ++row)
      {
         std::string key{table, char(row >> 24), char(row >> 16), char(row >> 8), char(row)};
         lower.erase(key);
         base[key] = "row";
      }
   psitri::delta_store upper;
   upper.put("a-new", "upper");
   upper.erase("c-gone");
   std::size_t steps      = 0;
   auto        lower_view = lower.freeze();
   auto        upper_view = upper.freeze();
   using inner            = psitri::merged_cursor<stepped<list_cursor>>;
   auto make              = [&]
   {
      steps = 0;
      return psitri::merged_cursor<inner>(upper_view, inner(lower_view, {list_cursor(base), &steps}));
   };

   auto unbounded = make();
   REQUIRE(!unbounded.lower_bound("b"));
   REQUIRE(steps >= rows);
   auto back = make();
   REQUIRE(back.upper_bound("c"));
   REQUIRE(back.key() == "a-new");
   REQUIRE(steps >= rows);

   auto cursor = make();
   REQUIRE(!cursor.first("b", "c"));
   REQUIRE(steps == 0);
   REQUIRE(!cursor.last("b", "c"));
   REQUIRE(steps <= 1);

   // A row of the lower merge's in the range is found, and one put over it too.
   lower.put("b-row", "lower");
   lower_view = lower.freeze();
   {
      auto found = make();
      REQUIRE(found.first("b", "c"));
      REQUIRE(found.key() == "b-row");
      REQUIRE(found.template value<std::string>() == std::optional<std::string>{"lower"});
      REQUIRE(found.last("b", "c"));
      REQUIRE(found.key() == "b-row");
      REQUIRE(steps <= 1);
   }
}

// A merge over a merge: the upper one has an entry at the key the lower one
// is on, so it steps the lower one past it. That step is a search of the
// lower merge, and stays in the range too.
TEST_CASE("Ranges: a search of a range through two merges does not step outside it", "[api][range-searches]")
{
   constexpr std::size_t rows = 3000;
   model                 base;
   psitri::delta_store   lower;
   for (char table : {'a', 'c'})
      for (std::size_t row = 0; row < rows; ++row)
      {
         std::string key{table, char(row >> 24), char(row >> 16), char(row >> 8), char(row)};
         lower.erase(key);
         base[key] = "row";
      }
   lower.put("b-row", "here");
   std::size_t steps      = 0;
   auto        lower_view = lower.freeze();
   using inner            = psitri::merged_cursor<stepped<list_cursor>>;
   for (bool removed : {true, false})
   {
      CAPTURE(removed);
      psitri::delta_store upper;
      if (removed)
         upper.erase("b-row");
      else
         upper.put("b-row", "again");
      auto upper_view = upper.freeze();
      auto make       = [&]
      {
         steps = 0;
         return psitri::merged_cursor<inner>(upper_view, inner(lower_view, {list_cursor(base), &steps}));
      };
      auto first = make();
      REQUIRE(first.first("b", "c") == !removed);
      REQUIRE(steps <= 1);
      auto last = make();
      REQUIRE(last.last("b", "c") == !removed);
      REQUIRE(steps <= 1);
      if (!removed)
      {
         REQUIRE(last.key() == "b-row");
         REQUIRE(last.template value<std::string>() == std::optional<std::string>{"again"});
         // and without a range the steps are what they were
         auto unbounded = make();
         REQUIRE(unbounded.lower_bound("b"));
         REQUIRE(steps >= rows);
      }
   }
}

// The base may have been told to stop short of keys it has: a step from a key
// found in a range must not take the base's word for where the keys end.
TEST_CASE("Ranges: no key is before the empty key, for the step of a range too", "[api][range-searches]")
{
   // prev_from(lower) from a key is last(lower, key), and the empty key as an
   // upper bound would be no bound: the search would find the last key of all.
   model in_base{{"", "the empty key"}, {"m", "a key"}};
   model empty;
   psitri::delta_store in_delta;
   in_delta.put("", "the empty key");
   in_delta.put("m", "a key");
   psitri::delta_store nothing;
   nothing.put("z", "x");
   nothing.erase("z");
   const auto check = [](auto cursor)
   {
      REQUIRE(cursor.seek_begin());
      REQUIRE(cursor.key().empty());
      REQUIRE(!cursor.prev_from("a"));
      REQUIRE(cursor.seek_begin());
      REQUIRE(!adb::prev_from(cursor, "a"));
      REQUIRE(cursor.seek_begin());
      REQUIRE(!cursor.prev_from(""));
      REQUIRE(cursor.seek_begin());
      REQUIRE(!cursor.prev());
      // and forwards from it, which has a key to find
      REQUIRE(cursor.seek_begin());
      REQUIRE(!cursor.next_before("m"));
      REQUIRE(cursor.seek_begin());
      REQUIRE(cursor.next_before("n"));
      REQUIRE(cursor.key() == "m");
      REQUIRE(cursor.prev_from("a") == false);
      REQUIRE(cursor.upper_bound("m"));
      REQUIRE(cursor.prev_from(""));
      REQUIRE(cursor.key().empty());
   };
   SECTION("the keys are the delta's")
   {
      check(psitri::merged_cursor<list_cursor>(in_delta.freeze(), list_cursor(empty)));
   }
   SECTION("the keys are the base's")
   {
      check(psitri::merged_cursor<list_cursor>(nothing.freeze(), list_cursor(in_base)));
   }
   SECTION("through two merges")
   {
      using lower = psitri::merged_cursor<list_cursor>;
      check(psitri::merged_cursor<lower>(nothing.freeze(), lower(in_delta.freeze(), list_cursor(empty))));
   }
}

TEST_CASE("Ranges: a step from a key found in a range finds the keys beyond it", "[api][range-searches]")
{
   model               base{{"a1", "base"}, {"b1", "base"}, {"c1", "base"}, {"c2", "base"}};
   psitri::delta_store store;
   store.put("b0", "delta");
   store.put("b2", "delta");
   auto view = store.freeze();
   auto make = [&] { return merge_over_list(view, list_cursor(base)); };

   // The base has nothing in [b2, c): it says so, and is on no key.
   auto cursor = make();
   REQUIRE(cursor.first("b2", "c"));
   REQUIRE(cursor.key() == "b2");
   REQUIRE(cursor.next());
   REQUIRE(cursor.key() == "c1");
   REQUIRE(cursor.next());
   REQUIRE(cursor.key() == "c2");

   // The same backwards: nothing of the base in [b, b1).
   REQUIRE(cursor.last("b", "b1"));
   REQUIRE(cursor.key() == "b0");
   REQUIRE(cursor.prev());
   REQUIRE(cursor.key() == "a1");
   REQUIRE(!cursor.prev());

   // A value read between the search and the step changes nothing.
   REQUIRE(cursor.first("b2", "c"));
   REQUIRE(cursor.template value<std::string>() == std::optional<std::string>{"delta"});
   REQUIRE(cursor.template get<std::string>("a1") == std::optional<std::string>{"base"});
   REQUIRE(cursor.key() == "b2");
   REQUIRE(cursor.prev());
   REQUIRE(cursor.key() == "b1");
   REQUIRE(cursor.template value<std::string>() == std::optional<std::string>{"base"});
}
