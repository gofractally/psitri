//! `sal/mapped_memory/`: the structs of the `header` file and of a segment.
//!
//! The read-only view reads three fields of the `header` file (its stamp and the
//! clean-exit flag). The rest is laid out here, as opaque blocks of the pinned
//! sizes, so that every number `SAL_PIN_LAYOUT` asserts in
//! `mapped_memory/allocator_state.hpp` is asserted here at compile time too.

pub mod allocator_state;
pub(crate) mod cache_difficulty;
pub(crate) mod pinned_map;
pub(crate) mod rcache_queue;
pub(crate) mod read_lock_queue;
pub(crate) mod release_queue;
pub mod segment;
