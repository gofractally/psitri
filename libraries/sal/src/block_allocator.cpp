#include <algorithm>
#include <bit>  // Add this for std::countl_zero and std::popcount
#include <sys/resource.h>
#include <sal/block_allocator.hpp>
#include <sal/crash_point.hpp>
#include <sal/debug.hpp>
#include <sal/memory_locking.hpp>

#ifdef __linux__
#include <linux/falloc.h>  // FALLOC_FL_PUNCH_HOLE, FALLOC_FL_KEEP_SIZE
#include <linux/fiemap.h>
#include <linux/fs.h>      // FS_IOC_FIEMAP
#include <sys/ioctl.h>
#endif

// MAP_NORESERVE prevents file-backed MAP_SHARED mappings from consuming
// kernel commit charge (swap reservation).  macOS doesn't need it — its
// unified buffer cache doesn't account commit charge the same way.
#ifndef MAP_NORESERVE
#define MAP_NORESERVE 0
#endif

namespace sal
{
   uint64_t block_allocator::find_max_reservation_size(uint64_t block_size)
   {
      if (block_size == 0)
      {
         SAL_WARN("find_max_reservation_size called with block_size 0");
         return 0;
      }

      if (!is_power_of_2(block_size))
      {
         SAL_ERROR("find_max_reservation_size called with non-power-of-2 block_size: {}",
                   block_size);
         throw std::invalid_argument("block_size must be a power of 2");
      }

      // Set maximum search limit (will be adjusted down to a multiple of block_size)
      // Start with a reasonable upper limit based on current hardware capabilities
      /// (48 bit address space)
      constexpr uint64_t max_limit = 256ULL << 40;  // 256 TB
      uint64_t           high      = (max_limit / block_size) * block_size;

      // Set minimum search limit
      uint64_t low = block_size;  // At least one block

      // Track the largest successful reservation
      uint64_t max_successful = 0;

      sal_debug("Starting binary search for max reservation size with block_size={}", block_size);

      // Binary search for maximum reservation size
      while (low <= high)
      {
         uint64_t mid = low + ((high - low) / 2);

         // Adjust to a multiple of block_size
         mid = (mid / block_size) * block_size;
         if (mid < low)
            mid = low;

         sal_debug("Trying reservation of size {}", mid);

         // Try to reserve this amount of memory
         void* ptr = ::mmap(nullptr,                      // Let the system choose the address
                            mid,                          // Size to reserve
                            PROT_NONE,                    // No access permissions initially
                            MAP_PRIVATE | MAP_ANONYMOUS,  // Private anonymous mapping
                            -1,  // No file descriptor for anonymous mapping
                            0    // No offset
         );

         if (ptr != MAP_FAILED)
         {
            // Success - this size works
            max_successful = mid;
            sal_debug("Successfully reserved {} bytes", mid);

            // Release the mapping before trying a larger size
            ::munmap(ptr, mid);

            // Try a larger size
            low = mid + block_size;
         }
         else
         {
            // Failed - try a smaller size
            sal_debug("Failed to reserve {} bytes: {}", mid, strerror(errno));
            high = mid - block_size;
         }
      }

      if (max_successful > 0)
      {
         sal_debug("Maximum reservation size found: {} bytes ({} blocks)", max_successful,
                   max_successful / block_size);
         return max_successful;
      }

      // If all failed, return a minimal safe value
      SAL_WARN("Could not find any working reservation size, returning minimal size");
      return block_size;  // At least one block
   }

   // [testing] see block_allocator::testing_refuse_address_space_above. Compiled into
   // release builds too (the tests run against them): a thread-local word that is 0
   // unless a test sets it, read once per block_allocator constructed.
   static thread_local uint64_t testing_refuse_above = 0;
   void block_allocator::testing_refuse_address_space_above(uint64_t bytes) noexcept
   {
      testing_refuse_above = bytes;
   }

