//! Per-container block sequence (V19-06): the height index and bounded
//! retained-lines set behind `Container`'s [`TranscriptDocument`] impl.
//!
//! The state lives in a `RefCell` inside the container and is only touched by
//! the transcript contract — `Container::render` keeps its frozen full-render
//! behavior and never reads it. See `transcript.rs` for the identity protocol
//! and the consumer contract.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use crate::transcript::{
    MAX_RETAINED_CHILDREN, MAX_RETAINED_LINES, TranscriptStats, TranscriptSync, clamp_window,
    prompt_offsets,
};
use crate::tui::{Children, Component, DirtyCursor, revision_clock};

/// One direct child of the container as seen by the height index.
pub(crate) enum Slot {
    /// A block that renders itself (`render`), cached by identity/revision
    /// when trusted.
    Opaque(OpaqueSlot),
    /// A nested transcript document (a wrapper of another container).
    Nested(NestedSlot),
}

pub(crate) struct OpaqueSlot {
    identity: Option<u64>,
    revision: Option<u64>,
    /// Whether `height` is known at the state's current width.
    measured: bool,
    height: usize,
    /// Row offsets of the OSC 133 prompt-start lines inside the block.
    prompt_offsets: Arc<[u32]>,
    /// Lines of an untrusted block as rendered by the latest sync (valid for
    /// that frame only). Trusted blocks keep their lines in the retained set.
    lines: Option<Arc<[String]>>,
    /// Whether the child announces its revision bumps (V110-07,
    /// `Component::cache_revision_marks_dirty`): a registered child is
    /// examined only when its id was marked since the last sync; any other
    /// child is examined on every sync.
    registered: bool,
}

impl OpaqueSlot {
    fn unknown(identity: Option<u64>) -> Self {
        OpaqueSlot {
            identity,
            revision: None,
            measured: false,
            height: 0,
            prompt_offsets: Arc::from(Vec::new()),
            lines: None,
            registered: false,
        }
    }
}

pub(crate) struct NestedSlot {
    stamp: u64,
    height: usize,
    flat_count: usize,
    prompt_rows: Arc<[usize]>,
}

impl NestedSlot {
    fn unknown() -> Self {
        NestedSlot {
            stamp: 0,
            height: 0,
            flat_count: 0,
            prompt_rows: Arc::from(Vec::new()),
        }
    }
}

struct RetainedLines {
    revision: u64,
    lines: Arc<[String]>,
    /// Last touch (any access) on the state clock.
    touch: u64,
    /// Last touch through a row-range access (the working set), if any.
    window_touch: Option<u64>,
}

/// Bounded set of trusted block lines kept across frames.
#[derive(Default)]
struct RetainedSet {
    entries: HashMap<u64, RetainedLines>,
    lines: usize,
}

impl RetainedSet {
    fn insert(
        &mut self,
        identity: u64,
        revision: u64,
        lines: Arc<[String]>,
        touch: u64,
        window: bool,
    ) {
        let previous_window_touch = self
            .entries
            .get(&identity)
            .and_then(|entry| entry.window_touch);
        if let Some(previous) = self.entries.insert(
            identity,
            RetainedLines {
                revision,
                lines,
                touch,
                // A re-measured working-set block keeps its window touch:
                // eviction must not pick it before the next row access.
                window_touch: if window {
                    Some(touch)
                } else {
                    previous_window_touch
                },
            },
        ) {
            self.lines = self.lines.saturating_sub(previous.lines.len());
        }
        if let Some(current) = self.entries.get(&identity) {
            self.lines += current.lines.len();
        }
    }

    fn touch_window(&mut self, identity: u64, revision: u64, touch: u64) -> Option<Arc<[String]>> {
        let entry = self.entries.get_mut(&identity)?;
        if entry.revision != revision {
            return None;
        }
        entry.touch = touch;
        entry.window_touch = Some(touch);
        Some(entry.lines.clone())
    }

    /// Evicts least-recently-used entries until both capacities hold. Entries
    /// window-touched since `protect_clock` (the previous working set) are
    /// never evicted; the working set itself may therefore exceed the caps,
    /// which only bound what is retained beyond it.
    fn evict(&mut self, protect_clock: u64, stats: &mut TranscriptStats) {
        if self.entries.len() <= MAX_RETAINED_CHILDREN && self.lines <= MAX_RETAINED_LINES {
            return;
        }
        let mut candidates: Vec<(u64, u64, u64, usize)> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.window_touch.is_none_or(|touch| touch < protect_clock))
            .map(|(identity, entry)| {
                (
                    entry.window_touch.unwrap_or(0),
                    entry.touch,
                    *identity,
                    entry.lines.len(),
                )
            })
            .collect();
        candidates.sort_unstable();
        for (_, _, identity, len) in candidates {
            if self.entries.len() <= MAX_RETAINED_CHILDREN && self.lines <= MAX_RETAINED_LINES {
                break;
            }
            if self.entries.remove(&identity).is_some() {
                self.lines = self.lines.saturating_sub(len);
                stats.evictions += 1;
            }
        }
    }
}

/// Identity of one corpus segment: a segment is reused while its key is
/// unchanged, so a rebuild only re-fetches the children that changed.
enum SegmentKey {
    Opaque {
        identity: Option<u64>,
        revision: Option<u64>,
        /// Untrusted lines are re-rendered by every sync, so their segments
        /// are keyed by the frame of the render (0 for trusted blocks).
        frame: u64,
    },
    Nested {
        stamp: u64,
    },
}

struct Segment {
    key: SegmentKey,
    lines: Arc<[String]>,
}

/// The lazily built full-text corpus of a container (search).
struct Corpus {
    width: usize,
    stamp: u64,
    lines: Arc<[String]>,
    segments: Vec<Segment>,
    /// Frame in which the corpus was last served.
    last_used_frame: u64,
}

