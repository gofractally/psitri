// Sync headers at the end of a segment, and power-loss recovery over sync headers that
// lie mid-page (gofractally/psitri#52).
//
// A sync that protects no pages (sync_type::none) writes its header in one grain right
// behind what was written; allocation goes on behind it. A sync header is 68 bytes: the
// last position a header may start at is segment_size - 256 (192 bytes before the
// footer). A commit that writes nothing but has root information writes a one-grain
// marker. With headers no longer padded to a page, a marker could land in the last
// grains and leave the header after it 64 bytes: that header ran 4 bytes into the
// footer, over the segment's allocation position. A marker is now written only where a
// grain is left behind it; otherwise that sync closes the segment.
//
// The Rust port has the same cases: rust/sal/src/recovery.rs (mod tests).
#include <catch2/catch_test_macros.hpp>
#include <fcntl.h>
#include <unistd.h>
#include <cstring>
#include <filesystem>
#include <thread>
#include <vector>

#include <sal/allocator_impl.hpp>
#include <sal/allocator_session_impl.hpp>
#include <sal/smart_ptr_impl.hpp>

namespace fs = std::filesystem;

namespace
{
   constexpr uint32_t SEG = uint32_t(sal::segment_size);

   struct end_node : sal::alloc_header
   {
      static constexpr sal::header_type type_id = sal::header_type::start_user_type;
      uint64_t                          magic;
      end_node(uint32_t size, sal::ptr_address_seq seq, uint64_t m) noexcept
          : sal::alloc_header(size, type_id, seq), magic(m)
      {
         std::memset(body(), char(m), size - sizeof(end_node));
      }
      char* body() noexcept { return reinterpret_cast<char*>(this) + sizeof(end_node); }
      const char* body() const noexcept
      {
         return reinterpret_cast<const char*>(this) + sizeof(end_node);
      }
      bool body_intact() const noexcept
      {
         for (const char *p = body(), *e = reinterpret_cast<const char*>(this) + size(); p < e; ++p)
            if (*p != char(magic))
               return false;
         return true;
      }
   };

   struct temp_store
   {
      fs::path path;
      explicit temp_store(const std::string& name)
          : path(fs::temp_directory_path() / ("sal_sync_end_" + name))
      {
         fs::remove_all(path);
         fs::create_directories(path);
      }
      ~temp_store() { fs::remove_all(path); }
   };
   sal::runtime_config config(bool protect = false)
   {
      sal::runtime_config cfg;
      cfg.write_protect_on_commit              = protect;
      cfg.max_pinned_cache_size_mb             = 0;
      cfg.enable_read_cache                    = false;
      cfg.compact_pinned_unused_threshold_mb   = 255;
      cfg.compact_unpinned_unused_threshold_mb = 255;
      cfg.checksum_on_commit                   = true;  // every header carries its checksum
      return cfg;
   }
   template <class F>
   bool eventually(F&& done)
   {
      const auto end = std::chrono::steady_clock::now() + std::chrono::seconds(30);
      while (!done())
      {
         if (std::chrono::steady_clock::now() > end)
            return false;
         std::this_thread::sleep_for(std::chrono::milliseconds(2));
      }
      return true;
   }
   sal::seg_alloc_dump::segment_info info_of(sal::allocator& a, uint32_t seg)
   {
      const auto dump = a.dump();
      for (const auto& info : dump.segments)
         if (*info.segment_num == seg)
            return info;
      FAIL("segment missing from the dump");
      return {};
   }
   const char* name_of(sal::sync_type st)
   {
      return st == sal::sync_type::none         ? "none"
             : st == sal::sync_type::mprotect   ? "mprotect"
             : st == sal::sync_type::msync_sync ? "msync_sync"
                                                : "fsync";
   }