   block_allocator::block_allocator(std::filesystem::path file,
                                    uint64_t              block_size,
                                    uint32_t              max_blocks,
                                    access_mode           mode)
       : _filename(file), _block_size(block_size)
   {
      _mode                 = mode;
      const bool read_write = (mode == access_mode::read_write);
      // Validate that block_size is a power of 2
      if (!is_power_of_2(block_size))
      {
         SAL_ERROR("block_allocator constructor {} called with non-power-of-2 block_size: {}",
                   file.native(), block_size);
         throw std::invalid_argument("block_size must be a power of 2");
      }

      // Calculate log2 of block_size for efficient addressing using countl_zero
      // For a power of 2 number, log2 is (bit width - leading zeros - 1)
      _log2_block_size = sizeof(block_size) * 8 - std::countl_zero(block_size) - 1;

      // Verify our calculation is correct
      assert((1ULL << _log2_block_size) == block_size);

      _max_blocks       = max_blocks;
      _reserved_base    = nullptr;
      _reservation_size = 0;
      _mapped_base      = nullptr;

      // Cache RLIMIT_MEMLOCK once so reserve() never needs a syscall on the hot path.
      {
         struct rlimit rl;
         if (::getrlimit(RLIMIT_MEMLOCK, &rl) == 0)
            _mlock_limit_bytes = rl.rlim_cur;  // RLIM_INFINITY if unlimited
         else
            _mlock_limit_bytes = RLIM_INFINITY;  // assume no limit on query failure
      }

      // Reserve the maximum virtual address space early to ensure contiguity
      uint64_t max_potential_size = static_cast<uint64_t>(max_blocks) * block_size;
      _reservation_asked          = max_potential_size;
      const uint64_t refuse_above = testing_refuse_above;

      while (max_potential_size > 0)
      {
         // Try to reserve the entire potential address space without mapping files
         if (refuse_above && max_potential_size > refuse_above)
         {
            // [testing] as if the system had refused: block_allocator::
            // testing_refuse_address_space_above
            _reserved_base = MAP_FAILED;
            errno          = ENOMEM;
         }
         else
            _reserved_base = ::mmap(
                nullptr,                      // Let the system choose the address
                max_potential_size,           // Reserve enough space for all potential blocks
                PROT_NONE,                    // No access permissions initially
                MAP_PRIVATE | MAP_ANONYMOUS,  // Private anonymous mapping (not backed by file)
                -1,                           // No file descriptor for anonymous mapping
                0                             // No offset
            );

         if (_reserved_base != MAP_FAILED)
         {
            _reservation_size = max_potential_size;
            SAL_INFO("Reserved contiguous address space:  size={}", _reservation_size);
            break;
         }
         else
         {
            SAL_ERROR("Failed to reserve address space of size {}: {}, trying lower max",
                      max_potential_size, strerror(errno));
            max_potential_size /= 2;
         }
      }

      // Cap _max_blocks to what was actually reserved. The grow() bounds check enforces
      // this at runtime: any MAP_FIXED that would exceed the reservation throws there.
      // Throwing here would break systems whose virtual address space overcommit limit
      // is smaller than the theoretical max (e.g. 16 TB available vs. 32 TB requested).
      uint64_t required = static_cast<uint64_t>(max_blocks) * block_size;
      if (_reservation_size < required)
      {
         uint32_t effective_max = static_cast<uint32_t>(_reservation_size / block_size);
         SAL_WARN(
             "block_allocator: reserved only {} bytes of {} requested — capping max_blocks "
             "from {} to {} (grow() will throw if data exceeds this limit)",
             _reservation_size, required, max_blocks, effective_max);
         _max_blocks = effective_max;
      }

      int flags = O_CLOEXEC;
      int flock_operation;
      if (read_write)
      {  // the WRITE-LOCK: one writer, exclusively
         flags |= O_RDWR;
         flags |= O_CREAT;
         flock_operation = LOCK_EX;
      }
      else
      {  // read-only / copy-on-write openers share; a held write lock
         // (or a concurrent writer) makes this throw — the early exit
         flags |= O_RDONLY;
         flock_operation = LOCK_SH;
      }

      _fd = ::open(file.native().c_str(), flags, 0644);
      if (_fd == -1)
      {
         // Clean up the reservation before throwing
         if (_reserved_base && _reserved_base != MAP_FAILED)
         {
            ::munmap(_reserved_base, _reservation_size);
         }

         sal_debug("Opening file: {}", file.native());
         throw std::runtime_error("unable to open block file");
      }

      if (::flock(_fd, flock_operation | LOCK_NB) != 0)
      {
         // Clean up the reservation before throwing
         if (_reserved_base && _reserved_base != MAP_FAILED)
         {
            ::munmap(_reserved_base, _reservation_size);
         }

         ::close(_fd);
         throw std::system_error{errno, std::generic_category()};
      }

      struct stat statbuf[1];
      if (::fstat(_fd, statbuf) != 0)
      {
         // Clean up the reservation before throwing
         if (_reserved_base && _reserved_base != MAP_FAILED)
         {
            ::munmap(_reserved_base, _reservation_size);
         }

         ::close(_fd);
         throw std::system_error{errno, std::generic_category()};
      }

      _file_size.store(statbuf->st_size, std::memory_order_relaxed);
      if (const uint64_t tail = _file_size.load(std::memory_order_relaxed) % block_size)
      {
         // The file ends inside a block: an owner died between a refused reservation
         // and the trim that follows it (refused_extension). What is past the last whole
         // block was never a block and holds nothing. A writer drops it; a reader maps
         // the whole blocks and leaves the file alone.
         const uint64_t whole = _file_size.load(std::memory_order_relaxed) - tail;
         if (read_write && ::ftruncate(_fd, static_cast<off_t>(whole)) != 0)
         {
            const int err = errno;
            if (_reserved_base && _reserved_base != MAP_FAILED)
               ::munmap(_reserved_base, _reservation_size);
            ::close(_fd);
            throw std::system_error(err, std::generic_category(),
                                    "cannot trim the partial last block of " +
                                        file.generic_string());
         }
         _file_size.store(whole, std::memory_order_relaxed);
      }

      if (_file_size.load(std::memory_order_relaxed) > _reservation_size)
      {
         // Mapping it would run past the reservation, over whatever else is mapped there.
         const auto size = _file_size.load(std::memory_order_relaxed);
         if (_reserved_base && _reserved_base != MAP_FAILED)
            ::munmap(_reserved_base, _reservation_size);
         ::close(_fd);
         throw std::runtime_error("block file " + file.generic_string() + " is " +
                                  std::to_string(size) + " bytes, more than the " +
                                  std::to_string(_reservation_size) +
                                  " bytes of address space that could be reserved for it");
      }

      if (_file_size.load(std::memory_order_relaxed) > 0)
      {
         auto prot = (mode == access_mode::read_only) ? PROT_READ : (PROT_READ | PROT_WRITE);

         // Map the file at the beginning of our reserved space, directly over
         // the reservation: MAP_FIXED replaces it atomically. The range is
         // never unmapped first, so no other mmap in the process can be placed
         // in it.
         // MAP_NORESERVE: the file on disk is the backing store, so there is no
         // need to reserve swap — avoids exhausting the kernel's commit charge
         // and destabilising the OS on repeated runs.
         _mapped_base = ::mmap(_reserved_base, _file_size.load(std::memory_order_relaxed), prot,
                               ((_mode == access_mode::copy_on_write) ? MAP_PRIVATE : MAP_SHARED) |
                                   MAP_FIXED | MAP_NORESERVE,
                               _fd, 0);

         if (_mapped_base != MAP_FAILED)
         {
            // Successfully mapped the file at the beginning of our reserved space
            sal_debug("Successfully mapped existing file at reserved space: base={:#x}, size={}",
                      reinterpret_cast<uintptr_t>(_mapped_base),
                      _file_size.load(std::memory_order_relaxed));

            // Calculate how many blocks we have
            uint32_t block_count = _file_size.load(std::memory_order_relaxed) / _block_size;
            _num_blocks.store(block_count, std::memory_order_release);
         }
         else
         {
            // Mapping failed - clean up and throw
            SAL_ERROR("Failed to map file at reserved space: {}", strerror(errno));

            if (_reserved_base && _reserved_base != MAP_FAILED)
            {
               ::munmap(_reserved_base, _reservation_size);
            }

            ::close(_fd);
            throw std::runtime_error("Failed to map file at reserved address space");
         }
      }
   }

