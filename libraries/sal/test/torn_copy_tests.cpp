// A copy of a live object carries the object's own address and sequence in its
// header. A rebuild of the control blocks from the segments (allocator::recover(),
// which is recovery_mode::full_verify, and a power-loss recovery) takes, of two
// copies of one sequence, the one written last. So a copy must not be where
// recovery looks before its content is there: the compactor and copy_on_write
// used to advance the allocation position over the header first and write the
// content afterwards, and a process that died in between left a store that read
// correctly until the next full_verify, and with a page of zeros after it.
//
// These tests take the files as they are at that instant (a process that dies
// keeps every byte it wrote to its shared mappings: the copy of the files is that
// store), recover the copy, and require the object's content. They also plant
// such a header in a store by hand, as a build before the fix left it, and
// require that recovery passes it over.
#include <psitri_test/scratch.hpp>
#include <catch2/catch_test_macros.hpp>
#include <fcntl.h>
#include <unistd.h>
#include <atomic>
#include <chrono>
#include <cstring>
#include <filesystem>
#include <string>
#include <thread>
#include <vector>

#include <sal/allocator_impl.hpp>
#include <sal/allocator_session_impl.hpp>
#include <sal/smart_ptr_impl.hpp>

namespace fs = std::filesystem;

namespace
{
   constexpr uint64_t live_magic   = 0x11FE11FE11FE11FEull;
   constexpr uint64_t filler_magic = 0xF111F111F111F111ull;
   constexpr char     body_byte    = 0x5A;

   // Called from inside the type's copy functions, which is exactly the moment between
   // "the destination has its header" and "the destination has its content".
   struct torn_test_node;
   std::atomic<void (*)(const torn_test_node*)> g_at_copy{nullptr};

   struct torn_test_node : sal::alloc_header
   {
      static constexpr sal::header_type type_id = sal::header_type::start_user_type;
      uint64_t                          magic;
      torn_test_node(uint32_t size, sal::ptr_address_seq seq, uint64_t m) noexcept
          : sal::alloc_header(size, type_id, seq), magic(m)
      {
         std::memset(body(), body_byte, size - sizeof(torn_test_node));
      }
      char*       body() noexcept { return reinterpret_cast<char*>(this) + sizeof(torn_test_node); }
      const char* body() const noexcept
      {
         return reinterpret_cast<const char*>(this) + sizeof(torn_test_node);
      }
      bool body_intact() const noexcept
      {
         for (const char *p = body(), *e = reinterpret_cast<const char*>(this) + size(); p < e; ++p)
            if (*p != body_byte)
               return false;
         return true;
      }
      void compact_to(sal::alloc_header* dst) const noexcept
      {
         if (magic == live_magic)
            if (auto fn = g_at_copy.load())
               fn(this);
         sal::alloc_header::compact_to(dst);
      }
      void copy_to(sal::alloc_header* dst) const noexcept
      {
         if (magic == live_magic)
            if (auto fn = g_at_copy.load())
               fn(this);
         sal::alloc_header::copy_to(dst);
      }
   };

