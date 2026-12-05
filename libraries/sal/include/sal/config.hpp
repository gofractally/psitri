#pragma once
#include <unistd.h>
#include <cstdint>
#include <cstring>
#include <ucc/hash/xxh32.hpp>
#include <iostream>
#ifdef _WIN32
#include <sys/sysinfo.h>
#endif

// SAL_THREAD_SANITIZER is 1 when the translation unit is built under
// ThreadSanitizer. GCC defines __SANITIZE_THREAD__; clang answers
// __has_feature(thread_sanitizer). GCC before 14 has no __has_feature, and an
// undefined function-like macro is a preprocessor error even on the right of
// `defined(__has_feature) &&`, so the test is nested.
#if defined(__SANITIZE_THREAD__)
#define SAL_THREAD_SANITIZER 1
#elif defined(__has_feature)
#if __has_feature(thread_sanitizer)
#define SAL_THREAD_SANITIZER 1
#endif
#endif
#ifndef SAL_THREAD_SANITIZER
#define SAL_THREAD_SANITIZER 0
#endif

namespace sal
{
   // SAL's allocation granularity AND location-encoding unit. Fixed at 128 regardless of
   // architecture: it's the true line on Apple Silicon P-cores, and modern x86 fetches an
   // adjacent pair (128 B) from RAM even though it tracks coherence at 64. A 128-B grain
   // gives true hardware-line alignment for every object (no cross-object false sharing)
   // and doubles the location reach (cacheline_offset:41 → 256 TB).
   // NOTE: this is the persistent format's grain — changing it is an on-disk format break.
   constexpr uint32_t cacheline_size = 128;
   static_assert((cacheline_size & (cacheline_size - 1)) == 0, "cacheline_size must be pow2");
   constexpr uint32_t cacheline_shift = (cacheline_size == 128) ? 7 : 6;

   namespace system_config
   {
      static const size_t page_size = []() -> size_t
      {
#ifdef _WIN32
         SYSTEM_INFO si;
         GetSystemInfo(&si);
         return si.dwPageSize;
#else
         return sysconf(_SC_PAGESIZE);
#endif
      }();

      const uint32_t os_page_size_log2 = []() -> uint32_t { return std::countr_zero(page_size); }();

      /**
       * on Apple M2+ this is 16384, but most other systems are 4096
       */
      inline size_t os_page_size()
      {
         return page_size;
      }
      // Not constexpr: the page size is read from the OS at start-up.
      inline std::size_t round_to_page(std::size_t arg)
      {
         return ((arg + os_page_size() - 1) / os_page_size()) * os_page_size();
      }
   }  // namespace system_config

   /**
    * @brief Controls the ACID durability guarantee for committed data.
    *
    * Each level adds progressively stronger guarantees at the cost of
    * write latency and SSD wear. Choose based on your failure model:
    *
    * | Level        | App crash | OS crash  | Power loss | Write latency     |
    * |--------------|-----------|-----------|------------|-------------------|
    * | none         | No        | No        | No         | Zero (no syscall) |
    * | mprotect     | Yes       | No        | No         | ~microseconds     |
    * | msync_async  | Yes       | Probably  | Probably   | ~microseconds     |
    * | msync_sync   | Yes       | Mostly    | Mostly     | ~milliseconds     |
    * | fsync        | Yes       | Yes       | Mostly*    | ~milliseconds     |
    * | full         | Yes       | Yes       | Yes        | ~10s of ms        |
    *
    * *fsync flushes to the drive controller but the drive may still cache
    * data in its volatile write buffer. full (F_FULLFSYNC on macOS) asks
    * the drive to flush its cache to physical media.
    */
   enum class sync_type
   {
      none        = 0,  ///< No sync. Data persists when the OS flushes dirty pages (process exit, memory pressure).
      mprotect    = 1,  ///< Write-protect committed pages via mprotect(PROT_READ). Stray writes cause SIGSEGV.
      msync_async = 2,  ///< msync(MS_ASYNC): hint to OS to flush soon, non-blocking. No hard guarantee.
      msync_sync  = 3,  ///< msync(MS_SYNC): block until OS has written pages to its disk cache.
      fsync       = 4,  ///< fsync(): block until OS has sent data to the drive controller.
      full        = 5,  ///< F_FULLFSYNC (macOS) / fsync + drive cache flush: data on physical media.
      default_sync_type = msync_sync
   };

