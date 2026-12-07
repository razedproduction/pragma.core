use std::any::{Any, TypeId, type_name};
use std::collections::HashMap;
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError};

/// A resource key: the type and its name for error messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResourceKey {
    pub(crate) id: TypeId,
    pub(crate) name: &'static str,
}

impl ResourceKey {
    pub(crate) fn of<T: 'static>() -> Self {
        Self {
            id: TypeId::of::<T>(),
            name: type_name::<T>(),
        }
    }
}

/// A resource slot: a type-erased `RwLock<T>`.
struct Slot {
    name: &'static str,
    cell: Box<dyn Any + Send + Sync>,
}

impl Slot {
    fn typed<T: 'static>(&self) -> Option<&RwLock<T>> {
        self.cell.downcast_ref::<RwLock<T>>()
    }
}

/// Why a resource could not be borrowed.
pub(crate) enum Borrow {
    Missing,
    Busy,
}

/// The frame's resource storage: one value per type.
///
/// Each resource lives in its own typed slot with a read/write lock. The graph
/// guarantees at build time that concurrently running tasks do not conflict in their access,
/// so locks are never waited on during a frame: a busy slot means an error ([`GraphError::BorrowConflict`]),
/// not a wait. The graph does not own the resources: the same graph can run over different
/// `Resources` instances (for example over an "extract" copy of the state for rendering).
///
/// ```
/// use pragma_graph::Resources;
///
/// struct Score(u32);
/// struct Settings { volume: f32 }
///
/// let mut res = Resources::new();
/// assert!(res.insert(Score(0)).is_none());
/// res.insert(Settings { volume: 0.8 });
///
/// // Between frames the owner changes resources directly, without locks.
/// if let Some(score) = res.get_mut::<Score>() {
///     score.0 += 10;
/// }
/// assert_eq!(res.get::<Score>().map(|s| s.0), Some(10));
///
/// let old = res.insert(Score(99)); // one value per type: replaces and returns the old one
/// assert_eq!(old.map(|s| s.0), Some(10));
/// assert_eq!(res.remove::<Settings>().map(|s| s.volume), Some(0.8));
/// assert!(!res.contains::<Settings>());
/// assert_eq!(res.len(), 1);
/// ```
///
/// [`GraphError::BorrowConflict`]: crate::GraphError::BorrowConflict
pub struct Resources {
    /// Type → index in `slots`. Used by the owner API and when a graph resolves its resources;
    /// a frame reaches the slots by index (DECISIONS #50).
    index: HashMap<TypeId, usize>,
    /// `None`: a removed resource; the index is reused by the next new type.
    slots: Vec<Option<Slot>>,
    free: Vec<usize>,
    /// Unique among all `Resources` of the process and renewed whenever a type is added or
    /// removed: a graph that resolved its slot indices under this stamp may keep using them.
    stamp: u64,
}

/// The source of [`Resources::stamp`] values.
static NEXT_STAMP: AtomicU64 = AtomicU64::new(1);

fn next_stamp() -> u64 {
    NEXT_STAMP.fetch_add(1, Ordering::Relaxed)
}

impl Default for Resources {
    fn default() -> Self {
        Self {
            index: HashMap::new(),
            slots: Vec::new(),
            free: Vec::new(),
            stamp: next_stamp(),
        }
    }
}

impl fmt::Debug for Resources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Sorted: the slot order depends on the insertion history, and the output must be reproducible.
        let mut names: Vec<&str> = self.slots.iter().flatten().map(|s| s.name).collect();
        names.sort_unstable();
        f.debug_struct("Resources").field("types", &names).finish()
    }
}

