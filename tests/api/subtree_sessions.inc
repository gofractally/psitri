// Roots written by write sessions of their own, stored as subtrees by another session.
// (Included at the end of large_engine_crash.cpp: the cases use its children, its
// reference-count audit and its content hash.)
//
// The pattern: every writer thread has a write session and a root of its own, and the
// writers run at the same time. What a writer has committed is read-only, and a session
// that did not write it stores it as a VALUE of a tree of its own (a subtree), which adds
// a reference. The cases here check, with readers running beside the writers:
//
//  1. two sessions on two threads each publish their own root, concurrently;
//  2. a third session, on a third thread, stores the committed roots of the first two as
//     subtrees of its root, obtaining them in each way the API offers (get_root through its
//     own session, adopt() of a shared_tree the writer shared, adopt() of a shared_tree a
//     read session took), and every reference count is what a walk from the roots finds;
//  3. what was stored stays as it was while the session that built it writes new versions
//     of its root, after that session is destroyed, and after its root is emptied;
//  4. two trees (forks) hold different committed versions of one root as subtrees; dropping
//     one releases only what the other does not hold;
//  5. all of it is there after a clean close and reopen and after the process is killed
//     with every thread at work; when the last holder is removed nothing stays allocated;
//  6. readers on other threads see only whole committed versions throughout.
//
// Every version k of a writer's root is a function of (seed, root, k) and carries k under
// "~seq", so whoever finds a tree of that lineage anywhere, at any time, knows what it must
// hold: the content hash of each version is computed from a model before anything runs.
//
// Environment: LGE_CRASH_SEED (shared with the rest of this file) seeds the workload.
//   STS_PUBLICATIONS  publications per writer in a life that is not killed (default 300)
//   STS_DEATHS        how many times the store is killed in the [death] case (default 2, at most 3)

namespace
{
   namespace sts
   {
      constexpr uint32_t top_root = 0, root_a = 1, root_b = 2, fork_x = 5, fork_y = 6;
      constexpr uint32_t window  = 8;    // revisions the top root keeps
      constexpr uint64_t max_seq = 900;  // versions of a lineage the model knows
      constexpr uint32_t keyspace = 6000;
      const char* const  seq_key  = "~seq";
      const char* const  n_key    = "~n";

      uint64_t seed() { return env_u64("LGE_CRASH_SEED", 1) + 0x5357; }

      std::string u64_bytes(uint64_t v) { return std::string(reinterpret_cast<const char*>(&v), 8); }
      std::string data_key(uint32_t i)
      {
         char text[24];
         std::snprintf(text, sizeof(text), "k/%08x", uint32_t(mix(i, 77)));
         return text;
      }
      std::string rev_key(uint64_t n, char which)
      {
         char text[24];
         std::snprintf(text, sizeof(text), "rev/%06u/%c", unsigned(n), which);
         return text;
      }

      using model = std::map<std::string, std::string>;
      struct no_handle
      {
         void upsert(std::string_view, std::string_view) {}
         int  remove(std::string_view) { return 0; }
      };

      // Publication k of `root`: on the store through `h`, and on the model.
      template <class H>
      void publication(H& h, model* m, uint32_t root, uint64_t k)
      {
         std::mt19937_64 rng(mix(seed(), root, k));
         const uint32_t  ops = 20 + uint32_t(rng() % 60);
         for (uint32_t op = 0; op < ops; ++op)
         {
            const uint64_t    r   = rng();
            const std::string key = data_key(uint32_t(r % keyspace));
            if ((r >> 32) % 10 < 7)
            {
               const size_t size = (r >> 40) % 32 == 0 ? 1000 + (r >> 44) % 3000 : (r >> 44) % 120;
               std::string  v(size, '\0');
               for (size_t j = 0; j < size; ++j)
                  v[j] = char((r >> 36) + j * 7 + (j >> 8));
               h.upsert(key, v);
               if (m)
                  (*m)[key] = std::move(v);
            }
            else
            {
               h.remove(key);
               if (m)
                  m->erase(key);
            }
         }
         h.upsert(seq_key, u64_bytes(k));
         if (m)
            (*m)[seq_key] = u64_bytes(k);
      }