   // The files as a reader of the file system finds them now (what a process killed at
   // this instruction leaves).
   void copy_store(const fs::path& from, const fs::path& to)
   {
      fs::remove_all(to);
      fs::create_directories(to);
      std::vector<char> buf(1 << 20);
      for (auto& e : fs::recursive_directory_iterator(from))
      {
         const auto rel = fs::relative(e.path(), from);
         if (e.is_directory())
         {
            fs::create_directories(to / rel);
            continue;
         }
         if (!e.is_regular_file())
            continue;
         const int in  = ::open(e.path().c_str(), O_RDONLY);
         const int out = ::open((to / rel).c_str(), O_WRONLY | O_CREAT | O_TRUNC, 0644);
         REQUIRE(in >= 0);
         REQUIRE(out >= 0);
         for (;;)
         {
            const ssize_t n = ::read(in, buf.data(), buf.size());
            REQUIRE(n >= 0);
            if (n == 0)
               break;
            REQUIRE(::write(out, buf.data(), size_t(n)) == n);
         }
         ::close(in);
         ::close(out);
      }
   }
   void overwrite(const fs::path& file, uint64_t offset, const std::vector<char>& bytes)
   {
      const int fd = ::open(file.c_str(), O_WRONLY);
      REQUIRE(fd >= 0);
      REQUIRE(::pwrite(fd, bytes.data(), bytes.size(), off_t(offset)) == ssize_t(bytes.size()));
      ::close(fd);
   }
   // What root 0 of the store at `image` holds after a power-loss recovery: the magic of
   // its object (0: no root), and whether the object's body is whole.
   std::pair<uint64_t, bool> root_after_power_loss(const fs::path& image)
   {
      sal::allocator                 a(image, config(), false);
      sal::allocator::recovery_hooks hooks;
      hooks.restart_threads         = false;
      hooks.truncate_unsynced_tails = true;  // only what the sync headers vouch for
      a.set_recovery_hooks(hooks);
      a.register_type_ops<end_node>();
      a.recover_from_power_loss();
      auto ses  = a.create_session();
      auto root = ses->get_root<end_node>(sal::root_object_number(0));
      if (!root)
         return {0, false};
      const auto* node = static_cast<const end_node*>(a.resolve(root.address()).first);
      return {node->magic, node->body_intact()};
   }
}  // namespace

// The last 8 grain positions a writer can leave its segment at, for every pair of
// flush level and protection (and for protection that comes on at the tail: commits
// made unprotected, then the ones that close the segment protected); then a sync,
// commits that write nothing (root information only), and a rollover. Whatever the
// position: no header reaches the footer (the allocation position in it stays what
// the segment was written to), every header's checksum verifies, and the freed count
// of the emptied segment is exactly what a segment with nothing live has.
TEST_CASE("sync headers in the last grains of a segment stay out of its footer",
          "[sal][sync][segment_end]")
{
   enum protection
   {
      off,
      on,
      on_at_the_tail  // off for the writer's sync, on (set_runtime_config) from then on
   };
   for (const sal::sync_type st :
        {sal::sync_type::none, sal::sync_type::msync_sync, sal::sync_type::fsync})
      for (const protection protect : {off, on, on_at_the_tail})
         for (uint32_t back = 0; back < 8; ++back)
            for (const bool empty_commits : {true, false})
            {
               INFO("flush " << name_of(st) << ", protection "
                             << (protect == off ? "off" : protect == on ? "on" : "on at the tail")
                             << ", the writer stops " << (256 + back * 128)
                             << " bytes before the segment's end"
                             << (empty_commits ? ", then commits that write nothing" : ""));
               temp_store     dir(std::string(name_of(st)) + "_" + std::to_string(int(protect)) +
                                  "_" + std::to_string(back) + (empty_commits ? "_e" : "_n"));
               sal::allocator a(dir.path, config(protect == on), false);
               a.register_type_ops<end_node>();
               a.start_background_threads();
               auto ses = a.create_session();
               auto cfg = a.get_runtime_config();

               // one object up to the position (the largest object ends 256 before the end)
               const uint32_t stop = SEG - 256 - back * 128;
               const auto big = ses->alloc<end_node>(stop, sal::alloc_hint{}, uint64_t(0xB16));
               const auto [obj, loc] = a.resolve(big);
               const uint32_t seg    = *loc.segment();
               REQUIRE(loc.segment_offset() == 0);
               ses->sync(st);
               if (protect == on_at_the_tail)
               {
                  a.set_runtime_config(config(true));
                  cfg = a.get_runtime_config();
                  REQUIRE(cfg.write_protect_on_commit);
               }
               if (empty_commits)
               {
                  char root_info[24];
                  std::memset(root_info, 0x5A, sizeof(root_info));
                  ses->sync(st, cfg, std::span<char>(root_info));
                  ses->sync(st, cfg, std::span<char>(root_info));
                  ses->sync(st, cfg, std::span<char>(root_info));
               }
               // the next object: in what is left of the segment, or in the next
               const auto small =
                   ses->alloc<end_node>(uint32_t(128), sal::alloc_hint{}, uint64_t(7));
               ses->sync(st);
               ses->next_allocation_segment();
               const auto next =
                   ses->alloc<end_node>(uint32_t(128), sal::alloc_hint{}, uint64_t(8));
               REQUIRE(*a.resolve(next).second.segment() != seg);
               ses->sync(st);

               // the footer is what the writer left: the segment written to its usable
               // end (or to where the rollover closed it), closed, wholly read-only
               const auto info = info_of(a, seg);
               CHECK(info.is_finalized);
               CHECK(info.hdr_read_only);
               CHECK(info.alloc_pos > int64_t(stop));
               CHECK(info.alloc_pos <= int64_t(SEG - 64));
               CHECK(info.alloc_pos % 128 == ((info.alloc_pos == int64_t(SEG - 64)) ? 64 : 0));
               // every sync header's checksum verifies (none was cut short by the footer)
               sal::verify_result checked;
               a.verify_segments(checked);
               CHECK(checked.segment_checksums.failed == 0);
               CHECK(checked.segment_failures.empty());
               CHECK(checked.segment_checksums.passed >= 2);
               // the objects are whole
               CHECK(static_cast<const end_node*>(a.resolve(big).first)->body_intact());
               CHECK(static_cast<const end_node*>(a.resolve(small).first)->magic == 7);
               // and with nothing live the freed count is exactly segment_size - 64
               const bool small_there = *a.resolve(small).second.segment() == seg;
               ses->release(big);
               if (small_there)
                  ses->release(small);
               CHECK(eventually([&] { return info_of(a, seg).freed_bytes == SEG - 64; }));
               CHECK(info_of(a, seg).freed_bytes == SEG - 64);
               if (!small_there)
                  ses->release(small);
               ses->release(next);
            }
}

