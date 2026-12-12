#pragma once
#include <art/detail/node256.hpp>
#include <art/detail/setlist.hpp>
#include <cstring>

namespace art
{
   template <typename Value, typename Arena = arena>
   class art_iterator
   {
     public:
      /// The levels of the path that are kept in the iterator itself. A level
      /// is a node on the way from the root to the leaf, and a set of keys has
      /// one where two of its keys part: random keys part in the first few
      /// bytes, counters and ids in their last few, the fields of a compound
      /// key in a few bytes each. This many is several times what such keys
      /// come to. A set that parts at every byte (a, aa, aaa, ...) is as deep
      /// as its keys are long, and a path deeper than this goes to the heap.
      static constexpr uint32_t inline_depth = 32;

      // The levels in place are not initialised: by the constructor (which is
      // why it is written out: `= default` would have `art_iterator it{}`
      // zero all of them), or by a copy, which copies the levels in use.
      art_iterator() noexcept {}

      art_iterator(const art_iterator& o) noexcept
          : _arena(o._arena), _root(o._root), _leaf_off(o._leaf_off)
      {
         copy_path(o);
      }

      art_iterator(art_iterator&& o) noexcept
          : _arena(o._arena), _root(o._root), _leaf_off(o._leaf_off)
      {
         take_path(o);
      }

      art_iterator& operator=(const art_iterator& o) noexcept
      {
         if (this != &o)
         {
            _arena    = o._arena;
            _root     = o._root;
            _leaf_off = o._leaf_off;
            copy_path(o);
         }
         return *this;
      }

      art_iterator& operator=(art_iterator&& o) noexcept
      {
         if (this != &o)
         {
            _arena    = o._arena;
            _root     = o._root;
            _leaf_off = o._leaf_off;
            take_path(o);
         }
         return *this;
      }

      ~art_iterator()
      {
         if (on_heap()) [[unlikely]]
            delete[] _path;
      }

      std::string_view key() const noexcept
      {
         assert(_arena && _leaf_off != null_offset);
         auto lv = leaf_view<Value>{_arena->template as<leaf_header>(untag_leaf(_leaf_off))};
         return lv.key();
      }

      Value& value() const noexcept
      {
         assert(_arena && _leaf_off != null_offset);
         auto lv = leaf_view<Value>{_arena->template as<leaf_header>(untag_leaf(_leaf_off))};
         return *lv.value();
      }

      art_iterator& operator++() noexcept
      {
         advance();
         return *this;
      }

      art_iterator operator++(int) noexcept
      {
         auto copy = *this;
         advance();
         return copy;
      }

      art_iterator& operator--() noexcept
      {
         retreat();
         return *this;
      }

      art_iterator operator--(int) noexcept
      {
         auto copy = *this;
         retreat();
         return copy;
      }

      bool operator==(const art_iterator& o) const noexcept
      {
         return _leaf_off == o._leaf_off;
      }
      bool operator!=(const art_iterator& o) const noexcept { return !(*this == o); }

     private:
      template <typename V2, typename A2>
      friend class art_map;  // for construction

      template <typename V, typename A>
      friend art_iterator<V, A> make_begin(A& a, offset_t root);

      template <typename V, typename A>
      friend art_iterator<V, A> make_end(A& a, offset_t root);

      template <typename V, typename A>
      friend art_iterator<V, A> make_lower_bound(A& a, offset_t root, std::string_view key);

      struct path_entry
      {
         offset_t node_off;
         uint16_t child_index;  // position in setlist, or byte value for node256
      };

      Arena*      _arena    = nullptr;
      offset_t    _root     = null_offset;
      offset_t    _leaf_off = null_offset;
      uint32_t    _depth    = 0;             // levels of the path in use
      uint32_t    _capacity = inline_depth;  // levels there is room for
      path_entry* _path     = _inline;       // the path: the levels in place, or the heap
      path_entry  _inline[inline_depth];     // not initialised

      bool on_heap() const noexcept { return _path != _inline; }