      // The content hash (content_hash's) of every version of both lineages.
      struct expectations
      {
         std::vector<uint64_t> hash[2];  // [root - root_a][version]
      };
      const expectations& expected()
      {
         static const expectations table = [] {
            expectations out;
            for (uint32_t root : {root_a, root_b})
            {
               model     m;
               no_handle none;
               auto&     hashes = out.hash[root - root_a];
               for (uint64_t k = 0; k <= max_seq; ++k)
               {
                  if (k)
                     publication(none, &m, root, k);
                  uint64_t h = 0x1234;
                  for (auto& [key, value] : m)
                  {
                     h = mix(h, hash_bytes(key));
                     h = mix(h, hash_bytes(value), 1);
                  }
                  hashes.push_back(h);
               }
            }
            return out;
         }();
         return table;
      }

      // A tree of one of the lineages, wherever it was found: which version it says it is,
      // and that it holds exactly that version.
      template <class Cursor>
      uint64_t version_of(Cursor& c, uint32_t root, const std::string& where)
      {
         const uint64_t seq = stored_u64(c, seq_key);
         if (seq > max_seq)
            child_fail(where + ": says it is version " + std::to_string(seq));
         uint64_t       keys = 0;
         const uint64_t hash = content_hash(c, keys);
         if (hash != expected().hash[root - root_a][seq])
            child_fail(where + ": does not hold what version " + std::to_string(seq) + " of root " +
                       std::to_string(root) + " held (" + std::to_string(keys) + " keys)");
         return seq;
      }

      struct holder
      {
         std::string key;
         uint64_t    seq = 0;
         bool        operator==(const holder&) const = default;
      };
      struct summary
      {
         uint64_t                n = 0;  // revisions the top root has taken
         std::vector<holder>     held;   // its subtrees, in key order
         uint64_t                seq_a = 0, seq_b = 0;
         std::optional<uint64_t> x, y;   // the version of root a each fork holds
      };
      struct expect
      {
         bool whole_window = true;  // the top root holds exactly its last `window` revisions
         bool roots_ahead  = true;  // no holder is ahead of the root it was taken from
      };

      // Everything the store holds of the pattern, each tree checked against its version.
      summary verify(engine::read_session& rs, const std::string& when, expect e = {})
      {
         summary out;
         {
            auto c = rs.create_cursor(top_root);
            out.n  = stored_u64(c, n_key);
            for (bool ok = c.seek_begin(); ok; ok = c.next())
            {
               const std::string key(c.key());
               if (key == n_key)
                  continue;
               check(key.size() == 12 && key.starts_with("rev/") &&
                         (key.back() == 'a' || key.back() == 'b'),
                     when + ": the top root has a key that is not a revision's");
               check(c.is_subtree(), when + ": " + key + " is not a subtree");
               auto sub = c.subtree_cursor();  // through this reader's own session
               out.held.push_back(
                   {key, version_of(sub, key.back() == 'a' ? root_a : root_b, when + ": " + key)});
            }
            if (e.whole_window)
            {
               std::vector<std::string> want;
               for (uint64_t n = out.n > window ? out.n - window : 0; n < out.n; ++n)
                  want.push_back(rev_key(n, 'a')), want.push_back(rev_key(n, 'b'));
               bool same = want.size() == out.held.size();
               for (size_t i = 0; same && i < want.size(); ++i)
                  same = want[i] == out.held[i].key;
               check(same, when + ": the top root, at " + std::to_string(out.n) +
                               " revisions, holds " + std::to_string(out.held.size()) +
                               " subtrees that are not those of its last revisions");
            }
         }
         auto fork = [&](uint32_t root) -> std::optional<uint64_t> {
            auto c = rs.create_cursor(root);
            if (!c.find("x"))
               return std::nullopt;
            const std::string where = when + ": fork " + std::to_string(root);
            check(c.is_subtree(), where + " holds a value where its subtree was");
            auto sub = c.subtree_cursor();  // through this reader's own session
            return version_of(sub, root_a, where);
         };
         out.x = fork(fork_x);
         out.y = fork(fork_y);
         // The lineages' own roots last: they only move forward.
         {
            auto a    = rs.create_cursor(root_a);
            out.seq_a = version_of(a, root_a, when + ": root " + std::to_string(root_a));
            auto b    = rs.create_cursor(root_b);
            out.seq_b = version_of(b, root_b, when + ": root " + std::to_string(root_b));
         }
         if (e.roots_ahead)
         {
            for (auto& h : out.held)
               check(h.seq <= (h.key.back() == 'a' ? out.seq_a : out.seq_b),
                     when + ": " + h.key + " holds a version its root has not published");
            check((!out.x || *out.x <= out.seq_a) && (!out.y || *out.y <= out.seq_a),
                  when + ": a fork holds a version its root has not published");
         }
         return out;
      }

