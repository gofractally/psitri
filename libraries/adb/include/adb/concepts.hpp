// adb — abstract database concepts: the engine shape every psitri library
// implements (database → sessions → transactions → cursors + the locked
// concept extensions). Enforced by the compiler, not convention: every
// engine static_asserts these and the behavioral battery instantiates
// against them, so drift is a compile error naming the class, not a
// harness surprise. Zero dependencies beyond the standard library.
#pragma once
#include <adb/value_range.hpp>
#include <concepts>
#include <cstdint>
#include <filesystem>
#include <memory>
#include <optional>
#include <type_traits>
#include <utility>
#include <string>
#include <string_view>

namespace adb
{
   // Base forward cursor. Positioning returns bool (landed-on-a-key) — a void
   // return passes a naive `c.seek_begin();` check but can't drive a merge
   // (`bool more = c.seek_begin()`), so it is REQUIRED here: an engine whose
   // cursor returns void is not composable, and that must be a compile error
   // at conformance, not a surprise at the first delta_art instantiation.
   template <class C>
   concept kv_cursor = requires(C c, std::string_view k) {
      { c.seek_begin() } -> std::convertible_to<bool>;
      { c.lower_bound(k) } -> std::convertible_to<bool>;
      { c.next() } -> std::convertible_to<bool>;
      { c.is_end() } -> std::convertible_to<bool>;
      { c.key() } -> std::convertible_to<std::string_view>;
      c.template value<std::string>();  // optional-like result
   };

   // Mergeable cursor: the full bidirectional surface a tiered/merge engine
   // (delta_art) drives — reverse iteration, point reads, subtree probe. An
   // engine usable as a delta_art tier MUST satisfy this; the base kv_cursor
   // alone does not (delta_art static_asserts this on its W and B cursors).
   template <class C>
   concept mergeable_cursor = kv_cursor<C> && requires(C c, std::string_view k) {
      { c.seek_last() } -> std::convertible_to<bool>;
      { c.upper_bound(k) } -> std::convertible_to<bool>;
      { c.prev() } -> std::convertible_to<bool>;
      { c.is_rend() } -> std::convertible_to<bool>;
      { c.is_subtree() } -> std::convertible_to<bool>;
      { c.get_value([](std::string_view) {}) } -> std::convertible_to<bool>;
      { c.get(k, [](std::string_view) {}) } -> std::convertible_to<bool>;
      { c.template get<std::string>(k) };  // optional-like
   };

   // The searches of a range. `first(lower, upper)` is the first key k with
   // lower <= k < upper and `last(lower, upper)` the last one: `lower` and
   // `upper` are the two ends of the range searched, not the names of
   // std::map's searches. An empty `upper` is no upper bound and an empty
   // `lower` is the start (unlike remove_range and count_keys of an engine,
   // where an empty bound has no special meaning); a range that holds nothing
   // (`upper` not empty and lower >= upper) is not searched.
   //
   // From a key that was found the cursor reads and steps as after any search,
   // out of the range too. After a search that found nothing its place is not
   // defined: search again.
   //
   // A cursor that looks at keys one by one on its way (a merge that steps over
   // removed keys) looks at none outside the range.
   //
   // The far bound (`upper` of first, `lower` of last) is compared with the key
   // found, after the cursor has moved: it must not be a view of the cursor's
   // own key(), which a tree cursor keeps only until it moves. (As with any
   // search key that is read after the move. psitri::merged_cursor keeps its
   // key apart and takes such a view for either bound.)
   template <class C>
   concept ranged_cursor = mergeable_cursor<C> && requires(C c, std::string_view k) {
      { c.first(k, k) } -> std::convertible_to<bool>;
      { c.last(k, k) } -> std::convertible_to<bool>;
   };

   // The two searches for any mergeable cursor: its own when it has them, and
   // otherwise a search from one end and a comparison with the other, which is
   // all that a cursor whose searches go straight to their key needs.
   //
   // A cursor that is itself a merge and has no first and last of its own is
   // answered rightly by these and no more: its search from one end steps over
   // its removed keys wherever they are, past the other end too. (As this is
   // written: the dwal's merge cursor, the cursors of its byte_engine that
   // stand on it, and delta_art's tiered cursor.)
   template <mergeable_cursor C>
   bool first_in(C& c, std::string_view lower, std::string_view upper)
   {
      if constexpr (ranged_cursor<C>)
         return c.first(lower, upper);
      else
      {
         if (!upper.empty() && lower >= upper)
            return false;
         if (!(lower.empty() ? c.seek_begin() : c.lower_bound(lower)))
            return false;
         return upper.empty() || std::string_view(c.key()) < upper;
      }
   }
   template <mergeable_cursor C>
   bool last_in(C& c, std::string_view lower, std::string_view upper)
   {
      if constexpr (ranged_cursor<C>)
         return c.last(lower, upper);
      else
      {
         if (upper.empty())
         {
            if (!c.seek_last())
               return false;
         }
         else
         {
            if (lower >= upper)
               return false;
            // upper_bound is the last key at or before its argument.
            if (!c.upper_bound(upper))
               return false;
            if (std::string_view(c.key()) == upper && !c.prev())
               return false;
         }
         return std::string_view(c.key()) >= lower;
      }
   }