      /// Whether the path has no room for another level.
      bool full() const noexcept { return _depth == _capacity; }

      /// A push does not make room: who pushes has looked (full()) and, where
      /// there was none, made some (grow, or a descent's `_deeper` twin).
      void push(offset_t node_off, uint16_t child_index) noexcept
      {
         assert(!full());
         _path[_depth++] = {node_off, child_index};
      }

      /// Room for `depth` levels, on the heap; the levels in use are kept.
      /// (Allocation failure ends the process, as it does in the arena's own
      /// noexcept paths.)
      [[gnu::noinline, gnu::cold]] void grow(uint32_t depth) noexcept
      {
         uint32_t capacity = _capacity;
         while (capacity < depth)
            capacity *= 2;
         auto* heap = new path_entry[capacity];  // not initialised either
         std::memcpy(heap, _path, _depth * sizeof(path_entry));
         if (on_heap())
            delete[] _path;
         _path     = heap;
         _capacity = capacity;
      }

      /// The path of `o`, copied into the room this iterator has (which it
      /// keeps: its own heap is not given up for a shorter path).
      void copy_path(const art_iterator& o) noexcept
      {
         _depth = 0;  // nothing of the old path is worth carrying to the heap
         if (o._depth > _capacity) [[unlikely]]
            grow(o._depth);
         _depth = o._depth;
         std::memcpy(_path, o._path, _depth * sizeof(path_entry));
      }

      /// The path of `o`: its heap taken when it has one (and `o` left at the
      /// end), copied when it is in place.
      void take_path(art_iterator& o) noexcept
      {
         if (o.on_heap()) [[unlikely]]
         {
            if (on_heap())
               delete[] _path;
            _path       = o._path;
            _capacity   = o._capacity;
            _depth      = o._depth;
            o._path     = o._inline;
            o._capacity = inline_depth;
            o._depth    = 0;
            o._leaf_off = null_offset;
         }
         else
            copy_path(o);
      }

      // The two descents are what a step of a walk spends its time in. Where
      // the path is full they hand the rest of the descent to a twin that is
      // not inlined, makes room and goes on: a call in tail position, so that
      // the descent itself still calls nothing and needs no frame (with the
      // call to grow() in it, a step forward cost 0.7 ns more of 2.8).

      /// Descend to the leftmost leaf from a given starting offset.
      [[gnu::always_inline]] void descend_to_leftmost(offset_t off) noexcept
      {
         while (off != null_offset && !is_leaf(off))
         {
            if (full()) [[unlikely]]
               return descend_to_leftmost_deeper(off);

            auto* hdr = _arena->template as<node_header>(off);

            // If this node has a value_off, it represents a key that terminates here.
            if (hdr->value_off != null_offset)
            {
               push(off, UINT16_MAX);  // sentinel: value_off was visited
               _leaf_off = hdr->value_off;
               return;
            }

            if (hdr->type == node_type::setlist)
            {
               setlist_view sv{hdr};
               if (sv.num_children() == 0)
                  break;
               push(off, 0);
               off = sv.children()[0];
            }
            else
            {
               uint16_t first = detail::node256_first_child(hdr);
               if (first >= 256)
                  break;
               push(off, first);
               node256_view nv{hdr};
               off = nv.children()[first];
            }
         }

         _leaf_off = (off != null_offset && is_leaf(off)) ? off : null_offset;
      }

      [[gnu::noinline, gnu::cold]] void descend_to_leftmost_deeper(offset_t off) noexcept
      {
         grow(_depth + 1);
         descend_to_leftmost(off);
      }

