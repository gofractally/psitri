//! `psitri::merged_cursor` (`<psitri/transactions.hpp>`): a cursor over a
//! frozen delta merged with a base cursor.
//!
//! A port of the C++ class member by member; the names of the private
//! functions and fields are the C++ ones. It has the positioning rules of an
//! engine cursor: `lower_bound` finds the first key at or after its argument
//! and `upper_bound` the last key at or before it. An entry of the delta hides
//! the base's entry of the same key, and a removal in the delta (a tombstone)
//! hides the key altogether.

use crate::delta_store::{Iter, View};
use adb::{KvCursor, MergeableCursor};
use std::convert::Infallible;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Position {
    BeforeFirst,
    OnKey,
    AfterLast,
}

/// C++ `psitri::merged_cursor<Base>`. A new cursor is before the first key.
pub struct MergedCursor<Base: MergeableCursor> {
    delta: View,
    base: Base,
    d: Iter,
    d_live: bool,
    b_live: bool,
    on_delta: bool,
    forward: bool,
    /// The base cursor is no longer at its place.
    moved: bool,
    /// The last search had a bound: the base may have been told to stop
    /// short, so a step is a new search from the key.
    bounded: bool,
    /// The removals the last search or step went over.
    skipped: u32,
    at: Position,
    key: Vec<u8>,
}

impl<Base: MergeableCursor> MergedCursor<Base> {
    pub fn new(delta: View, base: Base) -> Self {
        let d = delta.end();
        MergedCursor {
            delta,
            base,
            d,
            d_live: false,
            b_live: false,
            on_delta: false,
            forward: true,
            moved: false,
            bounded: false,
            skipped: 0,
            at: Position::BeforeFirst,
            key: Vec::new(),
        }
    }

    pub fn seek_begin(&mut self) -> Result<bool, Base::Error> {
        self.forward_from(&[], true)
    }
    /// The first key at or after `key`.
    pub fn lower_bound(&mut self, key: &[u8]) -> Result<bool, Base::Error> {
        self.forward_from(key, true)
    }
    pub fn seek_last(&mut self) -> Result<bool, Base::Error> {
        self.d = self.delta.end();
        self.d_live = self.d.retreat();
        self.b_live = self.base.seek_last()?;
        self.settle_backward(&[])
    }
    /// The last key at or before `key`.
    pub fn upper_bound(&mut self, key: &[u8]) -> Result<bool, Base::Error> {
        self.backward_from(key, true)
    }

    // The searches of a range ([`MergeableCursor`] says what they are). A
    // search without bounds steps over every removal of the delta that lies
    // in its way, however far the next key that is left may be; these look
    // at nothing outside the range, and tell the base the same.

    /// The first key `k` with `lower <= k < upper`. An empty `upper` is no
    /// upper bound.
    pub fn first(&mut self, lower: &[u8], upper: &[u8]) -> Result<bool, Base::Error> {
        if !upper.is_empty() && lower >= upper {
            return Ok(self.nothing(Position::AfterLast));
        }
        self.d = self.delta.at_or_after(lower);
        self.d_live = !self.d.is_end();
        self.b_live = self.base.first(lower, upper)?;
        self.settle_forward(upper)
    }
    /// The last key `k` with `lower <= k < upper`.
    pub fn last(&mut self, lower: &[u8], upper: &[u8]) -> Result<bool, Base::Error> {
        if upper.is_empty() {
            self.d = self.delta.end();
        } else if lower >= upper {
            return Ok(self.nothing(Position::BeforeFirst));
        } else {
            self.d = self.delta.at_or_after(upper);
        }
        self.d_live = self.d.retreat();
        self.b_live = self.base.last(lower, upper)?;
        self.settle_backward(lower)
    }
    fn nothing(&mut self, at: Position) -> bool {
        self.skipped = 0;
        self.at = at;
        self.key.clear();
        false
    }