// Protection that comes on exactly where the segment closes: an unprotected sync
// leaves the position 256 bytes before the end, the segment open; then a commit that
// writes nothing, protected. Its header is the closing one (192 bytes, to the usable
// end), and the last page is protected from its start, with the committed data in it.
TEST_CASE("a protected commit that writes nothing closes a segment left open by unprotected ones",
          "[sal][sync][segment_end]")
{
   for (const bool by_level : {true, false})  // sync_type::mprotect, or the switch
   {
      temp_store     dir(by_level ? "tail_level" : "tail_switch");
      sal::allocator a(dir.path, config(false), false);
      a.register_type_ops<end_node>();
      a.start_background_threads();
      auto ses = a.create_session();

      const auto     big = ses->alloc<end_node>(SEG - 384, sal::alloc_hint{}, uint64_t(1));
      const uint32_t seg = *a.resolve(big).second.segment();
      ses->sync(sal::sync_type::none);
      REQUIRE(info_of(a, seg).alloc_pos == int64_t(SEG - 256));
      REQUIRE(!info_of(a, seg).is_finalized);

      if (!by_level)
         a.set_runtime_config(config(true));
      const auto cfg = a.get_runtime_config();
      char       root_info[24];
      std::memset(root_info, 0x22, sizeof(root_info));
      ses->sync(by_level ? sal::sync_type::mprotect : sal::sync_type::none, cfg,
                std::span<char>(root_info));
      const auto info = info_of(a, seg);
      CHECK(info.alloc_pos == int64_t(SEG - 64));
      CHECK(info.is_finalized);
      CHECK(info.hdr_read_only);
      sal::verify_result checked;
      a.verify_segments(checked);
      CHECK(checked.segment_checksums.failed == 0);
      CHECK(checked.segment_checksums.passed >= 2);
      CHECK(static_cast<const end_node*>(a.resolve(big).first)->body_intact());
      // the writer goes on, in a new segment
      const auto next = ses->alloc<end_node>(uint32_t(128), sal::alloc_hint{}, uint64_t(2));
      CHECK(*a.resolve(next).second.segment() != seg);
      ses->sync(sal::sync_type::none);
      ses->release(big);
      CHECK(eventually([&] { return info_of(a, seg).freed_bytes == SEG - 64; }));
      ses->release(next);
   }
}