   /// A sync has two independent properties (gofractally/psitri#52):
   ///
   ///  - whether it FLUSHES what it commits, and how hard: the sync level. none: no
   ///    flush; msync_async, msync_sync, fsync, full: as the enum says.
   ///  - whether it WRITE-PROTECTS what it commits (mprotect PROT_READ):
   ///    runtime_config::write_protect_on_commit, for every level. The level
   ///    sync_type::mprotect is kept as the name of "no flush, protected": a sync of
   ///    that level protects whatever the switch says.
   ///
   /// Until then the levels were cumulative: every level above none also protected.
   /// What each did, and the pair that does the same now:
   ///    none         no flush, not protected    (none, switch off)
   ///    mprotect     no flush, protected        (mprotect, either) or (none, switch on)
   ///    msync_async  flushed, protected         (msync_async, switch on)
   ///    msync_sync   flushed, protected         (msync_sync, switch on)
   ///    fsync        flushed, protected         (fsync, switch on)
   ///    full         flushed, protected         (full, switch on)
   constexpr bool sync_flushes_pages(sync_type st) noexcept { return st >= sync_type::msync_async; }
   constexpr bool sync_protects_pages(sync_type st, bool write_protect_on_commit) noexcept
   {
      return write_protect_on_commit || st == sync_type::mprotect;
   }
   /// THE rule for where a sync ends: it pads to the next OS page boundary if and only
   /// if it write-protects the pages it commits (only whole pages can be protected, and
   /// a protected page takes no further allocation). Flushing does not need it: the
   /// whole pages that cover the committed range are flushed (the start rounded down,
   /// the end rounded up to a page), allocation goes on in the rest of the last one,
   /// and the next sync flushes that page again.
   ///
   /// What that means for a flushed, unprotected commit: once its sync has returned,
   /// everything up to its header is on disk. The page its header lies in is written
   /// again by later commits, with the same bytes where this commit lies. On storage
   /// that writes a sector whole or not at all, a power loss during such a rewrite
   /// leaves each sector old or new, and this commit's bytes are the same in both. On
   /// storage that can leave a sector half written, it can damage a commit that was
   /// already durable; with protection on, a committed page is never written again.
   constexpr bool sync_pads_to_page(sync_type st, bool write_protect_on_commit) noexcept
   {
      return sync_protects_pages(st, write_protect_on_commit);
   }
   // A sync protects and flushes from the start of the page its segment's modify
   // boundary lies in, to where it ends: what THIS sync closes, in the segment it
   // closes it in. A flushing sync after commits made with sync_type::none does not
   // make those earlier commits durable (their pages in other segments, and the roots
   // file as it was then, were never flushed): durability is that of the level each
   // commit was made with.
   //
   // Two more things an operator should know about the levels:
   //  - The compactor syncs what it copies at the STORE's level
   //    (runtime_config::sync_mode), not at the level a commit asked for. A store
   //    opened with sync_mode none whose commits ask for fsync one by one has durable
   //    commits and unflushed compactor copies of them (the sources stay until the
   //    copies' segment is flushed by something else; this is as it was).
   //  - After a power loss the Large Engine distrusts a segment's footer, and keeps
   //    only what the sync headers vouch for (recovery_hooks::truncate_unsynced_tails),
   //    for stores whose sync_mode is fsync or full. A store at msync_sync or below is
   //    recovered by the path that trusts the footer's allocation position.
   inline std::ostream& operator<<(std::ostream& os, sync_type st)
   {
      switch (st)
      {
         case sync_type::none:
            return os << "none";
         case sync_type::mprotect:
            return os << "mprotect";
         case sync_type::msync_async:
            return os << "msync_async";
         case sync_type::msync_sync:
            return os << "msync_sync";
         case sync_type::fsync:
            return os << "fsync";
         case sync_type::full:
            return os << "full";
         default:
            return os << "unknown";
      }
   }

   inline std::istream& operator>>(std::istream& is, sync_type& st)
   {
      std::string str;
      is >> str;
      if (str == "none")
         st = sync_type::none;
      else if (str == "mprotect")
         st = sync_type::mprotect;
      else if (str == "msync_async")
         st = sync_type::msync_async;
      else if (str == "msync_sync")
         st = sync_type::msync_sync;
      else if (str == "fsync")
         st = sync_type::fsync;
      else if (str == "full")
         st = sync_type::full;
      else
         is.setstate(std::ios::failbit);
      return is;
   }

   /// Unified database-open semantics across every engine (the kv_engine
   /// concept validates the open(path, open_mode, config) shape).
   enum class open_mode
   {
      create_or_open,  ///< open an existing database or create a new one
      create_only,     ///< create new; fails if the database already exists
      open_existing,   ///< open existing; fails if the database is missing
      read_only,       ///< open_existing + runtime read-only (no threads,
                       ///< PROT_READ data, copy-on-write control pages)
   };