    // The C++ name; fallible and lending, so it cannot be `Iterator::next`.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<bool, Base::Error> {
        if self.at == Position::AfterLast {
            return Ok(false);
        }
        if self.at == Position::BeforeFirst {
            return self.seek_begin();
        }
        if !self.forward || self.moved || self.bounded {
            let key = std::mem::take(&mut self.key);
            return self.forward_from(&key, false);
        }
        if self.on_delta {
            self.d_live = self.d.advance();
        } else {
            self.b_live = self.base.next()?;
        }
        self.settle_forward(&[])
    }
    pub fn prev(&mut self) -> Result<bool, Base::Error> {
        if self.at == Position::BeforeFirst {
            return Ok(false);
        }
        if self.at == Position::AfterLast {
            return self.seek_last();
        }
        if self.forward || self.moved || self.bounded {
            let key = std::mem::take(&mut self.key);
            return self.backward_from(&key, false);
        }
        if self.on_delta {
            self.d_live = self.d.retreat();
        } else {
            self.b_live = self.base.prev()?;
        }
        self.settle_backward(&[])
    }

    /// How many removals of the delta the last search or step went over
    /// before it came to a key that is left, or to its end: what the search
    /// cost beyond a search of the base. A removal counts whether or not
    /// the base has the key (a key put and removed in the delta is one the
    /// base never had, and is stepped over all the same).
    pub fn skipped(&self) -> u32 {
        self.skipped
    }

    pub fn is_end(&self) -> bool {
        self.at == Position::AfterLast
    }
    pub fn is_rend(&self) -> bool {
        self.at == Position::BeforeFirst
    }

    /// The key of the entry the cursor is on; empty when it is on none.
    pub fn key(&self) -> &[u8] {
        &self.key
    }

    /// C++ `value<std::string>()`.
    pub fn value(&mut self) -> Result<Option<Vec<u8>>, Base::Error> {
        if !self.on_key()? {
            return Ok(None);
        }
        if self.on_delta {
            return Ok(Some(self.d.value().value().to_vec()));
        }
        self.base.value()
    }
    /// C++ `get_value(callback)`.
    pub fn get_value(&mut self, callback: impl FnOnce(&[u8])) -> Result<bool, Base::Error> {
        if !self.on_key()? {
            return Ok(false);
        }
        if self.on_delta {
            callback(self.d.value().value());
            return Ok(true);
        }
        self.base.get_value(callback)
    }
    pub fn is_subtree(&mut self) -> Result<bool, Base::Error> {
        Ok(self.on_key()? && !self.on_delta && self.base.is_subtree()?)
    }

    /// C++ `get(key, callback)`: a point read. It does not change where the
    /// cursor is.
    pub fn get_with(
        &mut self,
        key: &[u8],
        callback: impl FnOnce(&[u8]),
    ) -> Result<bool, Base::Error> {
        if let Some(entry) = self.delta.find(key) {
            if entry.removed {
                return Ok(false);
            }
            callback(entry.value());
            return Ok(true);
        }
        self.moved = true; // the base cursor is used for the read
        self.base.get_with(key, callback)
    }
    /// C++ `get<std::string>(key)`.
    pub fn get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>, Base::Error> {
        let mut result = None;
        self.get_with(key, |v| result = Some(v.to_vec()))?;
        Ok(result)
    }

    // On a key, with both sources where a step expects them.
    fn on_key(&mut self) -> Result<bool, Base::Error> {
        if self.at != Position::OnKey {
            return Ok(false);
        }
        if self.moved {
            let key = std::mem::take(&mut self.key);
            if self.forward {
                self.forward_from(&key, true)?;
            } else {
                self.backward_from(&key, true)?;
            }
        }
        Ok(self.at == Position::OnKey)
    }

    // Position on the first key >= `key` (or > `key` when not inclusive).
    fn forward_from(&mut self, key: &[u8], inclusive: bool) -> Result<bool, Base::Error> {
        if inclusive {
            self.d = self.delta.at_or_after(key);
            self.b_live = if key.is_empty() {
                self.base.seek_begin()?
            } else {
                self.base.lower_bound(key)?
            };
        } else {
            self.d = self.delta.after(key);
            self.b_live = self.base.lower_bound(key)?;
            if self.b_live && self.base.key() == key {
                self.b_live = self.base.next()?;
            }
        }
        self.d_live = !self.d.is_end();
        self.settle_forward(&[])
    }
    // Position on the last key <= `key` (or < `key` when not inclusive).
    fn backward_from(&mut self, key: &[u8], inclusive: bool) -> Result<bool, Base::Error> {
        self.d = if inclusive {
            self.delta.after(key)
        } else {
            self.delta.at_or_after(key)
        };
        self.d_live = self.d.retreat();
        self.b_live = self.base.upper_bound(key)?;
        if !inclusive && self.b_live && self.base.key() == key {
            self.b_live = self.base.prev()?;
        }
        self.settle_backward(&[])
    }

    // Both sources are at their first candidate. Pick the smaller key; the
    // delta wins a tie, and a removal in the delta hides the key.
    //
    // Nothing at or after `upper` is looked at (an empty `upper` is no bound):
    // when the smaller key is there, so is everything that follows on both
    // sides, and the search ends as it does when both have run out. The
    // test comes before a removal is stepped over, so the steps over
    // removals end at the bound too.
    fn settle_forward(&mut self, upper: &[u8]) -> Result<bool, Base::Error> {
        self.forward = true;
        self.moved = false;
        self.bounded = !upper.is_empty();
        self.skipped = 0;
        loop {
            if !self.d_live && !self.b_live {
                self.at = Position::AfterLast;
                self.key.clear();
                return Ok(false);
            }
            let delta_first = self.d_live && (!self.b_live || self.d.key() <= self.base.key());
            if !upper.is_empty() {
                let first = if delta_first {
                    self.d.key()
                } else {
                    self.base.key()
                };
                if first >= upper {
                    self.at = Position::AfterLast;
                    self.key.clear();
                    return Ok(false);
                }
            }
            if delta_first {
                if self.b_live && self.d.key() == self.base.key() {
                    // within the range: a base that is a merge has
                    // removals of its own beyond it
                    self.b_live = self.base.next_before(upper)?;
                }
                if self.d.value().removed {
                    self.skipped = self.skipped.saturating_add(1);
                    self.d_live = self.d.advance();
                    continue;
                }
                self.on_delta = true;
                self.key.clear();
                self.key.extend_from_slice(self.d.key());
            } else {
                self.on_delta = false;
                self.key.clear();
                self.key.extend_from_slice(self.base.key());
            }
            self.at = Position::OnKey;
            return Ok(true);
        }
    }
    // The same from the top: nothing before `lower` is looked at.
    fn settle_backward(&mut self, lower: &[u8]) -> Result<bool, Base::Error> {
        self.forward = false;
        self.moved = false;
        self.bounded = !lower.is_empty();
        self.skipped = 0;
        loop {
            if !self.d_live && !self.b_live {
                self.at = Position::BeforeFirst;
                self.key.clear();
                return Ok(false);
            }
            let delta_last = self.d_live && (!self.b_live || self.d.key() >= self.base.key());
            let last = if delta_last {
                self.d.key()
            } else {
                self.base.key()
            };
            if last < lower {
                self.at = Position::BeforeFirst;
                self.key.clear();
                return Ok(false);
            }
            if delta_last {
                if self.b_live && self.d.key() == self.base.key() {
                    self.b_live = self.base.prev_from(lower)?;
                }
                if self.d.value().removed {
                    self.skipped = self.skipped.saturating_add(1);
                    self.d_live = self.d.retreat();
                    continue;
                }
                self.on_delta = true;
                self.key.clear();
                self.key.extend_from_slice(self.d.key());
            } else {
                self.on_delta = false;
                self.key.clear();
                self.key.extend_from_slice(self.base.key());
            }
            self.at = Position::OnKey;
            return Ok(true);
        }
    }
}