      /// Descend to the rightmost leaf from a given starting offset.
      void descend_to_rightmost(offset_t off) noexcept
      {
         while (off != null_offset && !is_leaf(off))
         {
            if (full()) [[unlikely]]
               return descend_to_rightmost_deeper(off);

            auto* hdr = _arena->template as<node_header>(off);

            if (hdr->type == node_type::setlist)
            {
               setlist_view sv{hdr};
               if (sv.num_children() > 0)
               {
                  uint16_t last = sv.num_children() - 1;
                  push(off, last);
                  off = sv.children()[last];
               }
               else if (hdr->value_off != null_offset)
               {
                  push(off, UINT16_MAX);
                  _leaf_off = hdr->value_off;
                  return;
               }
               else
                  break;
            }
            else
            {
               uint16_t last = detail::node256_last_child(hdr);
               if (last < 256)
               {
                  push(off, last);
                  node256_view nv{hdr};
                  off = nv.children()[last];
               }
               else if (hdr->value_off != null_offset)
               {
                  push(off, UINT16_MAX);
                  _leaf_off = hdr->value_off;
                  return;
               }
               else
                  break;
            }
         }

         _leaf_off = (off != null_offset && is_leaf(off)) ? off : null_offset;
      }

      [[gnu::noinline, gnu::cold]] void descend_to_rightmost_deeper(offset_t off) noexcept
      {
         grow(_depth + 1);
         descend_to_rightmost(off);
      }

      void advance() noexcept
      {
         // Walk up the stack to find the next unvisited child
         while (_depth > 0)
         {
            auto& top = _path[_depth - 1];
            auto* hdr = _arena->template as<node_header>(top.node_off);

            if (top.child_index == UINT16_MAX)
            {
               // We just visited this node's value_off. Now visit its first child.
               if (hdr->type == node_type::setlist)
               {
                  setlist_view sv{hdr};
                  if (sv.num_children() > 0)
                  {
                     top.child_index = 0;
                     descend_to_leftmost(sv.children()[0]);
                     return;
                  }
               }
               else
               {
                  uint16_t first = detail::node256_first_child(hdr);
                  if (first < 256)
                  {
                     top.child_index = first;
                     node256_view nv{hdr};
                     descend_to_leftmost(nv.children()[first]);
                     return;
                  }
               }
               // No children — pop
               _depth--;
               continue;
            }

            // Advance to next sibling
            if (hdr->type == node_type::setlist)
            {
               setlist_view sv{hdr};
               uint16_t     next = top.child_index + 1;
               if (next < sv.num_children())
               {
                  top.child_index = next;
                  descend_to_leftmost(sv.children()[next]);
                  return;
               }
            }
            else
            {
               uint16_t next = detail::node256_next_child(
                   hdr, static_cast<uint8_t>(top.child_index));
               if (next < 256)
               {
                  top.child_index = next;
                  node256_view nv{hdr};
                  descend_to_leftmost(nv.children()[next]);
                  return;
               }
            }

            _depth--;
         }

         // Exhausted — become end iterator
         _leaf_off = null_offset;
      }

      void retreat() noexcept
      {
         // If at end(), go to the rightmost leaf.
         if (_leaf_off == null_offset)
         {
            if (_arena && _root != null_offset)
            {
               _depth = 0;
               descend_to_rightmost(_root);
            }
            return;
         }

         // Walk up the stack to find the previous entry
         while (_depth > 0)
         {
            auto& top = _path[_depth - 1];
            auto* hdr = _arena->template as<node_header>(top.node_off);

            if (top.child_index == UINT16_MAX)
            {
               // We were at value_off. No previous entry in this node. Pop.
               _depth--;
               continue;
            }

            // Try to go to previous sibling
            if (hdr->type == node_type::setlist)
            {
               if (top.child_index > 0)
               {
                  setlist_view sv{hdr};
                  top.child_index--;
                  descend_to_rightmost(sv.children()[top.child_index]);
                  return;
               }
               // child_index == 0: check value_off
               if (hdr->value_off != null_offset)
               {
                  top.child_index = UINT16_MAX;
                  _leaf_off = hdr->value_off;
                  return;
               }
            }
            else
            {
               uint16_t prev = detail::node256_prev_child(
                   hdr, static_cast<uint8_t>(top.child_index));
               if (prev < 256)
               {
                  top.child_index = prev;
                  node256_view nv{hdr};
                  descend_to_rightmost(nv.children()[prev]);
                  return;
               }
               if (hdr->value_off != null_offset)
               {
                  top.child_index = UINT16_MAX;
                  _leaf_off = hdr->value_off;
                  return;
               }
            }

            _depth--;
         }

         // Exhausted backward — become end iterator
         _leaf_off = null_offset;
      }
   };