/// Height index of one container's children.
#[derive(Default)]
pub(crate) struct SequenceState {
    width: usize,
    synced: bool,
    slots: Vec<Slot>,
    /// `starts[i]` is the first content row of direct child `i`;
    /// `starts[len]` is the total height.
    starts: Vec<usize>,
    total_height: usize,
    flat_count: usize,
    stamp: u64,
    frame: u64,
    /// Monotonic access clock for the retained set.
    clock: u64,
    /// Clock value when the previous frame's sync started.
    frame_start_clock: u64,
    retained: RetainedSet,
    corpus: Option<Corpus>,
    stats: TranscriptStats,
    /// Structural generation of `children` at the last sync (V110-07):
    /// a same-count replacement or reorder moves it even when the count
    /// does not change.
    generation: u64,
    /// Revision clock at the end of the last sync that examined the
    /// children (V110-07): an unchanged clock means no registered child
    /// anywhere bumped its revision.
    seen_clock: u64,
    /// Position in the dirty log (V110-07).
    dirty_cursor: DirtyCursor,
    /// Trusted child id → slot index, rebuilt on a structural change.
    index_by_id: HashMap<u64, usize>,
    /// Child heights of the last sync as a shared slice, rebuilt only when
    /// a height or the structure changed (`Container::sync` hands it to the
    /// mouse layout every frame).
    heights: Arc<[usize]>,
    /// Direct children examined on every sync at the last sync: untrusted
    /// blocks (they render every frame) plus trusted blocks that do not
    /// announce their revision bumps. The frame-skipping fast path applies
    /// only while this is zero for the document and for every nested
    /// document.
    per_frame_blocks: usize,
    /// Direct trusted children at the last sync (counted as validated on a
    /// frame that skipped the traversal).
    trusted_direct: usize,
}

impl SequenceState {
    /// Drops every cached line and height (theme invalidation).
    pub(crate) fn reset(&mut self) {
        self.slots.clear();
        self.starts.clear();
        self.total_height = 0;
        self.flat_count = 0;
        self.synced = false;
        self.retained = RetainedSet::default();
        self.corpus = None;
        self.index_by_id.clear();
        self.heights = Arc::from(Vec::new());
        self.stamp = self.stamp.wrapping_add(1);
    }

    fn tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    /// The direct child whose row span contains `row`. Zero-height children
    /// are skipped towards the next non-empty one, like the concatenation
    /// they do not contribute rows to.
    fn child_at_row(&self, row: usize) -> usize {
        let index = self.starts.partition_point(|start| *start <= row);
        index
            .saturating_sub(1)
            .min(self.slots.len().saturating_sub(1))
    }

    fn flat_base(&self, child: usize) -> usize {
        self.slots[..child]
            .iter()
            .map(|slot| match slot {
                Slot::Opaque(_) => 1,
                Slot::Nested(nested) => nested.flat_count,
            })
            .sum()
    }

    /// Whether the slot vector still describes `children` one-to-one. The
    /// application mounts the chat container behind an `Arc<Mutex<..>>` and
    /// restructures it from the session thread (a `/clear`, a theme rebuild,
    /// an append) while the driver thread sits between a frame's `sync` and
    /// a later read (the layout's `rows`, the residual image crop, a
    /// selection copy) — so a read can meet a `children` vector that no
    /// longer matches `slots`/`starts`. The `&self` readers then answer
    /// "unmeasured" until the next sync; the row readers re-measure first
    /// ([`Self::resync_if_restructured`]).
    fn aligned(&self, children: &Children) -> bool {
        self.slots.len() == children.len() && self.generation == children.generation()
    }

    /// Brings the height index back in step with `children` after a
    /// restructure that landed since the last sync, so a row reader never
    /// indexes `children` with a position from the stale slot vector. This
    /// is the next frame's `sync` moved ahead of the read: trusted blocks
    /// keep their heights through the identity carry-over, so only the
    /// blocks that actually changed render.
    fn resync_if_restructured(&mut self, children: &Children, width: usize) {
        if !self.aligned(children) {
            self.sync(children, width);
        }
    }

    /// Rebuilds the slot vector after a structural change, carrying trusted
    /// opaque slots over by identity (a shifted block keeps its height and
    /// retained lines; a replaced block starts unknown). Asks each child
    /// once whether it announces its revision bumps (V110-07).
    fn realign(&mut self, children: &Children) {
        let mut previous: HashMap<u64, OpaqueSlot> = HashMap::with_capacity(self.slots.len());
        for slot in self.slots.drain(..) {
            if let Slot::Opaque(opaque) = slot
                && let Some(identity) = opaque.identity
            {
                previous.insert(identity, opaque);
            }
        }
        self.index_by_id.clear();
        self.slots = children
            .iter()
            .enumerate()
            .map(|(index, child)| {
                if child.as_transcript_document().is_some() {
                    Slot::Nested(NestedSlot::unknown())
                } else {
                    let identity = child.cache_instance_id();
                    let slot = match identity.and_then(|identity| previous.remove(&identity)) {
                        Some(mut opaque) => {
                            opaque.registered = child.cache_revision_marks_dirty();
                            opaque
                        }
                        None => {
                            let mut opaque = OpaqueSlot::unknown(identity);
                            opaque.registered = child.cache_revision_marks_dirty();
                            opaque
                        }
                    };
                    if let Some(identity) = identity {
                        self.index_by_id.insert(identity, index);
                    }
                    Slot::Opaque(slot)
                }
            })
            .collect();
        self.corpus = None;
        self.generation = children.generation();
    }

    fn record_opaque(
        &mut self,
        index: usize,
        identity: Option<u64>,
        revision: Option<u64>,
        lines: Arc<[String]>,
        window: bool,
    ) {
        let Slot::Opaque(slot) = &mut self.slots[index] else {
            return;
        };
        slot.identity = identity;
        slot.revision = revision;
        slot.measured = true;
        slot.height = lines.len();
        slot.prompt_offsets = prompt_offsets(&lines).into();
        slot.lines = None;
        match (identity, revision) {
            (Some(identity), Some(revision)) => {
                let touch = self.tick();
                self.retained
                    .insert(identity, revision, lines, touch, window);
            }
            _ => slot.lines = Some(lines),
        }
    }