      template <class Tree>
      uint64_t stored_seq(const Tree& t, const char* key)
      {
         auto v = t.template get<std::string>(key);
         if (!v)
            return 0;
         check(v->size() == 8, "a bookkeeping key is not 8 bytes");
         uint64_t out;
         std::memcpy(&out, v->data(), 8);
         return out;
      }

      // The writers of root a and b, the session that stores their roots as subtrees, and
      // readers, each on a thread of its own with a session of its own.
      struct workload
      {
         database&             db;
         std::atomic<bool>     stop_writers{false}, stop_collector{false}, stop_readers{false};
         std::atomic<uint64_t> published[2] = {};  // the version each writer last committed
         std::atomic<uint64_t> revisions{0};       // revisions stored in this life
         std::atomic<uint64_t> reads{0};
         std::atomic<uint32_t> writers_running{0};
         std::mutex            mutex;
         engine::shared_tree   latest[2];  // what each writer shared after its last commit
         int                   ack_fd = -1;
         std::vector<std::thread> writers, readers;
         std::thread              collector;

         explicit workload(database& d) : db(d) {}

         void write(uint32_t root, uint64_t publications)
         {
            const uint32_t i  = root - root_a;
            auto           ws = db.start_write_session();
            uint64_t       k  = stored_seq(ws->get_root(root), seq_key);
            if (k)
            {
               auto            shared = ws->share(ws->get_root(root));
               std::lock_guard lock(mutex);
               latest[i] = std::move(shared);
            }
            published[i] = k;
            for (uint64_t done = 0; done < publications && !stop_writers && k < max_seq; ++done)
            {
               // (paced by the collector, so that every life interleaves the two)
               while (done > 2 * (revisions.load() + 2) && !stop_writers)
                  std::this_thread::yield();
               ++k;
               {
                  auto tx = ws->start_transaction(root);
                  publication(tx, nullptr, root, k);
                  tx.commit();
               }
               {
                  // committed, so read-only: hand it to whoever wants to hold it
                  auto            shared = ws->share(ws->get_root(root));
                  std::lock_guard lock(mutex);
                  latest[i] = std::move(shared);  // (drops the version shared before)
               }
               published[i] = k;
               throttle(db);
            }
            --writers_running;
         }  // the writer's session ends here; what it shared and what was stored stay