   block_allocator::~block_allocator()
   {
      if (_fd >= 0)
      {
         // The file is mapped inside the reservation, which is released as a
         // whole below. Unmapping the file's part separately first would free
         // that range for other threads' mappings, which the release of the
         // reservation would then unmap from under them.
         const bool inside_reservation =
             _reserved_base && _reserved_base != MAP_FAILED && _reservation_size > 0;
         if (!inside_reservation && _mapped_base && _mapped_base != MAP_FAILED &&
             _file_size.load(std::memory_order_relaxed) > 0)
         {
            ::munmap(_mapped_base, _file_size.load());
         }
         _mapped_base = nullptr;
      }

      // Release the reserved address space if we had one
      if (_reserved_base && _reserved_base != MAP_FAILED && _reservation_size > 0)
      {
         ::munmap(_reserved_base, _reservation_size);
         _reserved_base    = nullptr;
         _reservation_size = 0;
      }

      if (_fd >= 0)
      {
         // Unmapped first, then unlocked, then closed. The lock is given up
         // here and not left to the close: see sal::mapping::~mapping.
         ::flock(_fd, LOCK_UN);
         ::close(_fd);
      }
   }

   bool block_allocator::fsync([[maybe_unused]] bool full) noexcept
   {
      durable_fsync(_fd, full);
      return true; // terminal failures fail-stop; false is never ignored upstream
   }