    /// Measures every block whose identity or revision changed at `width`
    /// (and every untrusted block), then refreshes the row index.
    ///
    /// V110-07 R4.3.1: the per-frame traversal is replaced by dirty marks.
    /// A structural change (`Children::generation`) realigns and examines
    /// every child; otherwise a registered child (one that announces its
    /// revision bumps, see [`Component::cache_revision_marks_dirty`]) is
    /// examined only when its id was marked since the last sync, a nested
    /// document is synced through its own index, and any other child is
    /// examined as before. When the revision clock did not move since the
    /// last sync, the structure is the same and the document (with its
    /// nested documents) holds no untrusted block, no child is examined at
    /// all — a scroll frame touches nothing. Every sync that leaves the fast
    /// path recomputes `starts`; the shared `heights` slice is rebuilt when
    /// a height or the structure changed, and a structural change moves the
    /// content stamp too (a reordered document is new content for the
    /// full-text corpus).
    pub(crate) fn sync(&mut self, children: &Children, width: usize) -> TranscriptSync {
        self.frame = self.frame.wrapping_add(1);
        if !self.synced || self.width != width {
            self.reset();
            self.width = width;
            self.synced = true;
        }
        self.stats.syncs += 1;
        self.retained.evict(self.frame_start_clock, &mut self.stats);
        self.frame_start_clock = self.clock;
        if self
            .corpus
            .as_ref()
            .is_some_and(|corpus| corpus.last_used_frame.wrapping_add(2) < self.frame)
        {
            // No consumer asked for the corpus in the previous two syncs
            // (search closed): release the full-text copy. Two syncs, not
            // one: a search reveal renders two layouts in the same frame,
            // and the corpus must survive that second sync.
            self.corpus = None;
        }
        let clock = revision_clock();
        let structure_changed = self.generation != children.generation();
        let log_epoch = crate::tui::current_dirty_cursor().epoch;
        if !structure_changed
            && self.slots.len() == children.len()
            && clock == self.seen_clock
            && self.per_frame_blocks == 0
            && self.dirty_cursor.epoch == log_epoch
        {
            // Nothing registered changed anywhere since the last sync (a
            // structural change anywhere moves the clock too), the log was
            // not compacted since then, the structure is the same and no
            // block renders per frame: the index (and every nested index,
            // which applies the same rule) is current.
            self.stats.trusted_hits += self.trusted_direct as u64;
            crate::benchmark::note_sync_traversals(0);
            return TranscriptSync {
                stamp: self.stamp,
                height: self.total_height,
            };
        }
        let mut dirty: Option<HashMap<u64, ()>> = None;
        if !structure_changed {
            match crate::tui::dirty_ids_since(self.dirty_cursor) {
                Some((cursor, ids)) => {
                    self.dirty_cursor = cursor;
                    dirty = Some(
                        ids.into_iter()
                            .filter(|id| self.index_by_id.contains_key(id))
                            .map(|id| (id, ()))
                            .collect(),
                    );
                }
                None => {
                    // The log was compacted: every registered child is
                    // re-verified this once, and the cursor restarts at the
                    // log's end.
                    self.dirty_cursor = crate::tui::current_dirty_cursor();
                }
            }
        }
        let realigned = structure_changed || self.slots.len() != children.len();
        if realigned {
            self.realign(children);
            dirty = None;
            self.dirty_cursor = crate::tui::current_dirty_cursor();
        }
        self.seen_clock = clock;

        let mut starts = Vec::with_capacity(children.len() + 1);
        let mut total = 0usize;
        let mut flat_count = 0usize;
        let mut changed = false;
        let (mut trusted_blocks, mut fallback_blocks) = (0usize, 0usize);
        let (mut unregistered, mut per_frame) = (0usize, 0usize);
        let mut traversals = 0usize;
        for (index, child) in children.iter().enumerate() {
            starts.push(total);
            if let Some(document) = child.as_transcript_document() {
                traversals += 1;
                let nested = document.sync(width);
                let nested_count = document.child_count();
                let prompt_rows: Arc<[usize]> = document.prompt_rows().into();
                if !matches!(self.slots[index], Slot::Nested(_)) {
                    self.slots[index] = Slot::Nested(NestedSlot::unknown());
                }
                let Slot::Nested(slot) = &mut self.slots[index] else {
                    continue;
                };
                if slot.stamp != nested.stamp || slot.height != nested.height {
                    changed = true;
                }
                slot.stamp = nested.stamp;
                slot.height = nested.height;
                slot.flat_count = nested_count;
                slot.prompt_rows = prompt_rows;
                total += nested.height;
                flat_count += nested_count;
                continue;
            }
            // Whether this child has to be examined: a structural change or
            // a compacted log examines everything; a registered child only
            // when marked; anything else on every sync (as before V110-07).
            let examine = match (&self.slots[index], &dirty) {
                (Slot::Opaque(slot), Some(dirty)) => {
                    !slot.registered
                        || slot
                            .identity
                            .is_some_and(|identity| dirty.contains_key(&identity))
                }
                _ => true,
            };
            let Slot::Opaque(slot) = &self.slots[index] else {
                continue;
            };
            if !examine {
                self.stats.trusted_hits += 1;
                trusted_blocks += 1;
                total += slot.height;
                flat_count += 1;
                continue;
            }
            let slot_identity = slot.identity;
            let slot_revision = slot.revision;
            let slot_measured = slot.measured;
            if let Slot::Opaque(slot) = &self.slots[index]
                && !slot.registered
            {
                per_frame += 1;
            }
            traversals += 1;
            let identity = child.cache_instance_id();
            let revision = child.cache_revision();
            let trusted = identity.is_some() && revision.is_some();
            if trusted {
                trusted_blocks += 1;
                if !matches!(&self.slots[index], Slot::Opaque(slot) if slot.registered) {
                    unregistered += 1;
                }
            } else {
                fallback_blocks += 1;
            }
            if !matches!(self.slots[index], Slot::Opaque(_)) {
                self.slots[index] = Slot::Opaque(OpaqueSlot::unknown(identity));
            }
            let unchanged =
                trusted && slot_identity == identity && slot_revision == revision && slot_measured;
            if unchanged {
                self.stats.trusted_hits += 1;
            } else {
                // A shifted block (structural change) may still have its
                // lines retained: reuse them instead of rendering.
                let retained = match (identity, revision) {
                    (Some(identity), Some(revision)) => self
                        .retained
                        .entries
                        .get(&identity)
                        .filter(|entry| entry.revision == revision)
                        .map(|entry| entry.lines.clone()),
                    _ => None,
                };
                match retained {
                    Some(lines) => {
                        self.stats.trusted_hits += 1;
                        self.record_opaque(index, identity, revision, lines, false);
                    }
                    None => {
                        let lines: Arc<[String]> = child.render(width).into();
                        if trusted {
                            self.stats.trusted_renders += 1;
                        } else {
                            self.stats.fallback_renders += 1;
                        }
                        self.record_opaque(index, identity, revision, lines, false);
                    }
                }
                changed = true;
            }
            let Slot::Opaque(slot) = &self.slots[index] else {
                continue;
            };
            total += slot.height;
            flat_count += 1;
        }
        starts.push(total);
        self.starts = starts;
        self.total_height = total;
        self.flat_count = flat_count;
        if changed || realigned {
            // A structural change re-measures the list even when every
            // carried-over slot kept its height: the shared heights slice
            // must follow the new order and length (review round 1, P2-1),
            // and the content stamp moves as well so a materialized corpus
            // is never reused in the old order (review round 2, O-d).
            self.stamp = self.stamp.wrapping_add(1);
            self.heights = Arc::from(self.child_heights());
        }
        self.stats.blocks = flat_count;
        self.stats.trusted_blocks = trusted_blocks;
        self.stats.fallback_blocks = fallback_blocks;
        self.stats.unregistered_blocks = unregistered;
        // Blocks examined on every sync anywhere below (direct, or inside
        // nested documents, whose `stats` aggregate their own nested
        // documents): the frame-skipping fast path applies only while there
        // are none.
        let mut per_frame_total = per_frame;
        for (index, child) in children.iter().enumerate() {
            if matches!(self.slots.get(index), Some(Slot::Nested(_)))
                && let Some(document) = child.as_transcript_document()
            {
                let nested = document.stats();
                per_frame_total += nested.fallback_blocks + nested.unregistered_blocks;
            }
        }
        self.per_frame_blocks = per_frame_total;
        self.trusted_direct = trusted_blocks;
        crate::benchmark::note_sync_traversals(traversals);
        TranscriptSync {
            stamp: self.stamp,
            height: total,
        }
    }