   // The step of a search of a range, from a key the cursor is on: the next
   // key if it is before `upper`, the key before it if it is at or after
   // `lower` (empty: no bound). next() and prev() for a cursor whose step has
   // no work to do beyond the range: whoever asks compares the key it lands on
   // with the bound. A merge has its own (next_before, prev_from), as it has
   // its own first and last. After one that found nothing the cursor's place
   // is not defined.
   template <mergeable_cursor C>
   bool next_before(C& c, std::string_view upper)
   {
      if constexpr (requires {
                       { c.next_before(upper) } -> std::convertible_to<bool>;
                    })
         return c.next_before(upper);
      else
         return c.next();
   }
   template <mergeable_cursor C>
   bool prev_from(C& c, std::string_view lower)
   {
      if constexpr (requires {
                       { c.prev_from(lower) } -> std::convertible_to<bool>;
                    })
         return c.prev_from(lower);
      else
         return c.prev();
   }

   template <class T>
   concept kv_tree = requires(const T t) {
      { t.snapshot_cursor() } -> kv_cursor;
   };

   // An owned snapshot usable as a shared warm/merge leg: COPYABLE (multiple
   // holders — merger flush cursor, reader/writer warm legs — each keep it
   // alive) and readable through a mergeable cursor. delta_art's warm handle
   // (get_root's return) must satisfy this; a move-only one-ref tree does not.
   template <class T>
   concept shared_snapshot = std::copy_constructible<T> && requires(const T t) {
      { t.snapshot_cursor() } -> mergeable_cursor;
   };

   template <class TX>
   concept kv_transaction = requires(TX tx, std::string_view k, std::string_view v) {
      tx.upsert(k, v);
      { tx.remove(k) } -> std::convertible_to<int>;
      tx.commit();
      { tx.template get<std::string>(k) };                          // optional-like
      { tx.get(k, [](std::string_view) {}) } -> std::convertible_to<bool>;  // lambda form
   };

   template <class WS>
   concept kv_write_session = requires(WS ws, uint32_t root) {
      { ws.start_transaction(root) } -> kv_transaction;
      { ws.get_root(root) } -> kv_tree;
   };

   // The READ path: a read session mints cursors over a committed root. This is
   // half the engine surface every embedder (the MDBX drop-in shim, any reader)
   // binds to, yet it lived only in the behavioral battery — so an engine could
   // satisfy kv_database with NO readable cursor and nothing caught it until a
   // shim build. It is a first-class requirement now.
   template <class RS>
   concept kv_read_session = requires(RS rs, uint32_t root) {
      { rs.create_cursor(root) } -> kv_cursor;
   };

   template <class DB>
   concept kv_database = requires(DB& db, std::filesystem::path dir) {
      { db.start_write_session() };
      requires kv_write_session<
          typename std::pointer_traits<decltype(db.start_write_session())>::element_type>;
      { db.start_read_session() };
      requires kv_read_session<
          typename std::pointer_traits<decltype(db.start_read_session())>::element_type>;
   };

   // The ENGINE BUNDLE: the type a tiered engine (delta_art) or a drop-in
   // embedder (psitrimdbx) binds to as `using TK = Engine;` then drives through
   // TK::database / TK::write_session / TK::read_session / TK::transaction /
   // TK::cursor. Requiring it as a concept makes "drop-in backend" a COMPILE
   // contract: an engine missing a role type, or whose cursor isn't fully
   // mergeable, is a static_assert naming the class — not a surprise when
   // Silkworm fails to link the shim. (The cursor here is the read cursor the
   // embedder drives bidirectionally, so it must be mergeable, not just base.)
   template <class E>
   concept kv_engine = requires {
      typename E::database;
      typename E::write_session;
      typename E::read_session;
      typename E::transaction;
      typename E::cursor;
   } && kv_database<typename E::database>          //
       && kv_write_session<typename E::write_session>  //
       && kv_read_session<typename E::read_session>    //
       && kv_transaction<typename E::transaction>      //
       && mergeable_cursor<typename E::cursor>;