   // The store's files as a reader of the file system finds them now: what a process
   // killed at this instruction leaves. (read(), not a clone of the file: the pages
   // the mapping has dirtied are in the buffer cache, where read() finds them.)
   void copy_store(const fs::path& from, const fs::path& to)
   {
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

   fs::path                      g_store;
   fs::path                      g_image;
   std::atomic<bool>             g_image_taken{false};
   // The copy of the store is complete. (g_image_taken is set when the copy BEGINS,
   // so that only the first copy of a live object takes one: a test that goes on
   // when it sees that flag changes the store while its files are still being read.)
   std::atomic<bool>             g_image_done{false};
   std::atomic<sal::ptr_address> g_copied{sal::null_ptr_address};  // the object being copied
   void                          take_image(const torn_test_node* being_copied)
   {
      if (g_image_taken.exchange(true))
         return;
      g_copied = being_copied->address();
      copy_store(g_store, g_image);
      g_image_done = true;
   }

   sal::runtime_config quiet_config()
   {
      sal::runtime_config cfg;
      cfg.max_pinned_cache_size_mb             = 64;
      cfg.compact_pinned_unused_threshold_mb   = 255;
      cfg.compact_unpinned_unused_threshold_mb = 255;
      return cfg;
   }

   const torn_test_node* root_node(sal::allocator& a, sal::allocator_session& ses,
                                   uint32_t index = 0)
   {
      auto root = ses.get_root<torn_test_node>(sal::root_object_number(index));
      if (!root)
         return nullptr;
      return static_cast<const torn_test_node*>(a.resolve(root.address()).first);
   }

   // recover() on the image of a store, and what its root holds afterwards.
   struct recovered
   {
      bool     found       = false;
      uint64_t magic       = 0;
      bool     body_intact = false;
      uint64_t passed_over = 0;
      // for a failure's report (gofractally/psitri#57): the roots the recovered
      // image holds, and which one was looked at
      std::string roots;
      uint32_t    index = 0;
   };
   // (`of`: the root that holds this address; null: root 0)
   recovered recover_image(const fs::path& image, bool power_loss = false,
                           sal::ptr_address of = sal::null_ptr_address)
   {
      recovered      out;
      sal::allocator a(image, quiet_config(), false);
      sal::allocator::recovery_hooks hooks;
      hooks.restart_threads = false;
      a.set_recovery_hooks(hooks);
      a.register_type_ops<torn_test_node>();
      if (power_loss)
         a.recover_from_power_loss();  // (unsynced tails kept: it scans to the position)
      else
         a.recover();
      out.passed_over = a.recovery_passed_over();
      auto     ses    = a.create_session();
      uint32_t index  = 0;
      for (uint32_t i = 0; i < 64; ++i)
         if (auto root = ses->get_root<torn_test_node>(sal::root_object_number(i)); root)
         {
            out.roots += " " + std::to_string(i) + ":" + std::to_string(*root.address());
            if (of != sal::null_ptr_address && root.address() == of)
               index = i;
         }
      out.index = index;
      if (const auto* node = root_node(a, *ses, index))
      {
         out.found       = true;
         out.magic       = node->magic;
         out.body_intact = node->body_intact();
      }
      return out;
   }
}  // namespace

TEST_CASE("a compactor that dies before it has written a copy leaves nothing recover() takes",
          "[sal][recovery][full_verify][torn_copy]")
{
   g_store = psitri_test::scratch() / "sal_torn_copy_compactor_test";
   g_image = psitri_test::scratch() / "sal_torn_copy_compactor_image";
   fs::remove_all(g_store);
   fs::remove_all(g_image);
   fs::create_directories(g_store);
   g_image_taken = false;
   g_image_done  = false;
   {
      // A compactor that takes any segment with a megabyte of dead space.
      auto cfg                                 = quiet_config();
      cfg.compact_pinned_unused_threshold_mb   = 1;
      cfg.compact_unpinned_unused_threshold_mb = 1;
      sal::allocator a(g_store, cfg, false);
      a.register_type_ops<torn_test_node>();
      g_at_copy = &take_image;
      a.start_background_threads();
      auto ses = a.create_session();

      // Live objects, one per root, each followed by 12 MB of objects that die: every
      // segment holds something live between dead space, so whichever segments the
      // compactor takes first, it has a live object to move out of them.
      const uint32_t                live_roots = 8;
      std::vector<sal::ptr_address> filler;
      for (uint32_t r = 0; r < live_roots; ++r)
      {
         sal::ptr_address live =
             ses->alloc<torn_test_node>(uint32_t(4096), sal::alloc_hint{}, live_magic);
         (void)ses->set_root(sal::root_object_number(r),
                             sal::smart_ptr<torn_test_node>(ses, live), sal::sync_type::none);
         for (int i = 0; i < 12; ++i)
            filler.push_back(
                ses->alloc<torn_test_node>(uint32_t(1 << 20), sal::alloc_hint{}, filler_magic));
      }
      ses->sync(sal::sync_type::none);
      for (auto adr : filler)
         ses->release(adr);
      ses->sync(sal::sync_type::none);

      // (bounded: a compactor that never comes fails the test, it does not hang it)
      const auto give_up = std::chrono::steady_clock::now() + std::chrono::seconds(60);
      // Until the image is COMPLETE, not until it was begun: the roots are cleared
      // below, and an image whose roots file is read after that has no roots
      // (gofractally/psitri#57: on a slower machine the copy of the files, about
      // 100 MB, outlasted the 50 ms that follow, in every full run of the suite).
      while (!g_image_done && std::chrono::steady_clock::now() < give_up)
         std::this_thread::sleep_for(std::chrono::milliseconds(5));
      // let the copy that was in progress finish before the store is closed
      std::this_thread::sleep_for(std::chrono::milliseconds(50));
      g_at_copy = nullptr;
      REQUIRE(g_image_done);
      for (uint32_t r = 0; r < live_roots; ++r)
         (void)ses->set_root(sal::root_object_number(r), sal::smart_ptr<torn_test_node>(),
                             sal::sync_type::none);
   }

   // The store as the compactor's death at that instruction would have left it: the
   // object it was copying must be the object. (Before the fix it was the header and,
   // behind it, whatever the destination held: zeros, or the bytes of a copy the
   // compactor had made there and given back.)
   const auto r = recover_image(g_image, false, g_copied.load());
   INFO("object being copied when the image was taken: " << *g_copied.load()
        << "; roots of the recovered image (index:address):" << r.roots
        << "; root looked at: " << r.index << "; copies passed over: " << r.passed_over);
   REQUIRE(r.found);
   CHECK(r.magic == live_magic);
   CHECK(r.body_intact);
   // Nothing had to be passed over: the copy was not where recovery looks.
   CHECK(r.passed_over == 0);

   fs::remove_all(g_store);
   fs::remove_all(g_image);
}

TEST_CASE("a writer that dies inside copy_on_write leaves nothing recover() takes",
          "[sal][recovery][full_verify][torn_copy]")
{
   g_store = psitri_test::scratch() / "sal_torn_copy_cow_test";
   g_image = psitri_test::scratch() / "sal_torn_copy_cow_image";
   fs::remove_all(g_store);
   fs::remove_all(g_image);
   fs::create_directories(g_store);
   g_image_taken = false;
   {
      sal::allocator a(g_store, quiet_config(), false);
      a.register_type_ops<torn_test_node>();
      a.start_background_threads();
      auto ses = a.create_session();

      sal::ptr_address live =
          ses->alloc<torn_test_node>(uint32_t(4096), sal::alloc_hint{}, live_magic);
      // Published and synced: the object is in the read-only part of its segment, so
      // changing it means copying it (same address, same sequence) further on.
      (void)ses->set_root(sal::root_object_number(0), sal::smart_ptr<torn_test_node>(ses, live),
                          sal::sync_type::none);
      ses->sync(sal::sync_type::none);
      {
         auto lock = ses->lock();
         auto ref  = ses->get_ref<torn_test_node>(live);
         g_at_copy = &take_image;
         ref.modify([](torn_test_node* n) { n->magic = live_magic + 1; });
         g_at_copy = nullptr;
      }
      REQUIRE(g_image_taken);
      (void)ses->set_root(sal::root_object_number(0), sal::smart_ptr<torn_test_node>(),
                          sal::sync_type::none);
   }

   const auto r = recover_image(g_image);
   REQUIRE(r.found);
   CHECK(r.magic == live_magic);
   CHECK(r.body_intact);
   CHECK(r.passed_over == 0);

   fs::remove_all(g_store);
   fs::remove_all(g_image);
}

// Stores in which a build before the fix was killed inside a copy exist, and so may
// stores another implementation wrote: recovery must not take what they hold for the
// object. Planted here by hand: an object's header (address, sequence, size, type)
// in front of something else, later in the same segment or in a newer one.
TEST_CASE("recovery passes over a copy that is not whole", "[sal][recovery][full_verify][torn_copy]")
{
   const auto path = psitri_test::scratch() / "sal_torn_copy_planted_test";
   fs::remove_all(path);
   fs::create_directories(path);
   const uint32_t size = 4096;
   {
      sal::allocator a(path, quiet_config(), false);
      a.register_type_ops<torn_test_node>();
      a.start_background_threads();
      auto ses = a.create_session();

      const auto node_at = [&](sal::ptr_address at)
      {
         auto resolved = a.resolve(at);
         REQUIRE(resolved.first);
         return const_cast<torn_test_node*>(static_cast<const torn_test_node*>(resolved.first));
      };

      sal::ptr_address live = ses->alloc<torn_test_node>(size, sal::alloc_hint{}, live_magic);
      (void)ses->set_root(sal::root_object_number(0), sal::smart_ptr<torn_test_node>(ses, live),
                          sal::sync_type::none);
      // Room for the copies: an object of the same size after it in its own segment, and
      // one in the segment of a session that started later (a newer segment).
      torn_test_node* same_segment =
          node_at(ses->alloc<torn_test_node>(size, sal::alloc_hint{}, uint64_t(0x7777)));
      auto            other = a.create_session();
      torn_test_node* newer_segment =
          node_at(other->alloc<torn_test_node>(size, sal::alloc_hint{}, uint64_t(0x7777)));
      ses->sync(sal::sync_type::none);
      other->sync(sal::sync_type::none);

      const torn_test_node* original = node_at(live);
      const auto header_only = [&](torn_test_node* at)
      {
         // what alloc_data wrote before the content: the header, no checksum
         std::memset(static_cast<void*>(at), 0, size);
         new (at) sal::alloc_header(size, torn_test_node::type_id, original->address_seq());
      };
      const auto whole_copy = [&](torn_test_node* at, uint64_t magic)
      {
         std::memcpy(static_cast<void*>(at), original, size);
         at->clear_checksum();
         at->magic = magic;
      };
      const auto magic_after_recover = [&]
      {
         a.recover();
         const auto* node = root_node(a, *ses);
         REQUIRE(node);
         return node->magic;
      };

      SECTION("later in the same segment")
      {
         header_only(same_segment);
         CHECK(magic_after_recover() == live_magic);
         CHECK(a.recovery_passed_over() == 1);
         // and a copy that IS whole there is the newer one, as it always was
         whole_copy(same_segment, 0xAAAA);
         CHECK(magic_after_recover() == 0xAAAA);
         CHECK(a.recovery_passed_over() == 0);
      }
      SECTION("in a newer segment")
      {
         header_only(newer_segment);
         CHECK(magic_after_recover() == live_magic);
         CHECK(a.recovery_passed_over() == 1);
         whole_copy(newer_segment, 0xBBBB);
         CHECK(magic_after_recover() == 0xBBBB);
         CHECK(a.recovery_passed_over() == 0);
      }
      SECTION("with a checksum that its bytes do not match")
      {
         // A copy made by copying the whole object, header first, from a source that
         // carried a checksum, and cut short: the checksum is the source's, the tail
         // is not there.
         whole_copy(newer_segment, live_magic);
         newer_segment->update_checksum();
         REQUIRE(newer_segment->has_checksum());
         CHECK(magic_after_recover() == live_magic);
         CHECK(a.recovery_passed_over() == 0);  // whole, and checked
         std::memset(newer_segment->body() + 1024, 0, 1024);
         REQUIRE(!newer_segment->verify_checksum());
         CHECK(magic_after_recover() == live_magic);
         CHECK(a.recovery_passed_over() == 1);
         CHECK(root_node(a, *ses)->body_intact());
      }
      SECTION("without a checksum and with part of its content: not detectable")
      {
         // What recovery cannot tell from a whole object: no checksum, and bytes
         // behind the header that are not zero. It is taken, as before. (The
         // compactor and copy_on_write no longer leave one.)
         whole_copy(newer_segment, live_magic);
         std::memset(newer_segment->body() + 1024, 0, 1024);
         CHECK(magic_after_recover() == live_magic);
         CHECK(a.recovery_passed_over() == 0);
         CHECK(!root_node(a, *ses)->body_intact());
      }
      SECTION("a single copy is not asked about")
      {
         // No other copy of the sequence: nothing to fall back to, whatever it holds.
         std::memset(const_cast<torn_test_node*>(original)->body(), 0,
                     size - sizeof(torn_test_node));
         const_cast<torn_test_node*>(original)->magic = 0;
         CHECK(magic_after_recover() == 0);
         CHECK(a.recovery_passed_over() == 0);
      }
      (void)same_segment;
   }
   fs::remove_all(path);
}

TEST_CASE("a power-loss recovery passes over a copy that is not whole",
          "[sal][recovery][torn_copy]")
{
   const auto path = psitri_test::scratch() / "sal_torn_copy_power_loss_test";
   fs::remove_all(path);
   fs::create_directories(path);
   const uint32_t size = 4096;
   {
      sal::allocator a(path, quiet_config(), false);
      a.register_type_ops<torn_test_node>();
      a.start_background_threads();
      auto             ses  = a.create_session();
      sal::ptr_address live = ses->alloc<torn_test_node>(size, sal::alloc_hint{}, live_magic);
      (void)ses->set_root(sal::root_object_number(0), sal::smart_ptr<torn_test_node>(ses, live),
                          sal::sync_type::none);
      auto other = a.create_session();
      auto decoy = other->alloc<torn_test_node>(size, sal::alloc_hint{}, uint64_t(0x7777));
      ses->sync(sal::sync_type::none);
      other->sync(sal::sync_type::none);
      auto* at = const_cast<torn_test_node*>(
          static_cast<const torn_test_node*>(a.resolve(decoy).first));
      const auto seq = a.resolve(live).first->address_seq();
      std::memset(static_cast<void*>(at), 0, size);
      new (at) sal::alloc_header(size, torn_test_node::type_id, seq);
   }
   const auto r = recover_image(path, true);
   REQUIRE(r.found);
   CHECK(r.magic == live_magic);
   CHECK(r.body_intact);
   CHECK(r.passed_over == 1);
   fs::remove_all(path);
}