impl Resources {
    /// An empty storage.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores a resource; returns the previous value of this type, if there was one.
    pub fn insert<T: Send + Sync + 'static>(&mut self, value: T) -> Option<T> {
        // Replacing a value keeps its slot (and the stamp): graphs need not resolve again. The
        // slot's `RwLock` stays too, poisoned or not: poisoning is ignored on every access
        // (`read_at`/`write_at`, `get_mut`), so it is never observable.
        if let Some(cell) = self.get_mut::<T>() {
            return Some(std::mem::replace(cell, value));
        }
        let slot = Slot {
            name: type_name::<T>(),
            cell: Box::new(RwLock::new(value)),
        };
        let index = match self.free.pop() {
            Some(index) => {
                if let Some(free) = self.slots.get_mut(index) {
                    *free = Some(slot);
                }
                index
            }
            None => {
                self.slots.push(Some(slot));
                self.slots.len().saturating_sub(1)
            }
        };
        self.index.insert(TypeId::of::<T>(), index);
        self.stamp = next_stamp();
        None
    }

    /// Removes a resource and returns it.
    pub fn remove<T: Send + Sync + 'static>(&mut self) -> Option<T> {
        let index = self.index.remove(&TypeId::of::<T>())?;
        self.free.push(index);
        self.stamp = next_stamp();
        let old = self.slots.get_mut(index)?.take()?;
        Self::into_value(old)
    }

    fn into_value<T: 'static>(slot: Slot) -> Option<T> {
        let cell = slot.cell.downcast::<RwLock<T>>().ok()?;
        Some(cell.into_inner().unwrap_or_else(PoisonError::into_inner))
    }

    /// Whether there is a resource of type `T`.
    #[must_use]
    pub fn contains<T: 'static>(&self) -> bool {
        self.index.contains_key(&TypeId::of::<T>())
    }

    /// The slot index of a resource, for [`read_at`](Self::read_at)/[`write_at`](Self::write_at).
    pub(crate) fn slot_index(&self, key: ResourceKey) -> Option<usize> {
        self.index.get(&key.id).copied()
    }

    /// Identifies this storage and its set of types (see the `stamp` field).
    pub(crate) fn stamp(&self) -> u64 {
        self.stamp
    }

    /// Number of resources.
    #[must_use]
    pub fn len(&self) -> usize {
        self.index.len()
    }

    /// Whether the storage is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// A resource for reading. Outside a frame (the graph runs only over `&mut Resources`) a slot
    /// is never write-locked, so `None` only means "no such resource".
    #[must_use]
    pub fn get<T: 'static>(&self) -> Option<Res<'_, T>> {
        self.read::<T>().ok()
    }

    /// A resource for writing: no locking, via an exclusive reference.
    pub fn get_mut<T: 'static>(&mut self) -> Option<&mut T> {
        let index = *self.index.get(&TypeId::of::<T>())?;
        let slot = self.slots.get_mut(index)?.as_mut()?;
        let cell = slot.cell.downcast_mut::<RwLock<T>>()?;
        Some(cell.get_mut().unwrap_or_else(PoisonError::into_inner))
    }

    /// The typed slot at `index`. A stale or foreign index cannot reach the wrong data: the
    /// downcast checks the type, and a mismatch is `Missing`.
    fn slot_at<T: 'static>(&self, index: usize) -> Result<&RwLock<T>, Borrow> {
        self.slots
            .get(index)
            .and_then(Option::as_ref)
            .and_then(Slot::typed::<T>)
            .ok_or(Borrow::Missing)
    }

    fn read<T: 'static>(&self) -> Result<Res<'_, T>, Borrow> {
        let index = self.index.get(&TypeId::of::<T>()).ok_or(Borrow::Missing)?;
        self.read_at(*index)
    }

    // Poisoning (a task panicking mid-write) is no reason to panic: that task's error has already
    // been returned from the frame, and whether the data is consistent is for the user to decide.
    pub(crate) fn read_at<T: 'static>(&self, index: usize) -> Result<Res<'_, T>, Borrow> {
        match self.slot_at::<T>(index)?.try_read() {
            Ok(guard) => Ok(Res(guard)),
            Err(TryLockError::Poisoned(poisoned)) => Ok(Res(poisoned.into_inner())),
            Err(TryLockError::WouldBlock) => Err(Borrow::Busy),
        }
    }

    pub(crate) fn write_at<T: 'static>(&self, index: usize) -> Result<ResMut<'_, T>, Borrow> {
        match self.slot_at::<T>(index)?.try_write() {
            Ok(guard) => Ok(ResMut(guard)),
            Err(TryLockError::Poisoned(poisoned)) => Ok(ResMut(poisoned.into_inner())),
            Err(TryLockError::WouldBlock) => Err(Borrow::Busy),
        }
    }
}