         void collect()
         {
            auto wc = db.start_write_session();
            auto rc = db.start_read_session();
            while ((published[0] == 0 || published[1] == 0) && !stop_collector)
               std::this_thread::yield();
            uint64_t n = stored_seq(wc->get_root(top_root), n_key);
            // A committed root of another session, as a tree of this one: three ways.
            auto take = [&](uint32_t root, uint64_t how) {
               if (how % 3 == 1)
               {
                  engine::shared_tree shared;
                  {
                     std::lock_guard lock(mutex);
                     shared = latest[root - root_a];
                  }
                  if (shared)
                     return wc->adopt(shared);
               }
               if (how % 3 == 2)
                  return wc->adopt(rc->get_root(root));
               return wc->get_root(root);
            };
            uint64_t taken = 0;  // what the writers had published at the last revision
            while (!stop_collector)
            {
               // every revision takes something new for as long as a writer is at work
               while (published[0] + published[1] == taken && writers_running && !stop_collector)
                  std::this_thread::yield();
               taken = published[0] + published[1];
               for (auto [fork, every] : {std::pair{fork_x, 3u}, std::pair{fork_y, 4u}})
                  if (n % every == 0)
                  {
                     auto tx = wc->start_transaction(fork);
                     tx.upsert_subtree("x", take(root_a, n / every + fork));
                     tx.upsert(n_key, u64_bytes(n));
                     tx.commit();
                  }
               {
                  auto tx = wc->start_transaction(top_root);
                  auto a  = take(root_a, n);
                  auto b  = take(root_b, n / 3 + 1);
                  if (n % 2)
                  {
                     tx.upsert_subtree(rev_key(n, 'a'), a);  // a share of the tree in hand
                     tx.upsert_subtree(rev_key(n, 'b'), std::move(b));
                  }
                  else
                  {
                     tx.upsert_subtree(rev_key(n, 'a'), std::move(a));
                     tx.upsert_subtree(rev_key(n, 'b'), b);
                  }
                  if (n >= window)
                     check(tx.remove(rev_key(n - window, 'a')) == 0 &&
                               tx.remove(rev_key(n - window, 'b')) == 0,
                           "a revision the top root held is not there to remove");
                  tx.upsert(n_key, u64_bytes(n + 1));
                  tx.commit();
               }
               ++n;
               if (ack_fd >= 0 && ::write(ack_fd, &n, 8) != 8)
                  child_fail("cannot report a revision");
               ++revisions;
               throttle(db);
            }
         }

         void read()
         {
            auto rs = db.start_read_session();
            while (!stop_readers)
            {
               verify(*rs, "a reader beside the writers");
               // and what a writer shared, whether or not its session still exists
               for (uint32_t i = 0; i < 2; ++i)
               {
                  engine::shared_tree shared;
                  {
                     std::lock_guard lock(mutex);
                     shared = latest[i];
                  }
                  if (!shared)
                     continue;
                  auto c = rs->create_cursor(shared);
                  version_of(c, root_a + i, "a shared version of root " + std::to_string(root_a + i));
               }
               ++reads;
            }
         }

         void start(uint64_t publications, uint32_t reader_count = 2)
         {
            writers_running = 2;
            for (uint32_t root : {root_a, root_b})
               writers.emplace_back([this, root, publications] { write(root, publications); });
            collector = std::thread([this] { collect(); });
            for (uint32_t i = 0; i < reader_count; ++i)
               readers.emplace_back([this] { read(); });
         }
         // The writers run to their end and their sessions are destroyed; the collector
         // goes on until it has `least` revisions of this life, the readers a while longer.
         void finish(uint64_t least)
         {
            for (auto& w : writers)
               w.join();
            while (revisions < least)
               std::this_thread::sleep_for(std::chrono::milliseconds(1));
            stop_collector = true;
            collector.join();
            const uint64_t reads_then = reads;
            for (int i = 0; i < 30000 && reads < reads_then + 4; ++i)
               std::this_thread::sleep_for(std::chrono::milliseconds(1));
            stop_readers = true;
            for (auto& r : readers)
               r.join();
            check(reads >= reads_then + 4, "the readers made no progress after the writers ended");
            std::lock_guard lock(mutex);
            for (auto& shared : latest)
               shared.reset();
         }
      };