// A merged cursor is itself a mergeable cursor: a transaction can be stacked on
// another transaction's cursor ("the block so far").
impl<Base: MergeableCursor> KvCursor for MergedCursor<Base> {
    type Error = Base::Error;
    fn seek_begin(&mut self) -> Result<bool, Base::Error> {
        MergedCursor::seek_begin(self)
    }
    fn lower_bound(&mut self, key: &[u8]) -> Result<bool, Base::Error> {
        MergedCursor::lower_bound(self, key)
    }
    fn next(&mut self) -> Result<bool, Base::Error> {
        MergedCursor::next(self)
    }
    fn is_end(&self) -> bool {
        MergedCursor::is_end(self)
    }
    fn key(&self) -> &[u8] {
        MergedCursor::key(self)
    }
    fn value(&mut self) -> Result<Option<Vec<u8>>, Base::Error> {
        MergedCursor::value(self)
    }
}
impl<Base: MergeableCursor> MergeableCursor for MergedCursor<Base> {
    fn seek_last(&mut self) -> Result<bool, Base::Error> {
        MergedCursor::seek_last(self)
    }
    fn upper_bound(&mut self, key: &[u8]) -> Result<bool, Base::Error> {
        MergedCursor::upper_bound(self, key)
    }
    fn first(&mut self, lower: &[u8], upper: &[u8]) -> Result<bool, Base::Error> {
        MergedCursor::first(self, lower, upper)
    }
    fn last(&mut self, lower: &[u8], upper: &[u8]) -> Result<bool, Base::Error> {
        MergedCursor::last(self, lower, upper)
    }
    fn next_before(&mut self, upper: &[u8]) -> Result<bool, Base::Error> {
        if upper.is_empty() || self.at != Position::OnKey {
            return MergedCursor::next(self);
        }
        // the first key after this one: this key and a zero byte
        let mut after = std::mem::take(&mut self.key);
        after.push(0);
        MergedCursor::first(self, &after, upper)
    }
    fn prev_from(&mut self, lower: &[u8]) -> Result<bool, Base::Error> {
        if lower.is_empty() || self.at != Position::OnKey {
            return MergedCursor::prev(self);
        }
        if self.key.is_empty() {
            // nothing is before the empty key (and `last` would read an
            // empty upper end as no bound: the last key of all)
            return Ok(self.nothing(Position::BeforeFirst));
        }
        let key = std::mem::take(&mut self.key);
        MergedCursor::last(self, lower, &key)
    }
    fn prev(&mut self) -> Result<bool, Base::Error> {
        MergedCursor::prev(self)
    }
    fn is_rend(&self) -> bool {
        MergedCursor::is_rend(self)
    }
    fn is_subtree(&mut self) -> Result<bool, Base::Error> {
        MergedCursor::is_subtree(self)
    }
    fn get_value(&mut self, callback: impl FnOnce(&[u8])) -> Result<bool, Base::Error> {
        MergedCursor::get_value(self, callback)
    }
    fn get_with(&mut self, key: &[u8], callback: impl FnOnce(&[u8])) -> Result<bool, Base::Error> {
        MergedCursor::get_with(self, key, callback)
    }
}