   // Public engine contract: a named configuration, matching role factories,
   // owned/copyable snapshots, and owning byte reads. Mode is a parameter so
   // adb remains independent of the storage libraries. Runtime semantics are
   // specified in docs/api/reference.md and checked by api-conformance-tests.
   template <class E, class Mode>
   concept openable_engine = kv_engine<E> && requires {
      typename E::config;
      requires std::default_initializable<typename E::config>;
   } && requires(const std::filesystem::path& path, Mode mode,
                 const typename E::config& cfg, typename E::database& db,
                 typename E::write_session& ws, typename E::read_session& rs,
                 typename E::transaction& tx, typename E::cursor& cur,
                 uint32_t root, std::string_view key) {
      { E::database::open(path, mode, cfg) } -> std::same_as<std::shared_ptr<typename E::database>>;
      { db.start_write_session() } -> std::same_as<std::shared_ptr<typename E::write_session>>;
      { db.start_read_session() } -> std::same_as<std::shared_ptr<typename E::read_session>>;
      { ws.start_transaction(root) } -> std::same_as<typename E::transaction>;
      { rs.create_cursor(root) } -> std::same_as<typename E::cursor>;
      { ws.get_root(root) } -> shared_snapshot;
      { ws.get_root(root).snapshot_cursor() } -> std::same_as<typename E::cursor>;
      { tx.remove(key) } -> std::same_as<int>;
      tx.abort();
      { tx.template get<std::string>(key) } -> std::same_as<std::optional<std::string>>;
      { cur.template get<std::string>(key) } -> std::same_as<std::optional<std::string>>;
      { cur.template value<std::string>() } -> std::same_as<std::optional<std::string>>;
   };

   // Optional byte-range capability. Never add these requirements to the base
   // concepts: existing/experimental engines keep their original contract.
   template <class R>
   concept range_reader = requires(R& reader, std::string_view key, uint64_t offset,
                                   uint64_t length) {
      { reader.template get<std::string>(key, offset) } -> std::same_as<std::optional<std::string>>;
      { reader.template get<std::string>(key, offset, length) } -> std::same_as<std::optional<std::string>>;
      { reader.get(key, [](std::string_view) {}, offset) } -> std::same_as<bool>;
      { reader.get(key, [](std::string_view) {}, offset, length) } -> std::same_as<bool>;
   };

   // Optional three-outcome point read: found (the callback gets the bytes), not
   // found, or the key holds a subtree (the callback is not called). Not part of
   // the base concepts, as above: an engine without subtrees or without a cheaper
   // way to tell than a cursor need not offer it.
   template <class R>
   concept point_reader = requires(R& reader, std::string_view key) {
      { reader.get_point(key, [](std::string_view) {}) } -> std::same_as<point_result>;
   };

   template <class C>
   concept range_cursor = mergeable_cursor<C> && range_reader<C> &&
       requires(C& cur, uint64_t offset, uint64_t length) {
          { cur.template value<std::string>(offset) } -> std::same_as<std::optional<std::string>>;
          { cur.template value<std::string>(offset, length) } -> std::same_as<std::optional<std::string>>;
          { cur.get_value([](std::string_view) {}, offset) } -> std::same_as<bool>;
          { cur.get_value([](std::string_view) {}, offset, length) } -> std::same_as<bool>;
       };

   template <class E>
   concept range_engine = kv_engine<E> && range_reader<typename E::transaction> &&
                          range_cursor<typename E::cursor>;

   // Openable by an embedder: a static factory taking a directory and a storage
   // open-mode, returning a handle. The mode type is the storage layer's
   // (sal::open_mode) so it is a TEMPLATE PARAMETER here — adb stays std-only
   // while the contract is still a concept the embedder applies
   // (openable_database<Engine::database, sal::open_mode>). The drop-in MDBX
   // shim's `be_db::open(path, open_mode)` binds to exactly this; an engine with
   // only open(path) (the gap the gcart spec engine had) fails it.
   template <class DB, class Mode>
   concept openable_database = requires(std::filesystem::path dir, Mode m) {
      { DB::open(dir, m) };
   };

   // ═══ Concept extensions (locked 2026-06-12, Dan; conformance enforced by
   // kv-compat running these feature batteries on EVERY engine) ═══════════