   void block_allocator::sync(sync_type type) noexcept
   {
      if (type <= sync_type::mprotect || _mode != access_mode::read_write)
         return;
      std::lock_guard l{_resize_mutex};
      const auto      size = _file_size.load(std::memory_order_relaxed);
      if (!_mapped_base || _mapped_base == MAP_FAILED || size == 0)
         return;
      durable_msync(_mapped_base, size,
                    type == sync_type::msync_async ? MS_ASYNC : MS_SYNC);
      if (type >= sync_type::fsync)
         durable_fsync(_fd, type == sync_type::full);
   }

   bool block_allocator::mlock_mapped_blocks(uint32_t desired_num_blocks) noexcept
   {
      std::lock_guard l{_resize_mutex};
      return mlock_mapped_blocks_locked(desired_num_blocks);
   }

   bool block_allocator::mlock_mapped_blocks_locked(uint32_t desired_num_blocks) noexcept
   {
      // Nothing is attempted, counted or logged while memory locking is off.
      if (!memory_locking())
         return false;

      auto file_size = _file_size.load(std::memory_order_relaxed);
      if (!_mapped_base || _mapped_base == MAP_FAILED || file_size == 0)
         return true;

      auto capacity = static_cast<uint32_t>(file_size / _block_size);
      auto target_blocks =
          desired_num_blocks == 0 ? capacity : std::min(desired_num_blocks, capacity);
      auto start_block = _mlock_attempted_blocks.load(std::memory_order_relaxed);
      if (start_block >= target_blocks)
         return true;

      bool all_pinned = true;
      for (uint32_t block = start_block; block < target_blocks; ++block)
      {
         auto*  addr = static_cast<char*>(_mapped_base) + uint64_t(block) * _block_size;
         size_t size = static_cast<size_t>(_block_size);

         if (_mlock_limit_bytes != RLIM_INFINITY && _block_size > _mlock_limit_bytes)
         {
            _skipped_mlock_regions.fetch_add(1, std::memory_order_relaxed);
            _skipped_mlock_bytes.fetch_add(_block_size, std::memory_order_relaxed);
            all_pinned = false;
            if (!_mlock_limit_warned)
            {
               _mlock_limit_warned = true;
               SAL_WARN(
                   "mlock skipped for {}: RLIMIT_MEMLOCK ({} KB) is smaller than block "
                   "size ({} KB).",
                   _filename.native(), _mlock_limit_bytes / 1024, _block_size / 1024);
            }
         }
         else if (::mlock(addr, size) != 0)
         {
            _failed_mlock_regions.fetch_add(1, std::memory_order_relaxed);
            _failed_mlock_bytes.fetch_add(_block_size, std::memory_order_relaxed);
            all_pinned = false;
            if (!_mlock_error_warned)
            {
               _mlock_error_warned = true;
               SAL_ERROR("Failed to mlock {} block {}: {}", _filename.native(), block,
                         strerror(errno));
            }
         }
         else
         {
            _successful_mlock_regions.fetch_add(1, std::memory_order_relaxed);
            _successful_mlock_bytes.fetch_add(_block_size, std::memory_order_relaxed);
         }

         _mlock_attempted_blocks.store(block + 1, std::memory_order_release);
      }

      return all_pinned;
   }