    pub(crate) fn total_height(&self) -> usize {
        self.total_height
    }

    #[cfg(test)]
    fn dirty_epoch(&self) -> u64 {
        self.dirty_cursor.epoch
    }

    /// The synced child heights as a shared slice (V110-07): the same
    /// allocation until a height or the structure changes, so a frame that
    /// examined nothing does not rebuild the container's mouse layout.
    pub(crate) fn child_heights_shared(&self) -> Arc<[usize]> {
        Arc::clone(&self.heights)
    }

    /// Height of each direct child at the synced width (the container's
    /// `mouseLayout` heights, as `render` would record them).
    pub(crate) fn child_heights(&self) -> Vec<usize> {
        self.slots
            .iter()
            .enumerate()
            .map(|(child, _)| self.starts[child + 1] - self.starts[child])
            .collect()
    }

    pub(crate) fn child_count(&self) -> usize {
        self.flat_count
    }

    /// Resolves a flattened block index to `(direct child, local index)`.
    fn resolve(&self, index: usize) -> Option<(usize, usize)> {
        let mut remaining = index;
        for (child, slot) in self.slots.iter().enumerate() {
            let count = match slot {
                Slot::Opaque(_) => 1,
                Slot::Nested(nested) => nested.flat_count,
            };
            if remaining < count {
                return Some((child, remaining));
            }
            remaining -= count;
        }
        None
    }

    pub(crate) fn revision_at(&self, children: &Children, index: usize) -> Option<u64> {
        if !self.aligned(children) {
            return None;
        }
        let (child, local) = self.resolve(index)?;
        match &self.slots[child] {
            Slot::Opaque(slot) => slot.revision,
            Slot::Nested(nested) => {
                let document = children[child].as_transcript_document()?;
                document.revision_at(local)?;
                Some(nested.stamp)
            }
        }
    }

    pub(crate) fn height_at(&self, children: &Children, index: usize) -> Option<usize> {
        if !self.aligned(children) {
            return None;
        }
        let (child, local) = self.resolve(index)?;
        match &self.slots[child] {
            Slot::Opaque(slot) => slot.measured.then_some(slot.height),
            Slot::Nested(_) => children[child]
                .as_transcript_document()
                .and_then(|document| document.height_at(local)),
        }
    }

    pub(crate) fn block_row(&self, children: &Children, index: usize) -> usize {
        // An unmeasured read resolves to the content end (the out-of-range
        // convention): a consumer that turns block rows into a `rows` window
        // asks for no rows rather than rows of a displaced block.
        if !self.aligned(children) {
            return self.total_height;
        }
        match self.resolve(index) {
            Some((child, local)) => {
                self.starts[child]
                    + match &self.slots[child] {
                        Slot::Opaque(_) => 0,
                        Slot::Nested(_) => children[child]
                            .as_transcript_document()
                            .map_or(0, |document| document.block_row(local)),
                    }
            }
            None => self.total_height,
        }
    }