   // ── typed values: POD tokens + traits (Dan's take/make model, §9/§10) ──
   // A value slot is (typenum, pod bytes); typenum 0 = plain bytes (today's
   // zero-cost path). A storable type T provides:
   //   T::type_id                                    (collisions assert)
   //   T::t_pod  — trivially copyable token
   //   t_pod T::take_pod() &&                        (CONSUMES the ref)
   //   static T T::make_from_pod(const t_pod&, bool retain)   (MINTS a ref)
   //   static void t_pod::retain (void* session, const t_pod&)
   //   static void t_pod::release(void* session, const t_pod&)
   // The engine fires retain at exactly the subtree-retain points (leaf
   // copy/share) and release at the subtree-release points (overwrite,
   // remove, abort, background reclaim — hooks run on GC threads: they must
   // be thread-safe and non-blocking). Reads: THREE OUTCOMES everywhere —
   // found / not-found / INVALID-TYPE (wrong-pod reads are a type error,
   // never a fake absence, never a reinterpret).
   template <class T>
   concept storable_type = requires(T t, const typename T::t_pod& p, void* ses) {
      { T::type_id } -> std::convertible_to<uint16_t>;
      requires std::is_trivially_copyable_v<typename T::t_pod>;
      { std::move(t).take_pod() } -> std::same_as<typename T::t_pod>;
      { T::make_from_pod(p, true) } -> std::same_as<T>;
      T::t_pod::retain(ses, p);
      T::t_pod::release(ses, p);
   };

   // any_value — the dynamic, LOCK-BUNDLING read form (§10): returned by
   // get/find without a type argument; holds {typenum, pod, read lock}.
   // as<T>() retains (the only civilian exit); bytes() on typenum != 0 is
   // invalid_type (a typed pod exposed raw would be a forgeable handle);
   // raw_pod() is the expert/merger identity path, balanced by the typed
   // STORE form firing the retain hook.
   template <class V, class T>
   concept any_value_for = requires(V v) {
      { v.type() } -> std::convertible_to<uint16_t>;
      { v.template is<T>() } -> std::convertible_to<bool>;
      { v.template as<T>() } -> std::same_as<T>;
      { v.bytes() } -> std::convertible_to<std::string_view>;
      { v.raw_pod() } -> std::convertible_to<std::string_view>;
      { bool(v) };  // empty = not-found
   };

   template <class DB, class T>
   concept typed_values =
       storable_type<T> &&
       requires(DB& db) { db.template register_value_types<T>(); } &&
       requires(typename std::pointer_traits<decltype(std::declval<DB&>().start_write_session())>::
                    element_type& ws,
                std::string_view k, T t) {
          { ws.start_transaction(0) };
          std::declval<decltype(ws.start_transaction(0))&>().upsert(k, std::move(t));
          {
             std::declval<decltype(ws.start_transaction(0))&>().template get<T>(k)
          };  // retained T or throws invalid_type
          requires any_value_for<
              std::remove_cvref_t<decltype(std::declval<decltype(ws.start_transaction(0))&>().get_any(k))>,
              T>;
       };

   // ── multi-root transactions (psitri's model) ──────────────────────────
   // Acquire distinct roots in strictly ascending index order (required by
   // some engines for deadlock freedom). Abort rolls back all held roots;
   // cross-root publication order and atomicity are NOT portable guarantees.
   // set_root(tree) -> tree is THE exchange: assign, return the displaced
   // tree as the engine's owned-tree value.
   template <class H>
   concept root_handle = requires(H h, std::string_view k, std::string_view v) {
      h.upsert(k, v);
      { h.remove(k) } -> std::convertible_to<int>;
      { h.template get<std::string>(k) };
      { h.set_root({}) };               // assign empty, RETURN the displaced tree
      { h.set_root(h.set_root({})) };   // the rotation composes from the exchange
   };

   template <class TX>
   concept multi_root_transaction = requires(TX tx, uint32_t idx) {
      { tx.primary() } -> root_handle;
      { tx.open_root(idx) } -> root_handle;
   };

   // ── a tree IS a snapshot ──────────────────────────────────────────────
   // There is no separate snapshot() primitive: kv_write_session::get_root(i)
   // (base concept above) returns the owned-tree value, which is a FROZEN
   // snapshot of root i's committed state — under COW the owned reference
   // keeps that version alive across later commits, so the holder keeps
   // reading the contents as of the get_root() call (call get_root again to
   // observe later state). That same owned tree is what set_root() exchanges
   // and what a higher layer stores as a value (composable subtrees, §8).
   // No live-vs-frozen duality, no owned_tree alias — one type per engine.
   template <class WS>
   concept tree_snapshots = requires(WS& ws) {
      { ws.get_root(0u) };  // the owned, frozen snapshot of root 0
   };
}  // namespace adb