      uint64_t objects(database& db)
      {
         auto&      alloc    = db.underlying_allocator();
         const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(30);
         while (alloc.total_pending_releases() != 0 && std::chrono::steady_clock::now() < deadline)
            std::this_thread::sleep_for(std::chrono::milliseconds(1));
         return alloc.total_allocated_objects();
      }
      summary verify_now(database& db, const std::string& when, expect e = {})
      {
         auto rs = db.start_read_session();
         return verify(*rs, when, e);
      }
      // On a thread and a write session of its own, which end with the call.
      template <class Fn>
      void in_session(database& db, Fn&& fn)
      {
         std::thread([&] {
            auto ws = db.start_write_session();
            fn(*ws);
         }).join();
      }

      // With the store at rest (no session, no thread of the workload): the lineage of root a
      // moves on and is then emptied while the top root and two forks hold versions of it;
      // then the holders go, one at a time, and at the end nothing is allocated.
      void isolate_and_release(database& db)
      {
         const summary start = verify_now(db, "at rest");
         check(!start.held.empty() && start.seq_a > 0 && start.seq_b > 0,
               "the store holds nothing to check");
         audit_clean(db, "with roots held as subtrees");

         // Two forks of one lineage: x takes the version root a is at, y a later one.
         in_session(db, [&](engine::write_session& ws) {
            auto tx = ws.start_transaction(fork_x);
            tx.upsert_subtree("x", ws.get_root(root_a));
            tx.upsert("own", "fork x");
            tx.commit();
         });
         {
            // root a is written on by a new session while a reader checks every holder
            std::atomic<bool> done{false};
            uint64_t          reads = 0;
            std::thread       reader([&] {
               auto rs = db.start_read_session();
               while (!done)
               {
                  auto now = verify(*rs, "while root a moves on");
                  check(now.held == start.held, "a held subtree changed while its root moved on");
                  check(now.x == std::optional<uint64_t>(start.seq_a),
                        "fork x changed while its root moved on");
                  ++reads;
               }
            });
            in_session(db, [&](engine::write_session& ws) {
               for (uint64_t k = start.seq_a + 1; k <= start.seq_a + 30; ++k)
               {
                  auto tx = ws.start_transaction(root_a);
                  publication(tx, nullptr, root_a, k);
                  tx.commit();
               }
               while (reads < 3)
                  std::this_thread::yield();
            });
            done = true;
            reader.join();
         }
         in_session(db, [&](engine::write_session& ws) {
            auto tx = ws.start_transaction(fork_y);
            tx.upsert_subtree("x", ws.get_root(root_a));
            tx.upsert("own", "fork y");
            tx.commit();
         });
         // The lineage's own root is emptied key by key, then dropped, by one more session.
         in_session(db, [&](engine::write_session& ws) {
            {
               auto     tx      = ws.start_transaction(root_a);
               uint64_t removed = 0;
               for (bool more = true; more;)
               {
                  auto c = tx.snapshot_cursor();
                  more   = c.seek_begin();
                  if (more)
                     removed += tx.remove_range_counted(std::string(c.key()), psitri::above_every_key);
               }
               check(removed > 0, "root a had no keys to remove");
               tx.commit();
            }
            auto tx = ws.start_transaction(root_a);
            tx.primary().set_root({});
            tx.commit();
         });
         const expect behind{.whole_window = true, .roots_ahead = false};
         summary      now = verify_now(db, "after root a moved on and was emptied", behind);
         check(now.held == start.held, "a held subtree changed after its root was emptied");
         check(now.seq_a == 0, "root a is not empty");
         check(now.x == std::optional<uint64_t>(start.seq_a) &&
                   now.y == std::optional<uint64_t>(start.seq_a + 30),
               "the forks do not hold the two versions they took");
         audit_clean(db, "after the lineage's root was emptied");

         // Dropping one fork leaves the other, and everything else, as it was.
         uint64_t before = objects(db);
         for (uint32_t fork : {fork_x, fork_y})
         {
            in_session(db, [&](engine::write_session& ws) {
               auto tx = ws.start_transaction(fork);
               if (fork == fork_x)
                  tx.primary().set_root({});  // the whole fork
               else
                  check(tx.remove("x") == 0, "fork y has no subtree to remove");  // only the subtree
               tx.commit();
            });
            now = verify_now(db, "after fork " + std::to_string(fork) + " was dropped", behind);
            check(now.held == start.held, "a held subtree changed when a fork was dropped");
            check(!now.x && (fork == fork_y ? !now.y
                                            : now.y == std::optional<uint64_t>(start.seq_a + 30)),
                  "dropping a fork did not leave the other as it was");
            audit_clean(db, "after fork " + std::to_string(fork) + " was dropped");
            const uint64_t after = objects(db);
            check(after < before, "dropping a fork released nothing");
            before = after;
         }

         // The top root's holders go one at a time; the rest stay whole.
         const expect partial{.whole_window = false, .roots_ahead = false};
         auto         left = start.held;
         std::mt19937_64 rng(mix(seed(), 0xD0, left.size()));
         while (!left.empty())
         {
            const size_t      at  = size_t(rng() % left.size());
            const std::string key = left[at].key;
            left.erase(left.begin() + long(at));
            in_session(db, [&](engine::write_session& ws) {
               auto tx = ws.start_transaction(top_root);
               check(tx.remove(key) == 0, "a held subtree is not there to remove");
               tx.commit();
            });
            now = verify_now(db, "after " + key + " was removed", partial);
            check(now.held == left, "removing one subtree changed which others are held");
            if (left.size() % 4 == 0)
               audit_clean(db, "after " + key + " was removed");
         }
         in_session(db, [&](engine::write_session& ws) {
            for (uint32_t root : {top_root, root_b, fork_y})
            {
               auto tx = ws.start_transaction(root);
               tx.primary().set_root({});
               tx.commit();
            }
         });
         audit_clean(db, "after the last holder was removed");
         const uint64_t at_end = objects(db);
         check(at_end == 0, std::to_string(at_end) +
                                " objects are allocated after every root was dropped");
      }

