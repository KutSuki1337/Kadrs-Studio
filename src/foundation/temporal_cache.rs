//! Small, deterministic CPU cache for immutable, tightly packed source
//! frames. It neither owns a decoder nor implements Temporal Brush rendering.
//! Cache keys are coordinates in the decode/processing domain, not file paths.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::error::Error;
use std::fmt;
use std::num::NonZeroU128;

pub const MAX_FRAME_AXIS: u32 = 8192;
pub const MAX_CACHE_ENTRIES: usize = 2_048;
pub const MAX_CACHE_BYTES: usize = 512 * 1024 * 1024;

/// Opaque source nonce. A caller must mint a distinct value for each source
/// in a cache and a new content revision whenever its decoded pixels change.
/// It is not a name, path, byte hash, or timeline clip ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceIdentity(NonZeroU128);

impl SourceIdentity {
    pub const fn new(nonce: NonZeroU128) -> Self {
        Self(nonce)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContentRevision(u64);

impl ContentRevision {
    pub const fn new(generation: u64) -> Self {
        Self(generation)
    }
}

/// Index in decoded source presentation order; distinct from any project's
/// output FrameIndex. It is not a timestamp or a byte offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceFrameIndex(u64);

impl SourceFrameIndex {
    pub const fn new(index: u64) -> Self {
        Self(index)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// A stage namespace, its implementation revision, and the generation of
/// parameters affecting the cached pixels. Change the latter when settings,
/// color conversion, rotation, or temporal neighborhood policy changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AlgorithmRevision {
    family: u32,
    implementation: u32,
    configuration: u64,
}

impl AlgorithmRevision {
    pub const fn new(family: u32, implementation: u32, configuration: u64) -> Self {
        Self {
            family,
            implementation,
            configuration,
        }
    }
}

/// Matching even output sizes do not let an approximate draft frame stand
/// in for full quality. Draft profiles also have separate key space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RenderDomain {
    Draft { profile: u32 },
    Full,
}

/// Tight storage, with no row padding. Planar inputs are ordered Y, U, V.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FrameFormat {
    Rgb24,
    Rgba8,
    Yuv444p8Limited,
    Yuv420p8Limited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FrameLayout {
    width: u32,
    height: u32,
    format: FrameFormat,
    bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneLayout {
    pub offset_bytes: usize,
    pub row_bytes: usize,
    pub rows: usize,
}

impl FrameLayout {
    pub fn new(width: u32, height: u32, format: FrameFormat) -> Result<Self, CacheError> {
        if width == 0 || height == 0 || width > MAX_FRAME_AXIS || height > MAX_FRAME_AXIS {
            return Err(CacheError::InvalidExtent { width, height });
        }
        let w = width as usize;
        let h = height as usize;
        let area = w.checked_mul(h).ok_or(CacheError::LayoutOverflow)?;
        let bytes = match format {
            FrameFormat::Rgb24 | FrameFormat::Yuv444p8Limited => area.checked_mul(3),
            FrameFormat::Rgba8 => area.checked_mul(4),
            FrameFormat::Yuv420p8Limited => w
                .div_ceil(2)
                .checked_mul(h.div_ceil(2))
                .and_then(|chroma| chroma.checked_mul(2))
                .and_then(|two_chroma| area.checked_add(two_chroma)),
        }
        .ok_or(CacheError::LayoutOverflow)?;
        Ok(Self {
            width,
            height,
            format,
            bytes,
        })
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    pub const fn format(self) -> FrameFormat {
        self.format
    }

    pub const fn byte_len(self) -> usize {
        self.bytes
    }

    pub const fn plane_count(self) -> usize {
        match self.format {
            FrameFormat::Rgb24 | FrameFormat::Rgba8 => 1,
            FrameFormat::Yuv444p8Limited | FrameFormat::Yuv420p8Limited => 3,
        }
    }

    pub fn plane(self, index: usize) -> Option<PlaneLayout> {
        if index >= self.plane_count() {
            return None;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let (offset_bytes, row_bytes, rows) = match self.format {
            FrameFormat::Rgb24 => (0, w * 3, h),
            FrameFormat::Rgba8 => (0, w * 4, h),
            FrameFormat::Yuv444p8Limited => (index * w * h, w, h),
            FrameFormat::Yuv420p8Limited if index == 0 => (0, w, h),
            FrameFormat::Yuv420p8Limited => {
                let cw = w.div_ceil(2);
                let ch = h.div_ceil(2);
                (w * h + (index - 1) * cw * ch, cw, ch)
            }
        };
        Some(PlaneLayout {
            offset_bytes,
            row_bytes,
            rows,
        })
    }
}

/// Complete decode/cache identity. It intentionally cannot hold a path,
/// shared source buffer, or unbounded user-supplied label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FrameKey {
    pub source: SourceIdentity,
    pub content_revision: ContentRevision,
    pub source_frame: SourceFrameIndex,
    pub layout: FrameLayout,
    pub algorithm: AlgorithmRevision,
    pub domain: RenderDomain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheLimits {
    max_bytes: usize,
    max_entries: usize,
}

impl CacheLimits {
    pub fn new(max_bytes: usize, max_entries: usize) -> Result<Self, CacheError> {
        if max_bytes == 0
            || max_bytes > MAX_CACHE_BYTES
            || max_entries == 0
            || max_entries > MAX_CACHE_ENTRIES
        {
            return Err(CacheError::InvalidLimits {
                max_bytes,
                max_entries,
            });
        }
        Ok(Self {
            max_bytes,
            max_entries,
        })
    }

    pub const fn max_bytes(self) -> usize {
        self.max_bytes
    }

    pub const fn max_entries(self) -> usize {
        self.max_entries
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheError {
    InvalidExtent {
        width: u32,
        height: u32,
    },
    LayoutOverflow,
    InvalidLimits {
        max_bytes: usize,
        max_entries: usize,
    },
    DataLength {
        expected: usize,
        actual: usize,
    },
    FrameTooLarge {
        bytes: usize,
        limit: usize,
    },
    ScratchAllocation,
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidExtent { width, height } => write!(
                f,
                "Invalid frame extent {width}x{height}; axes must be 1..={MAX_FRAME_AXIS}",
            ),
            Self::LayoutOverflow => f.write_str("Tight frame layout size overflows"),
            Self::InvalidLimits { max_bytes, max_entries } => write!(
                f,
                "Invalid frame cache limits: {max_bytes} bytes/{max_entries} entries; caps are {MAX_CACHE_BYTES} bytes/{MAX_CACHE_ENTRIES} entries",
            ),
            Self::DataLength { expected, actual } => write!(
                f,
                "Frame layout needs {expected} bytes, got {actual}",
            ),
            Self::FrameTooLarge { bytes, limit } => write!(
                f,
                "Frame of {bytes} bytes exceeds the cache's {limit}-byte budget",
            ),
            Self::ScratchAllocation => f.write_str("Cannot allocate frame cache buffer"),
        }
    }
}

impl Error for CacheError {}

#[derive(Debug)]
pub enum InvalidateError<E> {
    ScratchAllocation,
    Predicate(E),
}

impl<E: fmt::Display> fmt::Display for InvalidateError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ScratchAllocation => f.write_str("Cannot allocate invalidation key snapshot"),
            Self::Predicate(error) => write!(f, "Frame cache invalidation rejected: {error}"),
        }
    }
}

impl<E: Error + 'static> Error for InvalidateError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ScratchAllocation => None,
            Self::Predicate(error) => Some(error),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Removal {
    pub entries: usize,
    pub bytes: usize,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct InsertReport {
    pub replaced: bool,
    pub evicted: Removal,
}

/// Gauges are exact. Lifecycle counters saturate at u64::MAX; rejected
/// inserts and unsuccessful invalidation transactions leave them unchanged.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CacheStats {
    pub resident_entries: usize,
    pub resident_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub insertions: u64,
    pub replacements: u64,
    pub evictions: u64,
    pub evicted_bytes: u64,
    pub invalidation_calls: u64,
    pub invalidated_entries: u64,
    pub invalidated_bytes: u64,
}

struct Entry {
    stamp: u64,
    frame: Box<[u8]>,
}

/// Deterministic least-recently-used cache. Entry count bounds index metadata;
/// the byte limit accounts for exactly the boxed frame payloads, excluding
/// tree overhead and caller buffers. Borrowed reads cannot pin evicted data.
pub struct FrameCache {
    limits: CacheLimits,
    entries: BTreeMap<FrameKey, Entry>,
    by_recency: BTreeSet<(u64, FrameKey)>,
    next_stamp: u64,
    resident_bytes: usize,
    counters: CacheStats,
}

impl FrameCache {
    pub fn new(limits: CacheLimits) -> Self {
        Self {
            limits,
            entries: BTreeMap::new(),
            by_recency: BTreeSet::new(),
            next_stamp: 0,
            resident_bytes: 0,
            counters: CacheStats::default(),
        }
    }

    pub const fn limits(&self) -> CacheLimits {
        self.limits
    }

    pub fn stats(&self) -> CacheStats {
        CacheStats {
            resident_entries: self.entries.len(),
            resident_bytes: self.resident_bytes,
            ..self.counters
        }
    }

    /// Does not update order or counters.
    pub fn peek(&self, key: &FrameKey) -> Option<&[u8]> {
        self.entries.get(key).map(|entry| entry.frame.as_ref())
    }

    /// Counts hits/misses; only a hit moves the entry to most-recent position.
    pub fn get(&mut self, key: &FrameKey) -> Option<&[u8]> {
        if !self.entries.contains_key(key) {
            self.counters.misses = self.counters.misses.saturating_add(1);
            return None;
        }
        self.counters.hits = self.counters.hits.saturating_add(1);
        let stamp = self.take_stamp();
        let entry = self.entries.get_mut(key).expect("known resident key");
        self.by_recency.remove(&(entry.stamp, *key));
        entry.stamp = stamp;
        self.by_recency.insert((stamp, *key));
        Some(&entry.frame)
    }

    /// Insert exact-layout bytes, replacing the same key or evicting oldest
    /// entries until both budgets fit. Rejected size/layouts are no-ops.
    pub fn insert(&mut self, key: FrameKey, frame: Box<[u8]>) -> Result<InsertReport, CacheError> {
        self.preflight(key, frame.len())?;
        let stamp = self.take_stamp();
        if let Some(entry) = self.entries.get_mut(&key) {
            self.by_recency.remove(&(entry.stamp, key));
            *entry = Entry { stamp, frame };
            self.by_recency.insert((stamp, key));
            self.counters.replacements = self.counters.replacements.saturating_add(1);
            return Ok(InsertReport {
                replaced: true,
                evicted: Removal::default(),
            });
        }

        let mut evicted = Removal::default();
        while self.entries.len() >= self.limits.max_entries
            || frame.len() > self.limits.max_bytes - self.resident_bytes
        {
            let &(_, oldest) = self
                .by_recency
                .first()
                .expect("cache budget requires a resident entry");
            evicted.entries += 1;
            evicted.bytes += self.remove_known(oldest);
        }
        self.counters.evictions = self
            .counters
            .evictions
            .saturating_add(evicted.entries as u64);
        self.counters.evicted_bytes = self
            .counters
            .evicted_bytes
            .saturating_add(evicted.bytes as u64);
        self.counters.insertions = self.counters.insertions.saturating_add(1);
        self.resident_bytes += frame.len();
        self.entries.insert(key, Entry { stamp, frame });
        self.by_recency.insert((stamp, key));
        Ok(InsertReport {
            replaced: false,
            evicted,
        })
    }

    /// Reject bad/oversize input before allocating owned storage.
    pub fn insert_copy(&mut self, key: FrameKey, bytes: &[u8]) -> Result<InsertReport, CacheError> {
        self.preflight(key, bytes.len())?;
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(bytes.len())
            .map_err(|_| CacheError::ScratchAllocation)?;
        owned.extend_from_slice(bytes);
        self.insert(key, owned.into_boxed_slice())
    }

    /// Two-phase invalidation. Evaluate the fallible predicate in key order
    /// without touching age/contents/counters. On success remove all selected
    /// keys; an error leaves the cache unchanged. Keep explicitly valid
    /// generations in the caller's source/key registry, not in this cache.
    pub fn try_invalidate_where<E>(
        &mut self,
        mut predicate: impl FnMut(&FrameKey) -> Result<bool, E>,
    ) -> Result<Removal, InvalidateError<E>> {
        let mut victims = Vec::new();
        victims
            .try_reserve_exact(self.entries.len())
            .map_err(|_| InvalidateError::ScratchAllocation)?;
        for key in self.entries.keys() {
            if predicate(key).map_err(InvalidateError::Predicate)? {
                victims.push(*key);
            }
        }
        let mut removed = Removal::default();
        for key in victims {
            removed.entries += 1;
            removed.bytes += self.remove_known(key);
        }
        self.counters.invalidation_calls = self.counters.invalidation_calls.saturating_add(1);
        self.counters.invalidated_entries = self
            .counters
            .invalidated_entries
            .saturating_add(removed.entries as u64);
        self.counters.invalidated_bytes = self
            .counters
            .invalidated_bytes
            .saturating_add(removed.bytes as u64);
        Ok(removed)
    }

    pub fn invalidate_source(&mut self, source: SourceIdentity) -> Result<Removal, CacheError> {
        self.invalidate(|key| key.source == source)
    }

    pub fn invalidate_other_revisions(
        &mut self,
        source: SourceIdentity,
        keep: ContentRevision,
    ) -> Result<Removal, CacheError> {
        self.invalidate(|key| key.source == source && key.content_revision != keep)
    }

    fn invalidate(
        &mut self,
        mut predicate: impl FnMut(&FrameKey) -> bool,
    ) -> Result<Removal, CacheError> {
        self.try_invalidate_where(|key| Ok::<_, Infallible>(predicate(key)))
            .map_err(|error| match error {
                InvalidateError::ScratchAllocation => CacheError::ScratchAllocation,
                InvalidateError::Predicate(never) => match never {},
            })
    }

    fn preflight(&self, key: FrameKey, bytes: usize) -> Result<(), CacheError> {
        let expected = key.layout.byte_len();
        if bytes != expected {
            return Err(CacheError::DataLength {
                expected,
                actual: bytes,
            });
        }
        if bytes > self.limits.max_bytes {
            return Err(CacheError::FrameTooLarge {
                bytes,
                limit: self.limits.max_bytes,
            });
        }
        Ok(())
    }

    fn remove_known(&mut self, key: FrameKey) -> usize {
        let entry = self.entries.remove(&key).expect("known resident key");
        self.by_recency.remove(&(entry.stamp, key));
        let bytes = entry.frame.len();
        self.resident_bytes -= bytes;
        bytes
    }

    fn take_stamp(&mut self) -> u64 {
        if self.next_stamp == u64::MAX {
            // Preserve relative order across a hypothetical counter wrap.
            for (stamp, (_, key)) in std::mem::take(&mut self.by_recency).into_iter().enumerate() {
                let stamp = stamp as u64;
                self.entries
                    .get_mut(&key)
                    .expect("known resident key")
                    .stamp = stamp;
                self.by_recency.insert((stamp, key));
            }
            self.next_stamp = self.entries.len() as u64;
        }
        let stamp = self.next_stamp;
        self.next_stamp += 1;
        stamp
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(value: u128) -> SourceIdentity {
        SourceIdentity::new(NonZeroU128::new(value).unwrap())
    }

    fn key(frame: u64, layout: FrameLayout) -> FrameKey {
        FrameKey {
            source: source(1),
            content_revision: ContentRevision::new(7),
            source_frame: SourceFrameIndex::new(frame),
            layout,
            algorithm: AlgorithmRevision::new(2, 1, 0),
            domain: RenderDomain::Full,
        }
    }

    fn put(cache: &mut FrameCache, key: FrameKey, marker: u8) -> InsertReport {
        cache
            .insert(key, vec![marker; key.layout.byte_len()].into_boxed_slice())
            .unwrap()
    }

    #[test]
    fn exact_tight_layout_extents_and_odd_chroma_planes() {
        let rgb = FrameLayout::new(5, 3, FrameFormat::Rgb24).unwrap();
        assert_eq!(rgb.byte_len(), 45);
        assert_eq!(
            rgb.plane(0),
            Some(PlaneLayout {
                offset_bytes: 0,
                row_bytes: 15,
                rows: 3
            })
        );
        assert_eq!(rgb.plane(1), None);

        let rgba = FrameLayout::new(5, 3, FrameFormat::Rgba8).unwrap();
        assert_eq!(rgba.byte_len(), 60);
        let yuv444 = FrameLayout::new(5, 3, FrameFormat::Yuv444p8Limited).unwrap();
        assert_eq!(yuv444.byte_len(), rgb.byte_len());
        assert_ne!(yuv444, rgb);
        assert_eq!(yuv444.plane(2).unwrap().offset_bytes, 30);

        let yuv420 = FrameLayout::new(5, 3, FrameFormat::Yuv420p8Limited).unwrap();
        assert_eq!(yuv420.byte_len(), 27);
        let v = yuv420.plane(2).unwrap();
        assert_eq!(
            v,
            PlaneLayout {
                offset_bytes: 21,
                row_bytes: 3,
                rows: 2
            }
        );
        assert_eq!(v.offset_bytes + v.row_bytes * v.rows, yuv420.byte_len());

        assert!(FrameLayout::new(0, 3, FrameFormat::Rgb24).is_err());
        assert!(FrameLayout::new(u32::MAX, u32::MAX, FrameFormat::Rgba8).is_err());
        assert_eq!(
            FrameLayout::new(8192, 8192, FrameFormat::Rgba8)
                .unwrap()
                .byte_len(),
            268_435_456
        );
    }

    #[test]
    fn cache_does_not_alias_any_version_or_render_dimension() {
        let layout = FrameLayout::new(3, 5, FrameFormat::Rgb24).unwrap();
        let base = key(3, layout);
        let mut cache = FrameCache::new(CacheLimits::new(1024, 16).unwrap());
        put(&mut cache, base, 11);
        let stale = [
            FrameKey {
                source: source(2),
                ..base
            },
            FrameKey {
                content_revision: ContentRevision::new(8),
                ..base
            },
            FrameKey {
                source_frame: SourceFrameIndex::new(4),
                ..base
            },
            FrameKey {
                algorithm: AlgorithmRevision::new(3, 1, 0),
                ..base
            },
            FrameKey {
                algorithm: AlgorithmRevision::new(2, 2, 0),
                ..base
            },
            FrameKey {
                algorithm: AlgorithmRevision::new(2, 1, 1),
                ..base
            },
            FrameKey {
                domain: RenderDomain::Draft { profile: 1 },
                ..base
            },
            FrameKey {
                layout: FrameLayout::new(5, 3, FrameFormat::Rgb24).unwrap(),
                ..base
            },
            FrameKey {
                layout: FrameLayout::new(3, 5, FrameFormat::Yuv444p8Limited).unwrap(),
                ..base
            },
        ];
        for other in stale {
            assert_eq!(other.layout.byte_len(), layout.byte_len());
            assert!(cache.get(&other).is_none());
        }
        put(&mut cache, stale[6], 12);
        let second_preview = FrameKey {
            domain: RenderDomain::Draft { profile: 2 },
            ..base
        };
        assert!(cache.get(&second_preview).is_none());
        assert_eq!(cache.get(&stale[6]).unwrap()[0], 12);
        assert_eq!(cache.get(&base).unwrap()[0], 11);
        assert_eq!((cache.stats().hits, cache.stats().misses), (2, 10));
    }

    #[test]
    fn deterministic_lru_uses_bytes_and_entries_and_replacement_touches_age() {
        let small = FrameLayout::new(2, 1, FrameFormat::Rgb24).unwrap();
        let large = FrameLayout::new(3, 1, FrameFormat::Rgba8).unwrap();
        let (a, b, c, d) = (key(0, small), key(1, small), key(2, small), key(3, large));
        let mut cache = FrameCache::new(CacheLimits::new(18, 2).unwrap());

        put(&mut cache, a, 1);
        put(&mut cache, b, 2);
        assert_eq!(cache.peek(&a).unwrap()[0], 1); // does not change order
        assert_eq!(
            put(&mut cache, c, 3).evicted,
            Removal {
                entries: 1,
                bytes: 6
            }
        );
        assert!(cache.peek(&a).is_none());
        assert!(put(&mut cache, b, 9).replaced);
        assert_eq!(cache.peek(&b).unwrap()[0], 9);
        assert_eq!(
            put(&mut cache, d, 4).evicted,
            Removal {
                entries: 1,
                bytes: 6
            }
        );
        assert!(cache.peek(&c).is_none());
        assert_eq!(cache.stats().resident_bytes, 18);

        assert_eq!(cache.get(&d).unwrap()[0], 4);
        let e = key(9, large);
        assert_eq!(
            put(&mut cache, e, 8).evicted,
            Removal {
                entries: 2,
                bytes: 18
            }
        );
        let stats = cache.stats();
        assert_eq!((stats.resident_entries, stats.resident_bytes), (1, 12));
        assert_eq!(
            (
                stats.insertions,
                stats.replacements,
                stats.evictions,
                stats.evicted_bytes
            ),
            (5, 1, 4, 30)
        );
    }

    #[test]
    fn invalid_budgets_and_bad_inserts_are_failure_atomic() {
        assert!(CacheLimits::new(0, 1).is_err());
        assert!(CacheLimits::new(1, 0).is_err());
        assert!(CacheLimits::new(MAX_CACHE_BYTES + 1, 1).is_err());
        assert!(CacheLimits::new(1, MAX_CACHE_ENTRIES + 1).is_err());

        let small = FrameLayout::new(1, 1, FrameFormat::Rgba8).unwrap();
        let big = FrameLayout::new(3, 1, FrameFormat::Rgba8).unwrap();
        let a = key(0, small);
        let b = key(1, small);
        let mut cache = FrameCache::new(CacheLimits::new(8, 2).unwrap());
        put(&mut cache, a, 1);
        put(&mut cache, b, 2);
        let stats = cache.stats();
        assert_eq!(
            cache.insert_copy(key(2, big), &[0; 12]),
            Err(CacheError::FrameTooLarge {
                bytes: 12,
                limit: 8
            })
        );
        assert_eq!(
            cache.insert(a, vec![0; 3].into_boxed_slice()),
            Err(CacheError::DataLength {
                expected: 4,
                actual: 3
            })
        );
        assert_eq!(cache.stats(), stats);
        assert_eq!(cache.peek(&a).unwrap()[0], 1);
        assert_eq!(cache.peek(&b).unwrap()[0], 2);
        put(&mut cache, key(3, small), 3);
        assert!(
            cache.peek(&a).is_none(),
            "failed insert must not touch the age"
        );
    }

    #[test]
    fn fallible_invalidation_has_no_partial_removals_or_stats() {
        let layout = FrameLayout::new(1, 1, FrameFormat::Rgb24).unwrap();
        let a = key(0, layout);
        let b = key(1, layout);
        let fresh = FrameKey {
            content_revision: ContentRevision::new(8),
            ..a
        };
        let other = FrameKey {
            source: source(4),
            ..a
        };
        let mut cache = FrameCache::new(CacheLimits::new(64, 8).unwrap());
        for (marker, item) in [a, b, fresh, other].into_iter().enumerate() {
            put(&mut cache, item, marker as u8);
        }
        let before = cache.stats();
        let mut visited = Vec::new();
        let failed = cache.try_invalidate_where(|key| {
            visited.push(*key);
            if *key == b {
                Err("invalid generation update")
            } else {
                Ok(true)
            }
        });
        assert!(matches!(
            failed,
            Err(InvalidateError::Predicate("invalid generation update"))
        ));
        assert_eq!(visited, [a, b]);
        assert_eq!(cache.stats(), before);
        for item in [a, b, fresh, other] {
            assert!(cache.peek(&item).is_some());
        }
        assert_eq!(
            cache
                .invalidate_other_revisions(source(1), ContentRevision::new(8))
                .unwrap(),
            Removal {
                entries: 2,
                bytes: 6
            }
        );
        assert!(cache.peek(&a).is_none() && cache.peek(&b).is_none());
        assert!(cache.peek(&fresh).is_some() && cache.peek(&other).is_some());
        assert_eq!(
            cache.invalidate_source(source(1)).unwrap(),
            Removal {
                entries: 1,
                bytes: 3
            }
        );
        assert!(cache.peek(&fresh).is_none() && cache.peek(&other).is_some());
        assert_eq!(
            (
                cache.stats().invalidation_calls,
                cache.stats().invalidated_bytes
            ),
            (2, 9)
        );
        assert_eq!(cache.stats().evictions, 0);
    }

    #[test]
    fn relative_order_survives_counter_wrap() {
        let layout = FrameLayout::new(1, 1, FrameFormat::Rgb24).unwrap();
        let (a, b, c) = (key(0, layout), key(1, layout), key(2, layout));
        let mut cache = FrameCache::new(CacheLimits::new(12, 2).unwrap());
        put(&mut cache, a, 1);
        put(&mut cache, b, 2);
        cache.next_stamp = u64::MAX;
        assert_eq!(cache.get(&a).unwrap()[0], 1);
        put(&mut cache, c, 3);
        assert!(cache.peek(&a).is_some() && cache.peek(&b).is_none() && cache.peek(&c).is_some());
    }
}