   enum class access_mode
   {
      read_only  = 0,
      read_write = 1,
      // Private (copy-on-write) mapping: writes land in anonymous pages and
      // are DISCARDED at close — the file is never dirtied. Used by read-only
      // database opens for control structures that readers must still bump
      // (refcounts, read-lock slots).
      copy_on_write = 2
   };

   /**
    * @brief Runtime-tunable parameters for database behavior.
    *
    * These can be changed after database creation via database::set_runtime_config().
    * All fields have sensible defaults for general-purpose workloads.
    */
   struct runtime_config
   {
      /// Open the database READ-ONLY: no background threads, no allocation or
      /// release-to-zero (asserted), data segments mapped PROT_READ, control
      /// structures (refcounts, read-lock slots) mapped copy-on-write so the
      /// file is never dirtied. Takes a SHARED advisory lock — exits early
      /// with an exception if a writer (exclusive lock) has the database open.
      bool read_only = false;

      /** @name Cache & Memory */
      ///@{

      /**
       * @brief Maximum RAM reserved for pinned (mlock'd) cache segments, in MB.
       *
       * Hot objects are physically relocated into mlock'd segments that are
       * guaranteed to stay in RAM. This budget controls how much RAM the MFU
       * cache can consume. Each 32 MB segment within this budget is mlock'd.
       *
       * - Must be a multiple of the segment size (32 MB).
       * - Should be less than total system RAM to avoid mlock() failures.
       * - More pinned cache = more of the hot working set guaranteed in RAM.
       * - With many writer threads, budget at least 64 MB per thread for
       *   write segments plus headroom for promoted hot data.
       *
       * Default: 8192 MB (8 GB = 256 pinned segments).
       */
      uint64_t max_pinned_cache_size_mb = 1024 * 8;

      /**
       * @brief Duration of the MFU cache decay window, in seconds.
       *
       * A background thread clears the access-tracking bits (active and
       * pending_cache) on a rolling schedule. Objects must be accessed
       * frequently enough within this window to be promoted to pinned cache.
       *
       * - Longer window: slower to adapt to changing access patterns, but
       *   less CPU overhead and less SSD wear from unnecessary promotions.
       * - Shorter window: faster adaptation, but more background work and
       *   potential for thrashing if the hot set is larger than the cache.
       *
       * Default: 18000 seconds (5 hours).
       */
      uint64_t read_cache_window_sec = 60 * 60 * 5;

      /**
       * @brief Enable MFU-based read cache promotion.
       *
       * When true, read operations probabilistically mark frequently-accessed
       * objects for promotion to pinned (mlock'd) segments. The actual
       * relocation is done by the background compactor, so reader overhead
       * is minimal (a probabilistic check + queue push).
       *
       * Disable this if the entire dataset fits in RAM and you want to
       * eliminate all background promotion activity.
       *
       * Default: true.
       */
      bool enable_read_cache = true;

      ///@}

      /** @name Durability & Write Protection */
      ///@{

      /**
       * @brief The sync level applied when transactions commit.
       *
       * Controls the durability guarantee for committed data. See sync_type
       * for the full hierarchy from none (fastest, no crash safety) through
       * full (slowest, survives power loss).
       *
       * This is the default for the database; individual write sessions can
       * override it via write_session::set_sync().
       *
       * Default: sync_type::none (data persists at OS discretion).
       */
      sync_type sync_mode = sync_type::none;

      /**
       * @brief Write-protect committed pages, whatever the sync level.
       *
       * When true, every sync marks what it commits PROT_READ via mprotect(): a
       * stray write to committed data (a bug) is a SIGSEGV at once instead of silent
       * corruption, and a committed page is never written again. Independent of the
       * sync level, which says only whether and how a commit is flushed
       * (sal::sync_protects_pages, sal::sync_pads_to_page).
       *
       * The price: only whole pages can be protected, so a protected sync ends at the
       * next OS page boundary; a commit takes at least a page (16 KiB on Apple
       * silicon, 4 KiB on x86) where an unprotected one takes what it wrote and 128
       * bytes for its header. And an mprotect() call per commit.
       *
       * May be changed while the store is open (allocator::set_runtime_config): it
       * is read at each sync.
       *
       * Default: false. (It was declared, defaulted to true and read by nothing;
       * protection came with every sync level above none. To have what a level gave
       * before, set this to true beside the level.)
       */
      bool write_protect_on_commit = false;