      uint64_t publications() { return env_u64("STS_PUBLICATIONS", 300); }

      void report(int fd, const summary& s)
      {
         uint64_t hash = mix(s.n, s.seq_a, s.seq_b);
         for (auto& h : s.held)
            hash = mix(hash, hash_bytes(h.key), h.seq);
         hash = mix(hash, s.x.value_or(~0ull), s.y.value_or(~0ull));
         if (::write(fd, &hash, 8) != 8)
            child_fail("cannot report");
      }
   }  // namespace sts
}  // namespace

TEST_CASE("large engine: roots two sessions write at once are stored as subtrees by a third",
          "[large-crash][subtree-sessions]")
{
   sts::expected();
   temporary_directory      dir;
   std::vector<std::string> notes;
   g_notes            = &notes;
   const auto failure = in_child([&] {
      g_segment_file = dir.path / "segs";
      auto db = database::open(dir.path, psitri::open_mode::create_only, store_config());
      {
         sts::workload w(*db);
         w.start(sts::publications());
         w.finish(sts::publications() / 4);
         check(w.published[0] == sts::publications() && w.published[1] == sts::publications(),
               "a writer did not publish all its versions");
         note(std::to_string(w.revisions.load()) + " revisions stored, " +
              std::to_string(w.reads.load()) + " whole-store reads beside the writers");
      }
      sts::isolate_and_release(*db);
   }, 300);
   g_notes = nullptr;
   for (auto& n : notes)
      std::printf("subtree sessions: %s\n", n.c_str());
   REQUIRE(failure == "");
}