   /// Create a begin() iterator.
   template <typename Value, typename Arena>
   art_iterator<Value, Arena> make_begin(Arena& a, offset_t root)
   {
      art_iterator<Value, Arena> it;
      if (root == null_offset)
         return it;
      it._arena = &a;
      it._root  = root;
      it.descend_to_leftmost(root);
      return it;
   }

   /// Create an end() iterator that knows the root (for --).
   template <typename Value, typename Arena>
   art_iterator<Value, Arena> make_end(Arena& a, offset_t root)
   {
      art_iterator<Value, Arena> it;
      it._arena = &a;
      it._root  = root;
      return it;
   }

   /// Create a lower_bound() iterator.
   template <typename Value, typename Arena>
   art_iterator<Value, Arena> make_lower_bound(Arena& a, offset_t root, std::string_view key)
   {
      art_iterator<Value, Arena> it;
      if (root == null_offset)
         return it;
      it._arena = &a;
      it._root  = root;

      offset_t cur   = root;
      uint32_t depth = 0;

      while (cur != null_offset)
      {
         if (is_leaf(cur))
         {
            auto lv = leaf_view<Value>{a.template as<leaf_header>(untag_leaf(cur))};
            if (lv.key() >= key)
            {
               it._leaf_off = cur;
               return it;
            }
            // This leaf is < key — need to advance from stack
            it._leaf_off = cur;
            it.advance();
            return it;
         }

         auto*            hdr    = a.template as<node_header>(cur);
         std::string_view prefix = (hdr->type == node_type::setlist)
                                       ? setlist_view{hdr}.prefix()
                                       : node256_view{hdr}.prefix();
         uint16_t         plen = prefix.size();

         // Compare prefix with key
         uint32_t remaining = key.size() - depth;
         uint32_t cmp_len   = std::min<uint32_t>(plen, remaining);
         int      cmp       = std::memcmp(prefix.data(), key.data() + depth, cmp_len);

         if (cmp > 0 || (cmp == 0 && plen > remaining))
         {
            it.descend_to_leftmost(cur);
            return it;
         }

         if (cmp < 0)
         {
            it._leaf_off = null_offset;
            it.advance();
            return it;
         }

         // Prefix matches
         depth += plen;

         if (depth >= key.size())
         {
            it.descend_to_leftmost(cur);
            return it;
         }

         uint8_t byte = static_cast<uint8_t>(key[depth]);
         depth++;

         if (hdr->type == node_type::setlist)
         {
            setlist_view sv{hdr};
            uint16_t     pos =
                ucc::lower_bound_padded(sv.keys(), sv.num_children(), byte);

            if (pos >= sv.num_children())
            {
               it.advance();
               return it;
            }

            if (it.full()) [[unlikely]]
               it.grow(it._depth + 1);
            it.push(cur, pos);

            if (sv.keys()[pos] > byte)
            {
               it.descend_to_leftmost(sv.children()[pos]);
               return it;
            }

            // Exact match — continue descent
            cur = sv.children()[pos];
         }
         else
         {
            uint16_t slot = detail::node256_lower_bound(hdr, byte);
            if (slot >= 256)
            {
               it.advance();
               return it;
            }

            if (it.full()) [[unlikely]]
               it.grow(it._depth + 1);
            it.push(cur, slot);

            if (slot > byte)
            {
               node256_view nv{hdr};
               it.descend_to_leftmost(nv.children()[slot]);
               return it;
            }

            node256_view nv{hdr};
            cur = nv.children()[slot];
         }
      }

      // Fell off — advance from stack
      if (it._leaf_off == null_offset)
         it.advance();
      return it;
   }

}  // namespace art