// The state the fault needed, step by step: under sync_type::none the writer stops 384
// bytes before the end, its sync's header takes the grain at -384 and leaves the
// position at -256 with the segment open; then a commit that writes nothing.
TEST_CASE("a commit that writes nothing at the last header position closes the segment",
          "[sal][sync][segment_end]")
{
   temp_store     dir("closing");
   sal::allocator a(dir.path, config(), false);
   a.register_type_ops<end_node>();
   a.start_background_threads();
   auto       ses = a.create_session();
   const auto cfg = a.get_runtime_config();

   const auto     big = ses->alloc<end_node>(SEG - 384, sal::alloc_hint{}, uint64_t(1));
   const uint32_t seg = *a.resolve(big).second.segment();
   ses->sync(sal::sync_type::none);
   CHECK(info_of(a, seg).alloc_pos == int64_t(SEG - 256));
   CHECK(!info_of(a, seg).is_finalized);
   CHECK(ses->is_read_only(big));

   const uint64_t syncs = a.health().syncs;
   char           root_info[24];
   std::memset(root_info, 0x11, sizeof(root_info));
   ses->sync(sal::sync_type::none, cfg, std::span<char>(root_info));
   // not a marker of one grain (the header after it would have had 64 bytes): the
   // closing header, to the end of the usable space
   auto info = info_of(a, seg);
   CHECK(info.alloc_pos == int64_t(SEG - 64));
   CHECK(info.is_finalized);
   CHECK(info.hdr_read_only);
   CHECK(a.health().syncs == syncs + 1);
   // further commits that write nothing find the segment closed and write nothing to it
   ses->sync(sal::sync_type::none, cfg, std::span<char>(root_info));
   ses->sync(sal::sync_type::none);
   CHECK(info_of(a, seg).alloc_pos == int64_t(SEG - 64));
   // one position earlier there is room for a marker and the header after it
   const auto     other = ses->alloc<end_node>(SEG - 512, sal::alloc_hint{}, uint64_t(2));
   const uint32_t seg2  = *a.resolve(other).second.segment();
   REQUIRE(seg2 != seg);
   ses->sync(sal::sync_type::none);
   CHECK(info_of(a, seg2).alloc_pos == int64_t(SEG - 384));
   ses->sync(sal::sync_type::none, cfg, std::span<char>(root_info));
   CHECK(info_of(a, seg2).alloc_pos == int64_t(SEG - 256));  // the marker
   CHECK(!info_of(a, seg2).is_finalized);
   ses->sync(sal::sync_type::none);  // (the marker is new: a header for it, the closing one)
   CHECK(info_of(a, seg2).alloc_pos == int64_t(SEG - 64));
   CHECK(info_of(a, seg2).is_finalized);

   sal::verify_result checked;
   a.verify_segments(checked);
   CHECK(checked.segment_checksums.failed == 0);
   CHECK(static_cast<const end_node*>(a.resolve(big).first)->body_intact());
   CHECK(static_cast<const end_node*>(a.resolve(other).first)->body_intact());
   ses->release(big);
   ses->release(other);
}

