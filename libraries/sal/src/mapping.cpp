#include <fcntl.h>
#include <sal/debug.hpp>
#include <sal/durable_io.hpp>
#include <sal/mapping.hpp>
#include <sal/memory_locking.hpp>

#include <cassert>
#include <system_error>

#include <sys/file.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

namespace sal
{
   namespace
   {
      int get_prot(access_mode mode)
      {
         if (mode == access_mode::read_write || mode == access_mode::copy_on_write)
            return PROT_READ | PROT_WRITE;
         assert(mode == access_mode::read_only);
         return PROT_READ;
      }

      int get_flags(access_mode mode)
      {
         return mode == access_mode::copy_on_write ? MAP_PRIVATE : MAP_SHARED;
      }

      void try_pin(bool* pinned, void* base, std::size_t size)
      {
         if (*pinned && !memory_locking())
            *pinned = false;
         if (*pinned)
         {
            bool success = ::mlock(base, size) == 0;
            if (!success && debug_memory)
            {
               SAL_WARN("Failed to mlock memory region: addr={:#x}, size={}",
                        reinterpret_cast<uintptr_t>(base), size);
            }
            *pinned = success;
         }
      }
   }  // namespace

   mapping::mapping(const std::filesystem::path& file, access_mode mode, bool pin)
       : _mode(mode), _pinned(pin)
   {
      int flags = O_CLOEXEC;
      int flock_operation;
      if (mode == access_mode::read_write)
      {
         flags |= O_RDWR;
         flags |= O_CREAT;
         flock_operation = LOCK_EX;
      }
      else
      {
         flags |= O_RDONLY;
         flock_operation = LOCK_SH;
      }
      _fd = ::open(file.native().c_str(), flags, 0644);
      if (_fd == -1)
      {
         SAL_ERROR("Failed to open file: {}, error={}", file.native(), strerror(errno));
         throw std::system_error{errno, std::generic_category()};
      }
      if (::flock(_fd, flock_operation | LOCK_NB) != 0)
      {
         SAL_ERROR("Failed to lock file: {}, error={}", file.native(), strerror(errno));
         ::close(_fd);
         throw std::system_error{errno, std::generic_category()};
      }
      struct stat statbuf[1];
      if (::fstat(_fd, statbuf) != 0)
      {
         SAL_ERROR("Failed to stat file: {}, error={}", file.native(), strerror(errno));
         ::close(_fd);
         throw std::system_error{errno, std::generic_category()};
      }
      _size = statbuf->st_size;
      if (_size == 0)
      {
         _data = nullptr;
         SAL_INFO("Opened empty file: {}", file.native());
      }
      else
      {
         if (auto addr = ::mmap(nullptr, _size, get_prot(mode), get_flags(mode), _fd, 0);
             addr != MAP_FAILED)
         {
            _data = addr;
            try_pin(&_pinned, addr, _size);
            SAL_INFO("Mapped file: {}, size={}, addr={:#x}", file.native(), _size,
                     reinterpret_cast<uintptr_t>(addr));
         }
         else
         {
            SAL_ERROR("Failed to mmap file: {}, size={}, error={}", file.native(), _size,
                      strerror(errno));
            ::close(_fd);
            throw std::system_error{errno, std::generic_category()};
         }
      }
   }

   mapping::~mapping()
   {
      if (auto p = _data.load())
      {
         if (debug_memory)
         {
            SAL_INFO("Unmapping memory: addr={:#x}, size={}", reinterpret_cast<uintptr_t>(p),
                     _size);
         }
         ::munmap(p, _size);
      }
      // The lock is given up here and not left to the close. A flock belongs to
      // the open file, not to the descriptor: it lasts while any copy of the
      // descriptor is left (on Linux: or any mapping made through it), and a child
      // process has a copy of every descriptor of this one from its fork until
      // its exec, close-on-exec or not. While any thread is starting a child, the
      // close alone would leave the file locked until that exec, and a store just
      // closed could not be opened. LOCK_UN releases the lock whatever copies
      // exist.
      //
      // What follows from "whatever copies exist": a forked child that does not
      // leave by exec or _exit but destroys a store it inherited open now unlocks
      // that store for its parent too, where before it only closed its own copy
      // of the descriptor. A child must not run this destructor on what it
      // inherited.
      ::flock(_fd, LOCK_UN);
      ::close(_fd);
   }