TEST_CASE("large engine: subtrees taken from other sessions' roots are there after a clean close",
          "[large-crash][subtree-sessions][reopen]")
{
   sts::expected();
   temporary_directory dir;
   int                 pipe_fds[2];
   REQUIRE(::pipe(pipe_fds) == 0);
   auto failure = in_child([&] {
      g_segment_file = dir.path / "segs";
      auto db = database::open(dir.path, psitri::open_mode::create_only, store_config());
      {
         sts::workload w(*db);
         w.start(sts::publications());
         w.finish(sts::publications() / 4);
      }
      sts::report(pipe_fds[1], sts::verify_now(*db, "before the close"));
   }, 300);
   REQUIRE(failure == "");
   uint64_t before = 0;
   REQUIRE(::read(pipe_fds[0], &before, 8) == 8);
   wait_for_store_lock(dir.path);
   REQUIRE(database::closed_cleanly(dir.path));

   // Twice: a reopen that only reads and closes, then one that takes the store apart.
   for (int pass = 0; pass < 2; ++pass)
   {
      failure = in_child([&] {
         g_segment_file = dir.path / "segs";
         auto db = database::open(dir.path, psitri::open_mode::open_existing, store_config());
         check(db->prior_shutdown() == sal::shutdown_state::clean &&
                   db->recovery_performed() == sal::recovery_mode::none,
               "the store was not found closed, or was recovered");
         sts::report(pipe_fds[1], sts::verify_now(*db, "after the reopen"));
         audit_clean(*db, "after the reopen");
         if (pass == 1)
            sts::isolate_and_release(*db);
      }, 300);
      REQUIRE(failure == "");
      uint64_t after = 0;
      REQUIRE(::read(pipe_fds[0], &after, 8) == 8);
      REQUIRE(after == before);
      wait_for_store_lock(dir.path);
   }
   ::close(pipe_fds[0]);
   ::close(pipe_fds[1]);
}

TEST_CASE("large engine: subtrees taken from other sessions' roots survive the death of the "
          "process",
          "[large-crash][subtree-sessions][death]")
{
   sts::expected();
   temporary_directory dir;
   const uint64_t      deaths = std::min<uint64_t>(env_u64("STS_DEATHS", 2), 3);  // (max_seq)
   int                 pipe_fds[2];
   REQUIRE(::pipe(pipe_fds) == 0);
   REQUIRE(::fcntl(pipe_fds[0], F_SETFL, O_NONBLOCK) == 0);
   uint64_t acknowledged = 0;  // revisions whose commit returned, over all lives
   for (uint64_t life = 0; life < deaths; ++life)
   {
      // A life that is killed with both writers, the collector and the readers at work.
      const auto failure = in_child([&] {
         g_segment_file = dir.path / "segs";
         auto db = database::open(dir.path, psitri::open_mode::create_or_open, store_config());
         if (life)
         {
            check(db->recovery_performed() == sal::recovery_mode::app_crash,
                  "the store of a killed process was not recovered");
            const auto found = sts::verify_now(*db, "after death " + std::to_string(life));
            check(found.n >= acknowledged,
                  "the top root is at " + std::to_string(found.n) + " revisions, " +
                      std::to_string(acknowledged) + " were acknowledged");
            audit_clean(*db, "after death " + std::to_string(life));
         }
         sts::workload w(*db);
         w.ack_fd = pipe_fds[1];
         w.start(sts::max_seq);
         const uint64_t die_at = 60 + mix(sts::seed(), life) % 60;
         while (w.revisions < die_at)
            std::this_thread::sleep_for(std::chrono::milliseconds(1));
         check(w.writers_running == 2, "a writer ended before the death");
         ::kill(::getpid(), SIGKILL);
      }, 300);
      REQUIRE(failure == "the child died of signal 9");
      for (uint64_t n; ::read(pipe_fds[0], &n, 8) == 8;)
         acknowledged = std::max(acknowledged, n);
      REQUIRE(acknowledged > 0);
      wait_for_store_lock(dir.path);
      REQUIRE_FALSE(database::closed_cleanly(dir.path));
   }
   // The last life: recovered, checked, and taken apart until nothing is allocated.
   std::vector<std::string> notes;
   g_notes            = &notes;
   const auto failure = in_child([&] {
      g_segment_file = dir.path / "segs";
      auto db = database::open(dir.path, psitri::open_mode::open_existing, store_config());
      check(db->recovery_performed() == sal::recovery_mode::app_crash,
            "the store of a killed process was not recovered");
      const auto found = sts::verify_now(*db, "after the last death");
      check(found.n >= acknowledged, "the top root is at " + std::to_string(found.n) +
                                         " revisions, " + std::to_string(acknowledged) +
                                         " were acknowledged");
      audit_clean(*db, "after the last death");
      note("recovered at " + std::to_string(found.n) + " revisions (" +
           std::to_string(acknowledged) + " acknowledged), root a at version " +
           std::to_string(found.seq_a) + ", root b at " + std::to_string(found.seq_b));
      sts::isolate_and_release(*db);
   }, 300);
   g_notes = nullptr;
   for (auto& n : notes)
      std::printf("subtree sessions: %s\n", n.c_str());
   REQUIRE(failure == "");
   ::close(pipe_fds[0]);
   ::close(pipe_fds[1]);
}