      ///@}

      /** @name Checksums & Integrity */
      ///@{

      /**
       * When true, every user commit checksums the newly-frozen
       * region of each dirty segment (XXH3-64). This detects
       * corruption of data at rest but costs ~3-4% throughput
       * at typical batch sizes. Disable for maximum write speed
       * when the compactor's checksums provide sufficient coverage.
       */
      bool checksum_on_commit = false;

      /**
       * When true, the compactor checksums each segment it writes
       * after copying live objects into it. Because compaction runs
       * in the background, this is essentially free from the user's
       * perspective and ensures all data at rest is checksummed
       * once compaction catches up.
       */
      bool checksum_on_compact = true;

      /**
       * @brief Update object checksums on every upsert (not just commit).
       *
       * When true, checksums are recomputed immediately on every mutation.
       * This catches corruption sooner but adds overhead to the hot write
       * path. Usually unnecessary — background compaction and commit-time
       * checksumming cover most cases.
       *
       * Default: false.
       */
      bool update_checksum_on_upsert = false;

      /**
       * @brief Validate object checksums during background compaction.
       *
       * When the compactor relocates an object, it verifies the checksum
       * before copying. If corruption is detected, the compactor halts and
       * the database throws corruption_error on the next write, giving the
       * application a chance to recover.
       *
       * Default: true.
       */
      bool validate_checksum_on_compact = true;

      /**
       * @brief Recompute object checksums during background compaction.
       *
       * When the compactor copies an object to a new location, it can
       * recompute the checksum to ensure accuracy. Since compaction runs
       * in a background thread, the CPU cost does not affect foreground
       * latency.
       *
       * Default: true.
       */
      bool update_checksum_on_compact = true;

      /**
       * @brief Recompute checksums on every in-place modification.
       *
       * Only applies when a node has ref_count == 1 (unique ownership)
       * and is modified in place rather than copied. Usually false —
       * commit-time or compaction-time checksumming is sufficient.
       *
       * Default: false.
       */
      bool update_checksum_on_modify = false;

      ///@}

      /** @name Compaction Thresholds */
      ///@{

      /**
       * @brief Free-space threshold before compacting pinned segments, in MB.
       *
       * Pinned (mlock'd) segments hold the hot working set in RAM. Free
       * space in pinned segments wastes precious cache budget, so the
       * compactor is aggressive about defragmenting them.
       *
       * When a pinned segment has at least this much free space, it becomes
       * eligible for compaction (live objects are copied to a new segment
       * and the old segment is recycled).
       *
       * - Too high: RAM wasted on free space within pinned segments.
       * - Too low: excessive compaction of pinned data, consuming memory
       *   bandwidth. If sync_mode > none, also causes SSD wear.
       *
       * 0 to sal::max_compact_threshold_mb (the segment size in MiB, 32); at the
       * largest value only a segment that is wholly freed is taken. Read by the
       * compactor at each pass: allocator::set_compact_thresholds changes it on an
       * open store.
       *
       * Default: 4 MB (~12.5% of a 32 MB segment).
       */
      uint8_t compact_pinned_unused_threshold_mb = 4;

      /**
       * @brief Free-space threshold before compacting unpinned segments, in MB.
       *
       * Unpinned segments are subject to OS page-cache eviction (4 KB pages).
       * Disk space is cheaper than RAM, so the compactor is lazier here to
       * minimize SSD wear from unnecessary data movement.
       *
       * When an unpinned segment has at least this much free space, it
       * becomes eligible for compaction.
       *
       * Range and run-time change as for the pinned threshold.
       *
       * Default: 16 MB (50% of a 32 MB segment — only compact when you can
       * combine 2 segments into 1).
       */
      uint8_t compact_unpinned_unused_threshold_mb = 16;

      ///@}

      /** @name Storage Limits */
      ///@{

      /**
       * @brief The operator's limit on the size of the segment file ("segs"), in bytes.
       *
       * It may be far below the free space of the disk. The store never grows past it;
       * a write that would need more throws sal::storage_full (bound::configured_size).
       * A store that is already larger than the limit it is opened with opens normally
       * and cannot grow.
       *
       * The limit that is in force at any moment is the smaller of this and what the
       * disk can give: the store's size plus the filesystem's free space, less
       * min_free_disk_space. It is evaluated again each time the store is about to grow
       * by a segment. allocator::storage() reports it.
       *
       * It can be changed while the store is open (allocator::set_runtime_config).
       * The address space for the file is reserved at open for the filesystem's total
       * capacity (at most sal::max_database_size), independent of this limit.
       *
       * Default: sal::max_database_size (32 TiB, the most the format can address): no
       * operator limit, the disk and the margin decide.
       */
      int64_t max_database_size = 32LL * 1024 * 1024 * 1024 * 1024;  // 32 TiB