   std::shared_ptr<void> mapping::resize(std::size_t new_size)
   {
      if (new_size < _size)
      {
         SAL_WARN("Shrinking mapping not implemented: current={}, requested={}", _size, new_size);
         throw std::runtime_error("Not implemented: shrink mapping");
      }
      else if (new_size == _size)
      {
         return nullptr;
      }

      SAL_INFO("Resizing mapping: current={}, new={}", _size, new_size);

      struct munmapper
      {
         ~munmapper()
         {
            if (addr)
            {
               ::munmap(addr, size);
            }
         }
         void*       addr = nullptr;
         std::size_t size;
      };
      // Do this first, because it can throw
      auto result = std::make_shared<munmapper>();
      if (::ftruncate(_fd, new_size) < 0)
      {
         SAL_ERROR("Failed to resize file: current={}, new={}, error={}", _size, new_size,
                   strerror(errno));
         throw std::system_error{errno, std::generic_category()};
      }
      auto prot = get_prot(_mode);
#ifdef MAP_FIXED_NOREPLACE
      // Try to extend the existing mapping (only when a mapping already exists —
      // if _data is null there is nothing to extend and nullptr+0==nullptr would
      // falsely pass the addr==end check below)
      if (_data.load() != nullptr)
      {
         auto end = (char*)_data.load() + _size;
         auto addr =
             ::mmap(end, new_size - _size, prot, get_flags(_mode) | MAP_FIXED_NOREPLACE, _fd, _size);
         if (addr == end)
         {
            try_pin(&_pinned, end, new_size - _size);
            _size = new_size;
            SAL_INFO("Extended existing mapping: addr={:#x}, new_size={}",
                     reinterpret_cast<uintptr_t>(_data.load()), _size);
            return nullptr;
         }
         else
         {
            if (addr != MAP_FAILED)
            {
               // fail safe in case the kernel does not support MAP_FIXED_NOREPLACE
               ::munmap(addr, new_size - _size);
            }
         }
      }
#endif
      // Move the mapping to a new location
      if (auto addr = ::mmap(nullptr, new_size, prot, get_flags(_mode), _fd, 0); addr != MAP_FAILED)
      {
         result->addr = _data.load();
         result->size = _size;
         _data        = addr;
         _size        = new_size;
         try_pin(&_pinned, addr, _size);
         SAL_INFO("Remapped to new location: old_addr={:#x}, new_addr={:#x}, size={}",
                  reinterpret_cast<uintptr_t>(result->addr), reinterpret_cast<uintptr_t>(addr),
                  _size);
         return std::shared_ptr<void>(std::move(result), result->addr);
      }
      else
      {
         SAL_ERROR("Failed to remap file: size={}, error={}", new_size, strerror(errno));
         throw std::system_error{errno, std::generic_category()};
      }
   }

   void mapping::sync(sync_type st) noexcept
   {
      if (st <= sync_type::mprotect)
         return;
      if (st == sync_type::msync_async)
      {
         durable_msync(data(), size(), MS_ASYNC);
      }
      else if (st == sync_type::msync_sync)
      {
         durable_msync(data(), size(), MS_SYNC);
      }
      else if (st == sync_type::fsync)
      {
         durable_msync(data(), size(), MS_SYNC);
         durable_fsync(_fd);
      }
      else if (st == sync_type::full)
      {
         durable_msync(data(), size(), MS_SYNC);
         durable_fsync(_fd, true);
      }
   }
}  // namespace sal