    pub(crate) fn visible_range(
        &self,
        children: &Children,
        scroll_top: usize,
        viewport: usize,
        overscan: usize,
    ) -> Range<usize> {
        let window = clamp_window(scroll_top, viewport, overscan, self.total_height);
        if window.is_empty() || !self.aligned(children) {
            return 0..0;
        }
        let first_child = self.child_at_row(window.start);
        let last_child = self.child_at_row(window.end - 1);
        let local_range = |child: usize, from: usize, to: usize| -> Range<usize> {
            let start = self.starts[child];
            match &self.slots[child] {
                Slot::Opaque(_) => 0..1,
                Slot::Nested(_) => children[child]
                    .as_transcript_document()
                    .map(|document| document.visible_range(from - start, to - from, 0))
                    .unwrap_or(0..0),
            }
        };
        let first = self.flat_base(first_child)
            + local_range(first_child, window.start, self.starts[first_child + 1]).start;
        let last_local = local_range(last_child, self.starts[last_child], window.end);
        let last = self.flat_base(last_child) + last_local.end.saturating_sub(1);
        first..(last + 1).max(first)
    }

    pub(crate) fn prompt_rows(&self, children: &Children) -> Vec<usize> {
        let mut rows = Vec::new();
        if !self.aligned(children) {
            return rows;
        }
        for (child, slot) in self.slots.iter().enumerate() {
            let start = self.starts[child];
            match slot {
                Slot::Opaque(opaque) => rows.extend(
                    opaque
                        .prompt_offsets
                        .iter()
                        .map(|offset| start + *offset as usize),
                ),
                Slot::Nested(_) => {
                    if let Some(document) = children[child].as_transcript_document() {
                        rows.extend(document.prompt_rows().into_iter().map(|row| start + row));
                    }
                }
            }
        }
        rows.sort_unstable();
        rows.dedup();
        rows
    }

    /// Lines of an opaque block: the frame's sync result for untrusted
    /// blocks, the retained set for trusted ones, else an on-demand render.
    /// The height index is deliberately left untouched: callers read rows of
    /// the last synced layout and the next sync re-measures.
    fn opaque_lines(&mut self, index: usize, child: &dyn Component, width: usize) -> Arc<[String]> {
        let identity = child.cache_instance_id();
        let revision = child.cache_revision();
        if let (Some(identity), Some(revision)) = (identity, revision) {
            let slot_matches = matches!(&self.slots[index],
                Slot::Opaque(slot) if slot.identity == Some(identity) && slot.revision == Some(revision));
            if slot_matches {
                let touch = self.tick();
                if let Some(lines) = self.retained.touch_window(identity, revision, touch) {
                    return lines;
                }
            }
        } else if let Slot::Opaque(slot) = &self.slots[index]
            && slot.identity == identity
            && slot.revision == revision
            && let Some(lines) = &slot.lines
        {
            // Any block without the full identity protocol (no revision, or
            // no id and no revision) is untrusted; its frame-local lines
            // come from the latest sync, whatever its instance id says.
            return lines.clone();
        }
        self.stats.on_demand_renders += 1;
        let lines: Arc<[String]> = child.render(width).into();
        match (identity, revision) {
            (Some(identity), Some(revision)) => {
                let touch = self.tick();
                self.retained
                    .insert(identity, revision, lines.clone(), touch, true);
                if let Slot::Opaque(slot) = &mut self.slots[index] {
                    slot.lines = None;
                }
            }
            _ => {
                if let Slot::Opaque(slot) = &mut self.slots[index] {
                    slot.lines = Some(lines.clone());
                }
            }
        }
        lines
    }

    pub(crate) fn rows(
        &mut self,
        children: &Children,
        rows: Range<usize>,
        width: usize,
    ) -> Arc<[String]> {
        self.resync_if_restructured(children, width);
        let start = rows.start.min(self.total_height);
        let end = rows.end.min(self.total_height).max(start);
        if start >= end {
            return Arc::from(Vec::new());
        }
        let mut out: Vec<String> = Vec::with_capacity(end - start);
        let mut cursor = start;
        while cursor < end {
            let child = self.child_at_row(cursor);
            let child_start = self.starts[child];
            let take_end = end.min(self.starts[child + 1]);
            if matches!(self.slots[child], Slot::Nested(_)) {
                if let Some(document) = children[child].as_transcript_document() {
                    let local = document.rows(cursor - child_start..take_end - child_start, width);
                    out.extend(local.iter().cloned());
                }
            } else {
                let lines = self.opaque_lines(child, &*children[child], width);
                // A block re-rendered on demand may differ in height from
                // the synced index (content changed since the last frame);
                // never read past what it returned.
                let low = cursor - child_start;
                let high = (take_end - child_start).min(lines.len());
                if low < high {
                    out.extend(lines[low..high].iter().cloned());
                }
            }
            cursor = take_end;
        }
        out.into()
    }

    /// Full lines of flattened blocks `blocks`: the block rows resolve
    /// against the current children (a restructure since the last sync
    /// re-measures first), then the row range materializes like [`Self::rows`].
    pub(crate) fn render_range(
        &mut self,
        children: &Children,
        blocks: Range<usize>,
        width: usize,
    ) -> Arc<[String]> {
        self.resync_if_restructured(children, width);
        let rows = self.block_row(children, blocks.start)..self.block_row(children, blocks.end);
        self.rows(children, rows, width)
    }

    fn segment_key(&self, index: usize) -> SegmentKey {
        match &self.slots[index] {
            Slot::Opaque(slot) => SegmentKey::Opaque {
                identity: slot.identity,
                revision: slot.revision,
                // Only a fully trusted block (id and revision) has stable
                // lines between syncs; anything without the revision half
                // is re-rendered every frame and must refresh its segment.
                frame: if slot.identity.is_some() && slot.revision.is_some() {
                    0
                } else {
                    self.frame
                },
            },
            Slot::Nested(nested) => SegmentKey::Nested {
                stamp: nested.stamp,
            },
        }
    }