// Power-loss recovery over commits whose sync headers lie mid-page. It walks each
// segment forward from its start and accepts a header only if it continues the chain
// and, where the header carries a checksum (checksum_on_commit), the checksum of what
// it covers matches. What follows the last header it accepts is not taken.
TEST_CASE("power-loss recovery over sync headers that lie mid-page",
          "[sal][sync][recovery][power_loss]")
{
 // (commits that are not flushed, and commits that are flushed and not protected: both
 // leave their headers mid-page)
 for (const sal::sync_type st : {sal::sync_type::none, sal::sync_type::msync_sync})
 {
   INFO("flush " << name_of(st) << ", protection off");
   temp_store     dir(std::string("power_loss_") + name_of(st));
   const fs::path image = dir.path.string() + "_image";
   constexpr int  commits = 10;
   uint32_t       seg = 0;
   uint32_t       start_of[commits + 1]{};  // where the object of commit i starts
   auto roots_after = [&](int i) {
      return fs::path(dir.path.string() + "_roots_" + std::to_string(i));
   };
   auto older_roots = [&](int i) {
      fs::copy_file(roots_after(i), image / "roots", fs::copy_options::overwrite_existing);
   };
   {
      sal::allocator a(dir.path, config(), false);
      a.register_type_ops<end_node>();
      a.start_background_threads();
      auto ses = a.create_session();
      for (int i = 1; i <= commits; ++i)
      {
         const auto adr =
             ses->alloc<end_node>(uint32_t(256), sal::alloc_hint{}, uint64_t(i));
         const auto loc = a.resolve(adr).second;
         seg            = *loc.segment();
         start_of[i]    = uint32_t(loc.segment_offset());
         (void)ses->set_root(sal::root_object_number(0), sal::smart_ptr<end_node>(ses, adr),
                             st);
         // (the roots file as it was after this commit: a commit's data is flushed
         // before its root record, so a store that lost the tail of commit i + 1 has
         // the roots file of commit i or older)
         if (i == 5 || i == commits - 1)
            fs::copy_file(dir.path / "roots", roots_after(i),
                          fs::copy_options::overwrite_existing);
      }
      // the commits lie a few hundred bytes apart, all in the first pages: mid-page
      CHECK(start_of[commits] - start_of[1] < 16 * 1024);
      CHECK(start_of[2] - start_of[1] < 1024);
      copy_store(dir.path, image);  // the store as a power loss right now leaves it
   }
   const fs::path segs       = image / "segs";
   const uint64_t in_file    = uint64_t(seg) * SEG;
   const uint32_t last_start = start_of[commits];
   {
      // nothing torn: the newest commit
      const auto [magic, intact] = root_after_power_loss(image);
      CHECK(magic == commits);
      CHECK(intact);
   }
   {
      // The last commit's sync header never reached the disk (zeros where it lies,
      // right behind its object): recovery stops at the header before it.
      copy_store(dir.path, image);
      older_roots(commits - 1);
      overwrite(segs, in_file + last_start + 256, std::vector<char>(128, 0));
      const auto [magic, intact] = root_after_power_loss(image);
      CHECK(magic == commits - 1);
      CHECK(intact);
   }
   {
      // The last commit's object is torn (half of it never reached the disk): its
      // header's checksum does not match, and the header is not accepted.
      copy_store(dir.path, image);
      older_roots(commits - 1);
      overwrite(segs, in_file + last_start + 128, std::vector<char>(128, 0));
      const auto [magic, intact] = root_after_power_loss(image);
      CHECK(magic == commits - 1);
      CHECK(intact);
   }
   {
      // A header in the middle is torn: nothing behind it is taken, though it is whole.
      copy_store(dir.path, image);
      older_roots(5);
      overwrite(segs, in_file + start_of[6] + 256 + 16, std::vector<char>(8, char(0xFF)));
      const auto [magic, intact] = root_after_power_loss(image);
      CHECK(magic == 5);
      CHECK(intact);
   }
   {
      // A page boundary falls inside the run of commits on a machine with 4 KiB pages
      // (and not here with 16 KiB ones): the tail from there on is lost.
      copy_store(dir.path, image);
      older_roots(5);
      const uint32_t cut = (start_of[7] + 4095) / 4096 * 4096;
      if (cut < last_start + 384)
      {
         overwrite(segs, in_file + cut, std::vector<char>(last_start + 384 - cut, 0));
         const auto [magic, intact] = root_after_power_loss(image);
         CHECK(magic >= 5);
         CHECK(magic < commits);
         CHECK(intact);
      }
   }
   {
      // A roots file that is AHEAD of what the segments hold (its record names commit
      // 10, whose object did not survive): the root does not come back as a torn
      // object. (It comes back empty: an older header does not override a newer
      // record. That ordering does not arise from a power loss: a commit flushes its
      // data before its root record.)
      copy_store(dir.path, image);
      overwrite(segs, in_file + last_start + 128, std::vector<char>(128, 0));
      const auto [magic, intact] = root_after_power_loss(image);
      CHECK(magic != commits);
      CHECK((magic == 0 || intact));
   }
   fs::remove_all(image);
   fs::remove(roots_after(5));
   fs::remove(roots_after(commits - 1));
 }
}