/// A resource borrowed for reading.
///
/// Dereferences to `T`; returned by [`TaskContext::read`](crate::TaskContext::read) and
/// [`Resources::get`]. Drop it as soon as the data is no longer needed.
///
/// ```
/// use pragma_graph::Resources;
///
/// let mut res = Resources::new();
/// res.insert(vec![1, 2, 3]);
/// let numbers = res.get::<Vec<i32>>();
/// assert_eq!(numbers.as_deref().map(Vec::len), Some(3));
/// ```
pub struct Res<'a, T>(RwLockReadGuard<'a, T>);

impl<T> Deref for Res<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: fmt::Debug> fmt::Debug for Res<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

/// A resource borrowed for writing.
///
/// Dereferences to `&mut T`; returned by [`TaskContext::write`](crate::TaskContext::write) (see
/// the [`TaskContext`](crate::TaskContext) example). Taking the same resource twice in one task
/// while the first guard is alive is a [`GraphError::BorrowConflict`].
///
/// [`GraphError::BorrowConflict`]: crate::GraphError::BorrowConflict
pub struct ResMut<'a, T>(RwLockWriteGuard<'a, T>);

impl<T> Deref for ResMut<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> DerefMut for ResMut<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: fmt::Debug> fmt::Debug for ResMut<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_replace_remove() {
        let mut r = Resources::new();
        assert!(r.is_empty());
        assert_eq!(r.insert(1_u32), None);
        assert_eq!(r.insert(2_u32), Some(1));
        assert!(r.contains::<u32>());
        assert!(!r.contains::<u64>());
        *r.get_mut::<u32>().unwrap() += 1;
        assert_eq!(*r.get::<u32>().unwrap(), 3);
        assert_eq!(r.remove::<u32>(), Some(3));
        assert_eq!(r.len(), 0);
    }

    #[test]
    fn write_excludes_other_borrows() {
        let mut r = Resources::new();
        r.insert(String::from("x"));
        let at = r.slot_index(ResourceKey::of::<String>()).unwrap();
        let w = r.write_at::<String>(at).ok().unwrap();
        assert!(matches!(r.read::<String>(), Err(Borrow::Busy)));
        assert!(matches!(r.write_at::<String>(at), Err(Borrow::Busy)));
        drop(w);
        let a = r.read::<String>().ok().unwrap();
        let b = r.read::<String>().ok().unwrap();
        assert_eq!(*a, *b);
        assert!(matches!(r.read::<u8>(), Err(Borrow::Missing)));
        // A wrong type at a valid index is `Missing`, never a foreign value.
        assert!(matches!(r.read_at::<u8>(at), Err(Borrow::Missing)));
        assert!(matches!(r.write_at::<String>(at + 1), Err(Borrow::Missing)));
    }

    #[test]
    fn stamp_changes_only_with_the_set_of_types() {
        let mut r = Resources::new();
        let empty = r.stamp();
        assert_ne!(Resources::new().stamp(), empty);
        r.insert(1_u32);
        let one = r.stamp();
        assert_ne!(one, empty);
        let at = r.slot_index(ResourceKey::of::<u32>());
        assert_eq!(r.insert(2_u32), Some(1));
        assert_eq!(r.stamp(), one); // a replaced value keeps its slot
        assert_eq!(r.slot_index(ResourceKey::of::<u32>()), at);
        r.insert(String::new());
        assert_eq!(r.remove::<u32>(), Some(2));
        assert!(r.remove::<u32>().is_none());
        let removed = r.stamp();
        assert_ne!(removed, one);
        // The freed slot is reused by the next new type.
        r.insert(3_u64);
        assert_eq!(r.slot_index(ResourceKey::of::<u64>()), at);
        assert_ne!(r.stamp(), removed);
        assert_eq!(r.len(), 2);
        assert_eq!(r.get::<u64>().map(|v| *v), Some(3));
        assert!(r.get::<u32>().is_none());
    }

    #[test]
    fn debug_lists_types_sorted() {
        let mut r = Resources::new();
        r.insert(1_u64);
        r.insert(1_u8);
        assert_eq!(format!("{r:?}"), r#"Resources { types: ["u64", "u8"] }"#);
    }
}