// A cursor's subtree() hands back a handle to the nested tree, and the handle makes cursors
// (snapshot_cursor) and reads (get, count_keys). A reader thread's cursor reads through that
// thread's own session; what its handle makes must as well. It used the store's own session
// instead, the one every reader's cursor names as its engine, so two reader threads
// descending into subtrees that way were inside one session at once (its pointer's count
// is not atomic, nor is anything else of a session): the process died of a double free or
// a fault within milliseconds.
TEST_CASE("large engine: reader threads descend into subtrees through their cursor's handle",
          "[large-crash][subtree-sessions][reader-handle]")
{
   temporary_directory dir;
   const auto failure = in_child([&] {
      auto db = database::open(dir.path, psitri::open_mode::create_only, store_config());
      constexpr uint32_t subtrees = 64;
      {
         auto ws = db->start_write_session();
         auto tx = ws->start_transaction(0);
         for (uint32_t j = 0; j < subtrees; ++j)
            tx.upsert_subtree("s/" + std::to_string(100 + j), small_tree(*ws, j));
         tx.commit();
      }
      std::atomic<bool>        go{false};
      std::vector<std::thread> readers;
      for (uint32_t t = 0; t < 4; ++t)
         readers.emplace_back([&] {
            auto rs = db->start_read_session();
            while (!go)
               std::this_thread::yield();
            for (uint32_t round = 0; round < 300; ++round)
            {
               auto     c = rs->create_cursor(0);
               uint32_t j = 0;
               for (bool ok = c.seek_begin(); ok; ok = c.next(), ++j)
               {
                  check(c.is_subtree(), "a subtree reads back as a value");
                  auto           handle = c.subtree();
                  const std::string want(size_t(10 + 7 * 5), char('a' + j % 26));
                  check(handle.count_keys() == 40, "a subtree does not have its 40 keys");
                  check(handle.template get<std::string>("sub/7") == std::optional<std::string>(want),
                        "a subtree's key does not hold its value");
                  auto     sub = handle.snapshot_cursor();
                  uint32_t n   = 0;
                  for (bool more = sub.seek_begin(); more; more = sub.next())
                     n += sub.template value<std::string>().has_value();
                  check(n == 40, "a walk of a subtree does not find its 40 values");
               }
               check(j == subtrees, "the root does not hold its subtrees");
            }
         });
      go = true;
      for (auto& r : readers)
         r.join();
      audit_clean(*db, "after the readers");
   });
   REQUIRE(failure == "");
}