      /**
       * @brief Space the store never takes from its filesystem for ordinary writes, in bytes.
       *
       * Ordinary writes are refused with sal::storage_full (bound::disk_space) when
       * growing by one more segment would leave the filesystem less free space than
       * this. Removes and the compactor may take up to four segments (128 MiB) of the
       * margin, so that a store on a full disk can still be made smaller.
       *
       * Default: 1 GiB.
       */
      int64_t min_free_disk_space = 1LL * 1024 * 1024 * 1024;

      ///@}
   };

   /**
    * This will slow down performance, but ensures the checksum should
    * be accurate at all times. If this is not set, the checksum will
    * be zeroed on modify until a later point (eg. compaction)
    * chooses to update it.
    */
   static constexpr const bool update_checksum_on_modify = false;

   /**
    *  Checksum's are deferred until just before msync so that data
    *  at rest always has a checksum. The idea is that until the user
    *  chooses to flush to disk there is no gaurantee that the data
    *  will survivie a hardware crash.
    */
   static constexpr const bool update_checksum_on_msync   = false and not update_checksum_on_modify;
   static constexpr const bool update_checksum_on_compact = true and not update_checksum_on_modify;
   static constexpr const bool validate_checksum_on_compact = true;

   static_assert(not(update_checksum_on_msync and update_checksum_on_modify));
   static_assert(not(update_checksum_on_compact and update_checksum_on_modify));

   static constexpr const uint64_t MB = 1024ull * 1024ull;
   static constexpr const uint64_t GB = 1024ull * MB;
   static constexpr const uint64_t TB = 1024ull * GB;

   // the largest object that will attempt to be promoted to pinned cache,
   // the goal of the cache is to avoid disk cache misses. This would ideally
   // be the largest node size (full binary node) which really contains up to
   // 256 keys. Larger user values represent a single key/value pair and result
   // in at most 1 cache miss for the large object followed by sequential reads.
   static constexpr const uint32_t max_cacheable_object_size = 4096;

   /**
    *  Certain parameters depend upon reserving space for eventual growth
    *  of the database. 
    */
   static constexpr const uint64_t max_database_size = 32 * TB;

   static constexpr const uint64_t segment_size      = 32 * MB;
   static const uint32_t           pages_per_segment = segment_size / system_config::os_page_size();
   /// object pointers can only address 48 bits
   /// 128 TB limit on database size with 47 bits, this saves us
   /// 8MB of memory relative to 48 bits in cases with less than 128 TB
   static constexpr const uint64_t max_segment_count = max_database_size / segment_size;

   /// The largest value of runtime_config::compact_pinned_unused_threshold_mb and
   /// compact_unpinned_unused_threshold_mb: a whole segment, in MiB (32). At this value
   /// only a segment that is wholly freed qualifies (sal/compaction_policy.hpp).
   static constexpr const uint32_t max_compact_threshold_mb = uint32_t(segment_size / MB);

   /**
    * This impacts the number of reference count bits that are reserved in case
    * all threads attempt to increment one atomic variable at the same time and
    * overshoot.  This would mean 32 cores all increment the same atomic at
    * the same instant before any core can realize the overshoot and subtract out.
    *
    * The session allocation algo uses a 64 bit atomic to alloc session numbers,
    * so going beyond 64 would require a refactor of that code.
    */
   static constexpr const uint32_t max_threads = 64;

   // Largest grain-aligned allocation after the 64-byte footer and one-grain
   // terminal reserve. Large immutable chunks may occupy almost a whole segment.
   static constexpr const uint64_t max_object_size = segment_size - 2 * cacheline_size;
   static_assert(max_object_size < (uint64_t{1} << 25));  // alloc_header::_size

   struct config_state
   {
      int64_t  max_database_size = sal::max_database_size;
      uint32_t max_threads       = sal::max_threads;
      uint32_t cacheline_size    = sal::cacheline_size;
      uint32_t segment_size      = sal::segment_size;
   };
   inline const std::uint32_t file_magic = ([](){
      static constexpr const config_state state;
      char buffer[sizeof(state)];
      std::memcpy( buffer, &state, sizeof(state) );
      return xxh32::hash( buffer, sizeof(state), 0 );
   })();
}  // namespace sal
