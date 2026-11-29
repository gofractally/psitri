#pragma once
#include <cstdint>
#include <stdexcept>
#include <string>

namespace sal
{
   /**
    * A write needed storage the store cannot take: the one type both engines throw for
    * "the store is full" (psitri::storage_full; the Small Engine's arena_full derives from
    * it). It is its own type so that an embedder can tell it from corruption and from I/O
    * failure without reading a message.
    *
    * It is thrown only on a writer's path: from a call that writes into a transaction or a
    * tree, before that call has changed anything. It is never thrown to a reader, a cursor
    * or a snapshot, never from a read-only open, and never by the background threads. The
    * transaction it was thrown into is intact: abort it (everything it wrote is released)
    * or commit what it holds so far. The store stays open for reads and for removes.
    *
    * One call differs: commit() of a Large Engine transaction that has subtree handles
    * open writes them back, can be refused doing so, and then leaves the transaction
    * aborted (nothing of it is published).
    *
    * An I/O error is not this: a file that could not be extended for any reason other
    * than "no space", "over quota" or "file too large" is reported as std::system_error.
    */
   struct storage_full : std::runtime_error
   {
      /// Which limit refused the write.
      enum class bound : uint8_t
      {
         /// The store reached the size its configuration allows (the Large Engine's
         /// max_database_size, the Small Engine's max_segments).
         configured_size,
         /// The filesystem cannot give the store another segment: free space less the
         /// configured margin (min_free_disk_space) is below one segment, or the operating
         /// system refused to reserve the blocks (os_error says why).
         disk_space,
      };

      storage_full(const std::string& what,
                   bound              which,
                   uint64_t           limit      = 0,
                   uint64_t           size       = 0,
                   uint64_t           disk_free  = 0,
                   uint64_t           margin     = 0,
                   int                error      = 0)
          : std::runtime_error(what),
            which(which),
            limit_bytes(limit),
            size_bytes(size),
            disk_free_bytes(disk_free),
            disk_margin_bytes(margin),
            os_error(error)
      {
      }

      bound    which;
      uint64_t limit_bytes;        ///< the size the store may not exceed just now (0: not known)
      uint64_t size_bytes;         ///< the store's size when the write was refused (0: not known)
      uint64_t disk_free_bytes;    ///< disk bound: free space the filesystem reported
      uint64_t disk_margin_bytes;  ///< disk bound: the margin kept free (min_free_disk_space)
      int      os_error;           ///< errno of a refused block reservation, else 0
   };

   /**
    * The files of a store were written by a version of the storage format this build
    * does not read. Thrown by an open, before anything in the store has been read as
    * data or changed; the store has to be recreated (there is no conversion).
    */
   struct incompatible_store : std::runtime_error
   {
      using std::runtime_error::runtime_error;
   };

   /// Where a store stands against its limits (allocator::storage(), the Large Engine's
   /// database::usage()).
   struct storage_usage
   {
      uint64_t size_bytes          = 0;  ///< size of the segment file now
      /// The size the store may not exceed just now: the smaller of max_database_size
      /// and size + filesystem free space - min_free_disk_space.
      uint64_t limit_bytes         = 0;
      uint64_t max_database_size   = 0;  ///< as configured
      uint64_t min_free_disk_space = 0;  ///< as configured
      uint64_t disk_free_bytes     = 0;  ///< free space of the filesystem (statvfs f_bavail)
      bool     disk_free_known     = false;  ///< false: the filesystem would not say; no disk bound
      /// Which of the two bounds is the smaller, so the one in force.
      storage_full::bound bound = storage_full::bound::configured_size;
      /// The last attempt to add a segment was refused (cleared when one succeeds).
      bool cannot_grow = false;
      /// errno of the last refused block reservation, 0 if none since the store last grew.
      int last_reservation_error = 0;
      /// False: this filesystem does not reserve blocks; growth only extends the file.
      bool blocks_reserved = true;
      /// Segments ready or free with their storage, not promised to any session.
      int64_t available_segments = 0;
      /// Segments ordinary writes leave alone once the store cannot grow.
      uint32_t reserve_segments = 0;
      /// Segments the limits would still let the store add.
      uint64_t growable_segments = 0;
      /// The most the segment file can reach in this open (the address space reserved for
      /// it): max_database_size can be raised up to here without reopening.
      uint64_t address_space_bytes = 0;
      /// Writes that failed after they had begun, with any exception (their
      /// transactions could only be aborted). A write asks for the room it needs before
      /// it starts, so it is not refused inside and this stays 0 unless an error that
      /// is not a full store (an I/O error, std::bad_alloc) ended one; a node should
      /// report it if it is not 0.
      uint64_t refusals_inside_writes = 0;
      /// Times the compactor or the read-cache promotion found no segment it could be
      /// promised and left its work for a later pass. It grows on a store that cannot
      /// grow; on one that can, it says the background threads wait for room that
      /// writers are given.
      uint64_t background_deferrals = 0;
      uint64_t segment_bytes     = 0;
   };
}  // namespace sal