    /// Builds (or reuses) the full-text corpus at `width`.
    pub(crate) fn materialize(&mut self, children: &Children, width: usize) -> Arc<[String]> {
        self.resync_if_restructured(children, width);
        if let Some(corpus) = &mut self.corpus
            && corpus.width == width
            && corpus.stamp == self.stamp
            && corpus.segments.len() == children.len()
        {
            corpus.last_used_frame = self.frame;
            return corpus.lines.clone();
        }
        let reusable = self.corpus.take().filter(|corpus| corpus.width == width);
        let mut segments: Vec<Segment> = Vec::with_capacity(children.len());
        let mut total = 0usize;
        for (index, child) in children.iter().enumerate() {
            let key = self.segment_key(index);
            let reused = reusable.as_ref().and_then(|corpus| {
                corpus
                    .segments
                    .get(index)
                    .filter(|segment| same_key(&segment.key, &key))
                    .map(|segment| segment.lines.clone())
            });
            let lines = match reused {
                Some(lines) => lines,
                None => match &self.slots[index] {
                    Slot::Nested(_) => child
                        .as_transcript_document()
                        .map(|document| document.materialize(width))
                        .unwrap_or_default(),
                    Slot::Opaque(_) => self.opaque_lines(index, &**child, width),
                },
            };
            total += lines.len();
            segments.push(Segment { key, lines });
        }
        let mut out = Vec::with_capacity(total);
        for segment in &segments {
            out.extend(segment.lines.iter().cloned());
        }
        let lines: Arc<[String]> = out.into();
        self.stats.corpus_rebuilds += 1;
        self.corpus = Some(Corpus {
            width,
            stamp: self.stamp,
            lines: lines.clone(),
            segments,
            last_used_frame: self.frame,
        });
        lines
    }

    pub(crate) fn stats(&self) -> TranscriptStats {
        let mut stats = self.stats;
        stats.retained_children = self.retained.entries.len();
        stats.retained_lines = self.retained.lines;
        stats
    }

    /// Whether direct child `child` is a nested document.
    pub(crate) fn is_nested(&self, child: usize) -> bool {
        matches!(self.slots.get(child), Some(Slot::Nested(_)))
    }
}