// A commit that writes nothing after its segment was closed writes no sync header
// (there is no segment to write it to until the next allocation): its root information
// is in the roots file alone. Power-loss recovery takes the roots file's record when
// no sync header is newer and the record's object is there, so the commit survives.
TEST_CASE("a commit that writes nothing after its segment closed is recovered from the roots file",
          "[sal][sync][recovery][power_loss]")
{
   temp_store     dir("closed_roots");
   const fs::path image = dir.path.string() + "_image";
   {
      sal::allocator a(dir.path, config(), false);
      a.register_type_ops<end_node>();
      a.start_background_threads();
      auto           ses = a.create_session();
      const auto     big = ses->alloc<end_node>(SEG - 384, sal::alloc_hint{}, uint64_t(0x77));
      const uint32_t seg = *a.resolve(big).second.segment();
      const auto     ptr = [&] { return sal::smart_ptr<end_node>(ses, big); };
      ses->retain(big);
      ses->retain(big);
      (void)ses->set_root(sal::root_object_number(0), ptr(), sal::sync_type::none);
      CHECK(info_of(a, seg).alloc_pos == int64_t(SEG - 256));
      // root 1: nothing new; this commit's header closes the segment
      (void)ses->set_root(sal::root_object_number(1), ptr(), sal::sync_type::none);
      CHECK(info_of(a, seg).is_finalized);
      const uint64_t syncs = a.health().syncs;
      // root 2: nothing new, and no open segment: no header is written
      (void)ses->set_root(sal::root_object_number(2), ptr(), sal::sync_type::none);
      CHECK(a.health().syncs == syncs);
      CHECK(info_of(a, seg).alloc_pos == int64_t(SEG - 64));
      copy_store(dir.path, image);
   }
   {
      sal::allocator                 a(image, config(), false);
      sal::allocator::recovery_hooks hooks;
      hooks.restart_threads         = false;
      hooks.truncate_unsynced_tails = true;
      a.set_recovery_hooks(hooks);
      a.register_type_ops<end_node>();
      a.recover_from_power_loss();
      auto ses = a.create_session();
      for (uint32_t r = 0; r < 3; ++r)
      {
         INFO("root " << r);
         auto root = ses->get_root<end_node>(sal::root_object_number(r));
         REQUIRE(bool(root));
         const auto* node = static_cast<const end_node*>(a.resolve(root.address()).first);
         CHECK(node->magic == 0x77);
         CHECK(node->body_intact());
      }
   }
   fs::remove_all(image);
}