   uint32_t block_allocator::reserve(uint32_t desired_num_blocks, bool mlock)
   {
      if (desired_num_blocks > _max_blocks)
         throw std::runtime_error("unable to reserve, maximum block would be reached");
      if (_mode != access_mode::read_write)
      {
         // growth requires the write lock; existing capacity is still served
         uint32_t capacity = _file_size.load(std::memory_order_relaxed) / _block_size;
         if (desired_num_blocks > capacity)
            throw std::runtime_error("block_allocator: cannot grow a read-only mapping");
         return capacity;
      }

      std::lock_guard l{_resize_mutex};

      // Calculate current capacity in blocks (how many blocks the file can hold)
      uint32_t capacity = _file_size.load(std::memory_order_relaxed) / _block_size;

      // Check if we already have enough space reserved in the file
      if (capacity >= desired_num_blocks)
      {
         if (mlock)
            mlock_mapped_blocks_locked(desired_num_blocks);
         return capacity;
      }

      auto add_count = desired_num_blocks - capacity;
      auto new_size  = _file_size.load(std::memory_order_relaxed) + _block_size * add_count;

      // Grow the file with its blocks reserved: "no space" is reported here.
      if (int err = reserve_file_range(_file_size.load(std::memory_order_relaxed),
                                       _block_size * add_count, true))
      {
         throw std::system_error(err, std::generic_category(),
                                 "cannot reserve " + std::to_string(_block_size * add_count) +
                                     " bytes for " + _filename.generic_string());
      }
      SAL_CRASH_POINT("block:space_reserved");

      auto prot = PROT_READ | PROT_WRITE;

      // Calculate where to map
      void*  map_addr   = static_cast<char*>(_reserved_base) + _file_size;
      size_t map_size   = new_size - _file_size;
      off_t  map_offset = _file_size;

      // Verify the new region fits within the reserved address space.
      // If it doesn't, we would pass an out-of-bounds address to MAP_FIXED, which
      // silently overwrites unrelated mappings and invalidates all existing base pointers.
      if (static_cast<char*>(map_addr) + map_size >
          static_cast<char*>(_reserved_base) + _reservation_size)
      {
         throw std::runtime_error(
             "block_allocator::reserve: mapping would exceed reserved address space "
             "(reserved_base=" +
             std::to_string(reinterpret_cast<uintptr_t>(_reserved_base)) +
             " reservation_size=" + std::to_string(_reservation_size) +
             " map_addr=" + std::to_string(reinterpret_cast<uintptr_t>(map_addr)) +
             " map_size=" + std::to_string(map_size) + ")");
      }

      // Map the file over the reservation in one step. MAP_FIXED replaces the
      // PROT_NONE pages atomically. Unmapping them first left a moment in which
      // the range belonged to nobody: another thread's mmap (a 128 KiB malloc is
      // one) could be placed there, be overwritten by this mapping, and later
      // punch a hole in the file's mapping when it was freed.
      // MAP_NORESERVE: file-backed mapping doesn't need swap reservation.
      void* addr = ::mmap(map_addr, map_size, prot, MAP_SHARED | MAP_FIXED | MAP_NORESERVE, _fd, map_offset);

      if (addr != MAP_FAILED)
      {
         // Successfully mapped the file
         if (capacity == 0)
         {
            // First allocation: save the base pointer
            _mapped_base = addr;
         }

         // Update file size (increases capacity)
         _file_size = new_size;
         if (mlock)
            mlock_mapped_blocks_locked(desired_num_blocks);

         // Return the new capacity (not num_blocks)
         return desired_num_blocks;
      }
      else
      {
         SAL_ERROR("Failed to map file at expected address: {}", strerror(errno));

         // Revert file size and throw
         if (::ftruncate(_fd, _file_size) < 0)
         {
            SAL_ERROR("Additionally failed to restore file size");
         }
         throw std::runtime_error("unable to map file at expected address");
      }
   }