/// A base with nothing in it: stands in for the tree of a null root, as the
/// node's `EmptyCursor` does (`psitriStorage.cpp`), so that changes kept aside
/// can be read through a [`MergedCursor`] before any tree exists.
#[derive(Clone, Copy, Debug, Default)]
pub struct EmptyCursor;

impl KvCursor for EmptyCursor {
    type Error = Infallible;
    fn seek_begin(&mut self) -> Result<bool, Infallible> {
        Ok(false)
    }
    fn lower_bound(&mut self, _: &[u8]) -> Result<bool, Infallible> {
        Ok(false)
    }
    fn next(&mut self) -> Result<bool, Infallible> {
        Ok(false)
    }
    fn is_end(&self) -> bool {
        true
    }
    fn key(&self) -> &[u8] {
        &[]
    }
    fn value(&mut self) -> Result<Option<Vec<u8>>, Infallible> {
        Ok(None)
    }
}
impl MergeableCursor for EmptyCursor {
    fn seek_last(&mut self) -> Result<bool, Infallible> {
        Ok(false)
    }
    fn upper_bound(&mut self, _: &[u8]) -> Result<bool, Infallible> {
        Ok(false)
    }
    fn prev(&mut self) -> Result<bool, Infallible> {
        Ok(false)
    }
    fn is_rend(&self) -> bool {
        true
    }
    fn is_subtree(&mut self) -> Result<bool, Infallible> {
        Ok(false)
    }
    fn get_value(&mut self, _: impl FnOnce(&[u8])) -> Result<bool, Infallible> {
        Ok(false)
    }
    fn get_with(&mut self, _: &[u8], _: impl FnOnce(&[u8])) -> Result<bool, Infallible> {
        Ok(false)
    }
}