// The node's sync rule in a store that syncs (fsync or full): one root (the fork
// database) is committed at the store's level, every other root (node-local data, a
// cache of the head) only ever with sync_type::none. A commit with none writes its sync
// header and its root record and flushes neither, so after a power loss either may be
// missing, and the roots file, which the operating system writes back when it likes
// and which the flushing commit of the OTHER root syncs whole, can name a commit of the
// unflushed root whose object never reached the disk.
//
// What is required then: the store opens, the flushed root is at its last flushed
// commit, and the unflushed root is at SOME commit that is whole (or empty): older
// than the newest is accepted, a store that does not open is not.
TEST_CASE("power loss with one root flushed and another only ever committed with none",
          "[sal][sync][recovery][power_loss][mixed]")
{
   temp_store     dir("power_loss_mixed");
   const fs::path image = dir.path.string() + "_image";
   uint32_t       seg   = 0;
   uint32_t       lost_from = 0;  // where the first object after the flushing commit starts
   uint32_t       lost_to   = 0;  // the end of what was written after it
   const fs::path roots_at_flush = dir.path.string() + "_roots_at_flush";
   {
      sal::allocator a(dir.path, config(), false);
      a.register_type_ops<end_node>();
      a.start_background_threads();
      auto ses    = a.create_session();
      auto commit = [&](uint32_t root, uint64_t magic, sal::sync_type st)
      {
         const auto adr = ses->alloc<end_node>(uint32_t(256), sal::alloc_hint{}, magic);
         const auto loc = a.resolve(adr).second;
         seg            = *loc.segment();
         (void)ses->set_root(sal::root_object_number(root), sal::smart_ptr<end_node>(ses, adr), st);
         return uint32_t(loc.segment_offset());
      };
      commit(1, 0x11, sal::sync_type::none);   // node-local, unflushed
      commit(0, 0xA1, sal::sync_type::fsync);  // the block: flushes the file, syncs the roots file
      fs::copy_file(dir.path / "roots", roots_at_flush, fs::copy_options::overwrite_existing);
      lost_from = commit(1, 0x12, sal::sync_type::none);
      lost_to   = commit(1, 0x13, sal::sync_type::none) + 384;
      copy_store(dir.path, image);
   }
   const fs::path segs    = image / "segs";
   const uint64_t in_file = uint64_t(seg) * SEG;
   struct outcome
   {
      bool        opened = false;
      std::string error;
      uint64_t    root0 = 0, root1 = 0;
      bool        intact0 = false, intact1 = false;
   };
   auto recover = [&](bool fail_on_unresolved)
   {
      outcome o;
      try
      {
         sal::allocator                 a(image, config(), false);
         sal::allocator::recovery_hooks hooks;
         hooks.restart_threads         = false;
         hooks.truncate_unsynced_tails = true;
         hooks.fail_on_unresolved      = fail_on_unresolved;  // the Large Engine sets it
         a.set_recovery_hooks(hooks);
         a.register_type_ops<end_node>();
         a.recover_from_power_loss();
         auto ses  = a.create_session();
         auto read = [&](uint32_t r, uint64_t& magic, bool& intact)
         {
            auto root = ses->get_root<end_node>(sal::root_object_number(r));
            if (!root)
               return;
            const auto* node = static_cast<const end_node*>(a.resolve(root.address()).first);
            magic            = node->magic;
            intact           = node->body_intact();
         };
         read(0, o.root0, o.intact0);
         read(1, o.root1, o.intact1);
         o.opened = true;
      }
      catch (const std::exception& e)
      {
         o.error = e.what();
      }
      return o;
   };
   auto require_acceptable = [&](const char* what, const outcome& o)
   {
      INFO(what << ": " << (o.opened ? "opened" : o.error) << ", root 0 = " << std::hex << o.root0
                << ", root 1 = " << o.root1);
      std::printf("%-58s %s root0=%llx root1=%llx\n", what,
                  o.opened ? "opened" : ("REFUSED: " + o.error).c_str(),
                  (unsigned long long)o.root0, (unsigned long long)o.root1);
      CHECK(o.opened);
      if (!o.opened)
         return;
      CHECK(o.root0 == 0xA1);
      CHECK(o.intact0);
      CHECK((o.root1 == 0 || o.root1 == 0x11 || o.root1 == 0x12 || o.root1 == 0x13));
      CHECK((o.root1 == 0 || o.intact1));
   };
   for (const bool strict : {false, true})
   {
      const std::string mode = strict ? " (fail_on_unresolved)" : "";
      // nothing lost: every commit is whole in the file
      copy_store(dir.path, image);
      require_acceptable(("nothing lost" + mode).c_str(), recover(strict));
      // everything after the flushing commit is lost, the roots file too
      copy_store(dir.path, image);
      fs::copy_file(roots_at_flush, image / "roots", fs::copy_options::overwrite_existing);
      overwrite(segs, in_file + lost_from, std::vector<char>(lost_to - lost_from, 0));
      require_acceptable(("data and roots file lost after the flush" + mode).c_str(), recover(strict));
      // the data after the flushing commit is lost and the roots file is NOT: it names
      // the newest commit of root 1, whose object is gone
      copy_store(dir.path, image);
      overwrite(segs, in_file + lost_from, std::vector<char>(lost_to - lost_from, 0));
      const auto ahead = recover(strict);
      if (!strict)
         require_acceptable("data lost, roots file ahead of it", ahead);  // root 1 comes back empty
      else
      {
         // KNOWN, and not what is required above: with fail_on_unresolved, which the
         // Large Engine sets, the store does not open ("root 1 names an object that is
         // not in any segment"). Power-loss recovery was written for stores in which
         // every commit syncs. Recorded here as it is until the owner decides what a
         // root that is only ever committed with none becomes after a power loss
         // (empty, an older commit, or as now).
         std::printf("%-58s %s\n", "data lost, roots file ahead of it (fail_on_unresolved)",
                     ahead.opened ? "opened" : ("REFUSED: " + ahead.error).c_str());
         CHECK_FALSE(ahead.opened);
         CHECK(ahead.error.find("root 1 names an object that is not in any segment") !=
               std::string::npos);
      }
   }
   fs::remove_all(image);
   fs::remove(roots_at_flush);
}