   // A reservation that was to extend the file was refused. The filesystem may have made
   // the file longer before it gave up (ext4 advances the size as it maps extents; macOS
   // keeps what F_PREALLOCATE got): put the end back where it was, so that the file never
   // ends inside a block. A death before the trim leaves the tail; the next open drops it.
   int block_allocator::refused_extension(uint64_t old_size, bool extend, int err) noexcept
   {
      if (!extend)
         return err;
      SAL_CRASH_POINT("block:reservation_refused");
      if (::ftruncate(_fd, static_cast<off_t>(old_size)) != 0)
         SAL_ERROR("{}: cannot restore the size of the file after a refused reservation: {}",
                   _filename.native(), strerror(errno));
      return err;
   }

   int block_allocator::reserve_file_range(uint64_t offset, uint64_t len, bool extend) noexcept
   {
      if (uint32_t n = _testing_fail_count.load(std::memory_order_acquire))
      {
         if (_testing_fail_count.compare_exchange_strong(n, n - 1, std::memory_order_acq_rel))
         {
            if (extend && _testing_fail_partial.load(std::memory_order_relaxed))
            {
               // (a test's partial extension: whether it succeeds does not matter,
               // the refusal below is what is reported. An `if`, not a `(void)`
               // cast: GCC's warn_unused_result is not silenced by the cast.)
               if (::ftruncate(_fd, static_cast<off_t>(offset + len / 3)) != 0)
               {
               }
            }
            return refused_extension(offset, extend,
                                     _testing_fail_errno.load(std::memory_order_relaxed));
         }
      }
      auto unsupported = [](int e) {
         return e == EOPNOTSUPP || e == ENOTSUP || e == ENOSYS || e == EINVAL;
      };
      if (_reserve_on_growth.load(std::memory_order_relaxed) &&
          !_reservation_unsupported.load(std::memory_order_relaxed))
      {
#if defined(__linux__)
         // Mode 0: allocate the blocks of the range (as unwritten extents where the
         // filesystem has them: nothing is written) and, past the end, extend the file.
         int r;
         do
            r = ::fallocate(_fd, 0, static_cast<off_t>(offset), static_cast<off_t>(len));
         while (r != 0 && errno == EINTR);
         if (r == 0)
            return 0;
         if (!unsupported(errno))
            return refused_extension(offset, extend, errno);
#elif defined(__APPLE__)
         if (!extend)
            return 0;  // no storage is ever given back inside the file here (punch_hole)
         // Allocate past the end of the file, then move the end over what was allocated.
         fstore_t store{};
         store.fst_flags   = F_ALLOCATECONTIG | F_ALLOCATEALL;
         store.fst_posmode = F_PEOFPOSMODE;
         store.fst_offset  = 0;
         store.fst_length  = static_cast<off_t>(len);
         int r             = ::fcntl(_fd, F_PREALLOCATE, &store);
         if (r == -1)
         {
            // Not in one piece, then: a disk with 32 MiB free but no 32 MiB run answers
            // the contiguous request with ENOSPC too.
            store.fst_flags = F_ALLOCATEALL;
            r               = ::fcntl(_fd, F_PREALLOCATE, &store);
         }
         if (r != -1)
         {
            if (::ftruncate(_fd, static_cast<off_t>(offset + len)) == 0)
               return 0;
            return refused_extension(offset, extend, errno);  // (RLIMIT_FSIZE: EFBIG)
         }
         if (!unsupported(errno))
            return refused_extension(offset, extend, errno);
#endif
         if (!_reservation_unsupported.exchange(true))
            SAL_WARN("{}: this filesystem does not reserve blocks ({}); the file is only "
                     "extended, and a full disk can end the process with SIGBUS",
                     _filename.native(), strerror(errno));
      }
      if (extend && ::ftruncate(_fd, static_cast<off_t>(offset + len)) < 0)
         return refused_extension(offset, extend, errno);
      return 0;
   }