fn same_key(a: &SegmentKey, b: &SegmentKey) -> bool {
    match (a, b) {
        (
            SegmentKey::Opaque {
                identity: a_identity,
                revision: a_revision,
                frame: a_frame,
            },
            SegmentKey::Opaque {
                identity: b_identity,
                revision: b_revision,
                frame: b_frame,
            },
        ) => a_identity == b_identity && a_revision == b_revision && a_frame == b_frame,
        (SegmentKey::Nested { stamp: a }, SegmentKey::Nested { stamp: b }) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::text::Text;
    use crate::transcript::TranscriptDocument;
    use crate::tui::{Container, mark_all_dirty};

    /// An untrusted block: no identity protocol, re-rendered every sync.
    struct Untrusted;
    impl Component for Untrusted {
        fn render(&self, _width: usize) -> Vec<String> {
            vec!["untrusted".to_owned()]
        }
    }

    /// A trusted block that does not announce its bumps (the third-party
    /// case): examined on every sync, never re-rendered while unchanged.
    struct Unregistered(u64);
    impl Component for Unregistered {
        fn render(&self, _width: usize) -> Vec<String> {
            vec!["unregistered".to_owned()]
        }
        fn cache_revision(&self) -> Option<u64> {
            Some(self.0)
        }
        fn cache_instance_id(&self) -> Option<u64> {
            Some(self.0 + 1_000)
        }
    }

    /// A `Text` behind the identity protocol of a wrapper (as the assistant
    /// message's slots are).
    struct SharedText(std::sync::Arc<std::sync::Mutex<Text>>);
    impl Component for SharedText {
        fn render(&self, width: usize) -> Vec<String> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .render(width)
        }
        fn cache_revision(&self) -> Option<u64> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cache_revision()
        }
        fn cache_instance_id(&self) -> Option<u64> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cache_instance_id()
        }
        fn cache_revision_marks_dirty(&self) -> bool {
            true
        }
    }

    /// A nested transcript document around a shared `Container` (as the
    /// interactive mode's regions are).
    struct NestedDoc(std::sync::Arc<std::sync::Mutex<Container>>);
    impl Component for NestedDoc {
        fn render(&self, width: usize) -> Vec<String> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .render(width)
        }
        fn as_transcript_document(&self) -> Option<&dyn TranscriptDocument> {
            Some(self)
        }
    }
    impl TranscriptDocument for NestedDoc {
        fn sync(&self, width: usize) -> TranscriptSync {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_transcript_document()
                .unwrap()
                .sync(width)
        }
        fn total_height(&self) -> usize {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .total_height()
        }
        fn child_count(&self) -> usize {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .child_count()
        }
        fn revision_at(&self, index: usize) -> Option<u64> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .revision_at(index)
        }
        fn height_at(&self, index: usize) -> Option<usize> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .height_at(index)
        }
        fn visible_range(
            &self,
            scroll_top: usize,
            viewport: usize,
            overscan: usize,
        ) -> Range<usize> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .visible_range(scroll_top, viewport, overscan)
        }
        fn render_range(&self, children: Range<usize>, width: usize) -> Arc<[String]> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .render_range(children, width)
        }
        fn rows(&self, rows: Range<usize>, width: usize) -> Arc<[String]> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rows(rows, width)
        }
        fn line(&self, row: usize, width: usize) -> Option<String> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .line(row, width)
        }
        fn materialize(&self, width: usize) -> Arc<[String]> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .materialize(width)
        }
        fn prompt_rows(&self) -> Vec<usize> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .prompt_rows()
        }
        fn block_row(&self, index: usize) -> usize {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .block_row(index)
        }
        fn stats(&self) -> TranscriptStats {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).stats()
        }
    }

    /// The revision clock and the dirty log are process-wide: the tests in
    /// this module serialize on this lock so one test's marks never move
    /// another test's clock between its syncs. Tests in other modules may
    /// still call `mark_all_dirty` (capability and settings generations) from
    /// their own threads; a sync across which the log epoch moved examined
    /// every registered child for that reason alone.
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn traversals() -> u64 {
        crate::benchmark::take_sync_traversals()
    }

    /// Sync once and report how many children the sync examined.
    fn sync(state: &mut SequenceState, children: &Children) -> (TranscriptSync, u64) {
        let _ = traversals();
        let out = state.sync(children, 80);
        let count = traversals();
        (out, count)
    }

    /// Sync until the measured sync saw a stable dirty-log epoch, after
    /// absorbing an epoch the state has not seen yet. Sound for syncs whose
    /// expected count does not depend on a one-shot event (an unchanged
    /// frame); a one-shot event is asserted on a direct [`sync`].
    fn sync_stable(state: &mut SequenceState, children: &Children) -> (TranscriptSync, u64) {
        for _ in 0..50 {
            let before = crate::tui::current_dirty_cursor();
            if state.dirty_epoch() != before.epoch {
                let _ = state.sync(children, 80);
                continue;
            }
            let (out, count) = sync(state, children);
            if crate::tui::current_dirty_cursor().epoch == before.epoch {
                return (out, count);
            }
        }
        panic!("the dirty log was compacted across 50 syncs");
    }

    /// [`sync_stable`] for a frame whose examined count must settle at
    /// `expected`. KI-11: a parallel test's `mark_dirty` / `mark_all_dirty`
    /// (outside this module's `TEST_LOCK`) moves the process-wide revision
    /// clock, and a nested document then re-verifies once by design — on the
    /// sync after the bump, which `sync_stable`'s absorbing sync does not
    /// cover. The measured sync must also see a still clock and the steady
    /// count; a count that never settles (a nested document examined on
    /// every frame) fails loudly after 50 tries.
    fn sync_stable_settled(
        state: &mut SequenceState,
        children: &Children,
        expected: u64,
        what: &str,
    ) -> TranscriptSync {
        for _ in 0..50 {
            let clock_before = crate::tui::revision_clock();
            let (out, count) = sync_stable(state, children);
            if crate::tui::revision_clock() == clock_before && count == expected {
                return out;
            }
        }
        panic!("{what}: the examined count never settled at {expected}");
    }

    /// Mark `text` (a fresh bump) and sync until the epoch held, reporting
    /// the examined count of that sync: the mark is re-issued for every
    /// attempt so the measured sync always follows a fresh mark.
    fn sync_after_mark(
        state: &mut SequenceState,
        children: &Children,
        text: &std::sync::Arc<std::sync::Mutex<Text>>,
    ) -> (TranscriptSync, u64) {
        for attempt in 0..50 {
            let before = crate::tui::current_dirty_cursor();
            if state.dirty_epoch() != before.epoch {
                let _ = state.sync(children, 80);
                continue;
            }
            text.lock()
                .unwrap_or_else(|error| error.into_inner())
                .set_text(format!("active\nsecond line {attempt}"));
            let (out, count) = sync(state, children);
            if crate::tui::current_dirty_cursor().epoch == before.epoch {
                return (out, count);
            }
        }
        panic!("the dirty log was compacted across 50 syncs");
    }

    #[test]
    fn children_generation_moves_on_every_structural_change() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut children = Children::default();
        assert_eq!(children.generation(), 0);
        children.push(Box::new(Text::new("a", 0, 0, None)));
        let pushed = children.generation();
        assert!(pushed > 0);
        // In-place mutation through `iter_mut` is not a structural change.
        let clock = crate::tui::revision_clock();
        children.iter_mut().for_each(|child| child.invalidate());
        assert_eq!(children.generation(), pushed);
        assert!(
            crate::tui::revision_clock() > clock,
            "the invalidation marks its child"
        );
        let before = crate::tui::revision_clock();
        children.replace(0, Box::new(Text::new("b", 0, 0, None)));
        assert!(children.generation() > pushed);
        // ...and the clock moves, so documents above this container sync it.
        assert!(crate::tui::revision_clock() > before);
        children.insert(0, Box::new(Text::new("c", 0, 0, None)));
        children.remove(0);
        children.split_off(1);
        children.extend([Box::new(Text::new("d", 0, 0, None)) as Box<dyn Component>]);
        children.truncate(1);
        children.retain(|_| true);
        children.replace_all(vec![Box::new(Text::new("e", 0, 0, None))]);
        children.clear();
        assert!(children.is_empty());
    }

    #[test]
    fn registered_children_are_examined_only_when_marked() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut children = Children::default();
        children.push(Box::new(Text::new("stable", 0, 0, None)));
        let active = std::sync::Arc::new(std::sync::Mutex::new(Text::new("active", 0, 0, None)));
        children.push(Box::new(crate::components::mouse_region::MouseRegion::new(
            crate::tui::shared_component_from_boxed(Box::new(SharedText(std::sync::Arc::clone(
                &active,
            )))),
            Box::new(|_| None),
        )));
        let mut state = SequenceState::default();
        let (first, examined) = sync(&mut state, &children);
        assert_eq!(examined, 2, "the first sync measures every block");
        assert_eq!(first.height, 2);
        // A frame that changed nothing: no child is examined.
        let (_, examined) = sync_stable(&mut state, &children);
        assert_eq!(examined, 0, "an unchanged frame examines nothing");
        // A marked child alone is examined and re-measured.
        let (third, examined) = sync_after_mark(&mut state, &children, &active);
        assert_eq!(examined, 1);
        assert_eq!(third.height, 3);
        let stats = state.stats();
        assert_eq!(
            stats.trusted_renders, 3,
            "two on the first sync, one after the mark"
        );
        assert_eq!(stats.unregistered_blocks, 0);
        assert_eq!(stats.fallback_blocks, 0);
    }

    #[test]
    fn untrusted_and_unregistered_blocks_are_examined_every_sync() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut children = Children::default();
        children.push(Box::new(Text::new("stable", 0, 0, None)));
        children.push(Box::new(Untrusted));
        children.push(Box::new(Unregistered(7)));
        let mut state = SequenceState::default();
        sync(&mut state, &children);
        for _ in 0..3 {
            let (_, examined) = sync_stable(&mut state, &children);
            assert_eq!(examined, 2, "the two per-frame blocks only");
        }
        let stats = state.stats();
        assert_eq!(stats.fallback_blocks, 1);
        assert_eq!(stats.unregistered_blocks, 1);
        assert_eq!(
            stats.trusted_renders, 2,
            "the stable and the unregistered block once each"
        );
        assert!(
            stats.fallback_renders >= 4,
            "the untrusted block renders every sync"
        );
    }

    #[test]
    fn a_same_count_replacement_is_measured_through_the_generation() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut children = Children::default();
        children.push(Box::new(Text::new("old", 0, 0, None)));
        let mut state = SequenceState::default();
        assert_eq!(sync(&mut state, &children).0.height, 1);
        let clock_before = crate::tui::revision_clock();
        children.replace(0, Box::new(Text::new("new\nlines", 0, 0, None)));
        assert!(
            crate::tui::revision_clock() > clock_before,
            "the replacement moves the clock"
        );
        let (second, examined) = sync(&mut state, &children);
        assert_eq!(second.height, 2);
        assert_eq!(examined, 1, "the structural change re-examines the child");
        assert_eq!(
            state.stats().trusted_renders,
            2,
            "the old and the new block once each"
        );
    }

    #[test]
    fn a_structural_change_rebuilds_the_shared_heights_slice() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut children = Children::default();
        children.push(Box::new(Text::new("a", 0, 0, None)));
        children.push(Box::new(Text::new("b", 0, 0, None)));
        let mut state = SequenceState::default();
        assert_eq!(sync(&mut state, &children).0.height, 2);
        let heights = state.child_heights_shared();
        assert_eq!(heights.len(), 2);
        // Removing a child keeps the other slot's height (identity
        // carry-over): the slice must still follow the new structure.
        children.remove(0);
        let (out, _) = sync(&mut state, &children);
        assert_eq!(out.height, 1);
        let heights = state.child_heights_shared();
        assert_eq!(heights.len(), 1, "a removal rebuilds the heights slice");
        assert_eq!(state.child_heights(), vec![1]);
    }

    #[test]
    fn a_same_count_reorder_moves_the_stamp_and_the_corpus() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let first = std::sync::Arc::new(std::sync::Mutex::new(Text::new("first", 0, 0, None)));
        let second = std::sync::Arc::new(std::sync::Mutex::new(Text::new("second", 0, 0, None)));
        let mut children = Children::default();
        children.push(Box::new(SharedText(std::sync::Arc::clone(&first))));
        children.push(Box::new(SharedText(std::sync::Arc::clone(&second))));
        let mut state = SequenceState::default();
        let (initial, _) = sync(&mut state, &children);
        let corpus = state.materialize(&children, 80);
        assert_eq!(corpus.len(), 2);
        let rebuilds = state.stats().corpus_rebuilds;
        // Swap the two children in place: same count, same identities, so
        // every slot stays `unchanged`. The old order's corpus must not be
        // served for the new one.
        let moved = children.replace(0, Box::new(SharedText(std::sync::Arc::clone(&second))));
        let _returned = children.replace(1, moved);
        let (out, examined) = sync(&mut state, &children);
        assert_eq!(out.height, 2);
        assert_eq!(state.child_heights(), vec![1, 1]);
        // The clock moved with the structure: no fast path, every child
        // re-validated, none re-rendered.
        assert_eq!(examined, 2);
        assert_ne!(out.stamp, initial.stamp, "a reorder is new content");
        let corpus = state.materialize(&children, 80);
        assert_eq!(corpus.len(), 2);
        assert!(state.stats().corpus_rebuilds > rebuilds);
        assert_eq!(corpus[0].trim_end(), "second");
        assert_eq!(corpus[1].trim_end(), "first");
    }

    #[test]
    fn a_compacted_log_reverifies_every_registered_child_once() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut children = Children::default();
        children.push(Box::new(Text::new("stable", 0, 0, None)));
        let mut state = SequenceState::default();
        sync(&mut state, &children);
        let (_, examined) = sync_stable(&mut state, &children);
        assert_eq!(examined, 0);
        mark_all_dirty();
        let (_, examined) = sync(&mut state, &children);
        assert_eq!(examined, 1, "every registered child is re-verified");
        let (_, examined) = sync_stable(&mut state, &children);
        assert_eq!(examined, 0, "and only once");
        assert_eq!(state.stats().trusted_renders, 1);
    }

    #[test]
    fn nested_documents_skip_their_traversal_on_an_unchanged_frame() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut children = Children::default();
        children.push(Box::new(Text::new("top", 0, 0, None)));
        let nested_container = std::sync::Arc::new(std::sync::Mutex::new(Container::new()));
        nested_container
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .children
            .push(Box::new(Text::new("nested", 0, 0, None)));
        children.push(Box::new(NestedDoc(std::sync::Arc::clone(
            &nested_container,
        ))));
        let mut state = SequenceState::default();
        let (first, _) = sync(&mut state, &children);
        assert_eq!(first.height, 2);
        sync_stable_settled(
            &mut state,
            &children,
            0,
            "nothing changed anywhere: no nested sync either",
        );
        // A structural change inside the nested document moves the clock;
        // the outer index syncs the nested document again and sees the new
        // block without any outer child being marked. The push is the only
        // clock bump unless a parallel test's `mark_dirty` / `mark_all_dirty`
        // lands in between (KI-11): then `top` is re-verified by design and
        // only the lower bound holds.
        let clock_before = crate::tui::revision_clock();
        nested_container
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .children
            .push(Box::new(Text::new("appended", 0, 0, None)));
        let (third, examined) = sync(&mut state, &children);
        assert_eq!(third.height, 3);
        // The nested document (1) and, through its own realign, its two
        // children; the outer `top` block stays unexamined.
        if crate::tui::revision_clock() == clock_before.wrapping_add(1) {
            assert_eq!(examined, 3, "the nested document was synced: {examined}");
        } else {
            assert!(examined >= 3, "the nested document was synced: {examined}");
        }
        // An untrusted block inside the nested document keeps the outer
        // index syncing it every frame (the block renders per frame).
        nested_container
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .children
            .push(Box::new(Untrusted));
        sync(&mut state, &children);
        sync_stable_settled(
            &mut state,
            &children,
            2,
            "the nested document is synced every frame again (itself + its untrusted block)",
        );
        assert_eq!(
            state.stats().fallback_blocks,
            0,
            "the untrusted block is nested, not direct"
        );
    }
}