   bool block_allocator::has_storage(block_number block) const noexcept
   {
#ifdef __linux__
      // One extent of the block's range is enough to know: a punched block has none, and
      // a block that was kept has all of its own (reserved-and-unwritten extents count).
      alignas(struct fiemap) char buffer[sizeof(struct fiemap) + sizeof(struct fiemap_extent)] = {};
      auto* map            = reinterpret_cast<struct fiemap*>(buffer);
      map->fm_start        = *block * _block_size;
      map->fm_length       = _block_size;
      map->fm_extent_count = 1;
      if (::ioctl(_fd, FS_IOC_FIEMAP, map) != 0)
         return false;  // cannot tell: treat it as needing its blocks (asking again is harmless)
      return map->fm_mapped_extents != 0;
#else
      (void)block;
      return true;
#endif
   }

   int block_allocator::back_blocks(block_number block, uint32_t count) noexcept
   {
      if (_mode != access_mode::read_write || count == 0)
         return 0;
      return reserve_file_range(*block * _block_size, uint64_t(count) * _block_size, false);
   }

   std::pair<block_allocator::block_number, block_allocator::offset_ptr> block_allocator::alloc()
   {
      // Atomically claim the next block index without a lock
      uint32_t block_index = _num_blocks.fetch_add(1, std::memory_order_acquire);

      // Check if we hit the max blocks limit
      if (block_index >= _max_blocks)
      {
         // Undo the fetch_add to restore consistent state
         _num_blocks.fetch_sub(1, std::memory_order_release);
         sal_debug("ALLOC: Max blocks reached - _max_blocks={}", _max_blocks);
         throw std::runtime_error("maximum block number reached");
      }

      // Check if we already have this block mapped
      if (block_index < (_file_size / _block_size))
      {
         // Fast path: block already mapped, return the block number and offset
         offset_ptr offset(block_index * _block_size);
         return {block_number(block_index), offset};
      }

      // Slow path: need to map a new block
      try
      {
         // Call reserve() to map more space (with the lock)
         reserve(block_index + 1);

         // After reserve succeeds, our previously claimed block_index is valid
         offset_ptr offset(block_index * _block_size);

         return {block_number(block_index), offset};
      }
      catch (const std::exception& e)
      {
         // If reserve fails, restore consistent state
         _num_blocks.fetch_sub(1, std::memory_order_release);
         sal_debug("ALLOC: Slow path failed - {}", e.what());
         throw;  // Re-throw the original exception
      }
   }

   uint32_t block_allocator::resize(uint32_t desired_num_blocks)
   {
      if (desired_num_blocks > _max_blocks)
         throw std::runtime_error("unable to resize, maximum block limit would be exceeded");

      // First ensure we have enough capacity (reserve handles its own locking)
      reserve(desired_num_blocks);

      // Directly set the number of blocks
      // NOTE: This method is not thread safe with simultaneous use of alloc()
      _num_blocks.store(desired_num_blocks, std::memory_order_release);

      return desired_num_blocks;
   }

   void block_allocator::truncate(uint32_t nblocks)
   {
      if (_mode != access_mode::read_write)
         throw std::runtime_error("block_allocator: cannot truncate a read-only mapping");
      std::unique_lock l{_resize_mutex};

      // Check if the requested size is greater than max_blocks
      if (nblocks > _max_blocks)
         throw std::runtime_error("cannot truncate to size larger than max_blocks");

      // Calculate the new file size
      uint64_t new_size = static_cast<uint64_t>(nblocks) * _block_size;

      // Growing sets the block count as well as the file size, like the other
      // two cases below. resize() takes the lock itself.
      if (new_size > _file_size)
      {
         l.unlock();
         resize(nblocks);
         return;
      }

      // If new size is the same as current, just update num_blocks if needed
      if (new_size == _file_size)
      {
         uint32_t current_blocks = _num_blocks.load(std::memory_order_acquire);
         if (current_blocks != nblocks)
         {
            _num_blocks.store(nblocks, std::memory_order_release);
         }
         return;
      }

      // For shrinking, we need to:
      // 1. Unmap the portion we're going to remove
      // 2. Truncate the file
      // 3. Update our state variables

      // Take the part being removed out of the file mapping by putting the
      // reservation back over it, in one step. It must never be simply
      // unmapped: the address range would be free for any other mmap in the
      // process until it was reserved again.
      void*  unmap_start = static_cast<char*>(_mapped_base) + new_size;
      size_t unmap_size  = _file_size - new_size;

      if (_reserved_base && _reserved_base != MAP_FAILED && _reservation_size > 0)
      {
         // Same flags as the reservation itself, which this becomes part of again.
         if (::mmap(unmap_start, unmap_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                    -1, 0) == MAP_FAILED)
         {
            SAL_WARN("Failed to return part of the file mapping to the reservation: {}",
                     strerror(errno));
            // Continue anyway - the file will still be truncated
         }
      }
      else if (::munmap(unmap_start, unmap_size) != 0)
      {
         // Without a reservation there is nothing to keep: the range goes back
         // to the process.
         SAL_WARN("Failed to unmap portion of file during truncate: {}", strerror(errno));
      }

      // Truncate the file to the new size
      if (::ftruncate(_fd, new_size) < 0)
      {
         // If truncation fails, we need to remap the unmapped portion
         int   prot = PROT_READ | PROT_WRITE;
         void* remapped =
             ::mmap(unmap_start, unmap_size, prot, MAP_SHARED | MAP_FIXED | MAP_NORESERVE, _fd, new_size);

         if (remapped == MAP_FAILED)
         {
            SAL_ERROR("Failed to remap file after truncate failure: {}", strerror(errno));
            // We're in an inconsistent state at this point
            throw std::runtime_error("failed to remap file after truncate failure");
         }

         throw std::system_error(errno, std::generic_category(), "failed to truncate file");
      }

      // Update our state variables
      _file_size = new_size;
      _num_blocks.store(nblocks, std::memory_order_release);

      // Restore the protection on the released virtual address space
      if (_reserved_base && _reservation_size > 0)
      {
         void*  prot_start = static_cast<char*>(_reserved_base) + new_size;
         size_t prot_size  = _reservation_size - new_size;

         if (prot_size > 0)
         {
            // Remap as protected memory to maintain our reservation
            void* protected_area = ::mmap(prot_start, prot_size, PROT_NONE,
                                          MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);

            if (protected_area == MAP_FAILED)
            {
               SAL_WARN("Failed to restore protection on address space after truncate: {}",
                        strerror(errno));
               // Not a fatal error, we can continue without this
            }
         }
      }

      sal_debug("Truncated file to {} blocks ({} bytes)", nblocks, new_size);
   }

   bool block_allocator::punch_hole(block_number block, uint32_t count) noexcept
   {
#ifdef __linux__
      if (_fd < 0 || count == 0)
         return false;

      off_t  offset = static_cast<off_t>(*block) * _block_size;
      off_t  len    = static_cast<off_t>(count) * _block_size;

      // FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE deallocates the disk
      // blocks backing [offset, offset+len) without changing file size.
      // The virtual mapping stays valid; reads return zeroes.
      if (::fallocate(_fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, offset, len) == 0)
      {
         // Also tell the kernel to drop the page cache for this range
         void* addr = static_cast<char*>(_mapped_base) + offset;
         ::madvise(addr, len, MADV_DONTNEED);
         return true;
      }

      // EOPNOTSUPP on filesystems that don't support hole punching (e.g. tmpfs)
      sal_debug("fallocate PUNCH_HOLE failed for block {}: {}", *block, strerror(errno));
      return false;
#else
      (void)block;
      (void)count;
      return false;
#endif
   }
}  // namespace sal
