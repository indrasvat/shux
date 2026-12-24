//! Layout engine: binary split tree with directional navigation (PRD 5.2).
//!
//! Each window has a `WindowLayout` containing a `LayoutNode` tree.
//! Operations: split, smart_split, resize, remove, swap, zoom, directional focus.

use serde::{Deserialize, Serialize};

use crate::model::PaneId;

/// Split direction for layout nodes. JSON-serialized as `"horizontal"` /
/// `"vertical"` to match the CLI's existing string convention (apply ops,
/// attach client, m0 integration tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    /// Children are stacked top/bottom. `a` is top, `b` is bottom.
    Horizontal,
    /// Children are side by side. `a` is left, `b` is right.
    Vertical,
}

impl Direction {
    pub fn perpendicular(&self) -> Self {
        match self {
            Self::Horizontal => Self::Vertical,
            Self::Vertical => Self::Horizontal,
        }
    }
}

/// Minimum ratio for a split. Prevents invisible panes (PRD 5.2).
pub const MIN_RATIO: f32 = 0.05;
/// Maximum ratio for a split.
pub const MAX_RATIO: f32 = 0.95;

/// Separator width between split panes (1 cell for the border line).
const SEPARATOR_SIZE: u16 = 1;

/// A node in the binary layout tree (PRD 5.2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LayoutNode {
    Split {
        dir: Direction,
        /// Fraction of space allocated to child `a`. In [MIN_RATIO, MAX_RATIO].
        ratio: f32,
        a: Box<LayoutNode>,
        b: Box<LayoutNode>,
    },
    Leaf {
        pane: PaneId,
    },
}

/// A rectangle representing a pane's position and size in terminal cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn is_visible(&self) -> bool {
        self.width > 0 && self.height > 0
    }
}

/// Cardinal directions for pane navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavDirection {
    Up,
    Down,
    Left,
    Right,
}

fn clamp_ratio(ratio: f32) -> f32 {
    ratio.clamp(MIN_RATIO, MAX_RATIO)
}

/// The first side's share of `total` cells. Neither side is empty while there
/// is a cell for each.
fn first_share(total: u16, ratio: f32) -> u16 {
    let share = (f32::from(total) * ratio).round() as u16;
    if total < 2 {
        share
    } else {
        share.clamp(1, total - 1)
    }
}

fn split_rect(viewport: Rect, dir: Direction, ratio: f32) -> (Rect, Rect) {
    match dir {
        Direction::Vertical => {
            let total = viewport.width.saturating_sub(SEPARATOR_SIZE);
            let a_width = first_share(total, ratio);
            let b_width = total.saturating_sub(a_width);
            (
                Rect::new(viewport.x, viewport.y, a_width, viewport.height),
                Rect::new(
                    viewport.x + a_width + SEPARATOR_SIZE,
                    viewport.y,
                    b_width,
                    viewport.height,
                ),
            )
        }
        Direction::Horizontal => {
            let total = viewport.height.saturating_sub(SEPARATOR_SIZE);
            let a_height = first_share(total, ratio);
            let b_height = total.saturating_sub(a_height);
            (
                Rect::new(viewport.x, viewport.y, viewport.width, a_height),
                Rect::new(
                    viewport.x,
                    viewport.y + a_height + SEPARATOR_SIZE,
                    viewport.width,
                    b_height,
                ),
            )
        }
    }
}

impl LayoutNode {
    pub fn leaf(pane: PaneId) -> Self {
        Self::Leaf { pane }
    }

    pub fn split(dir: Direction, ratio: f32, a: LayoutNode, b: LayoutNode) -> Self {
        Self::Split {
            dir,
            ratio: clamp_ratio(ratio),
            a: Box::new(a),
            b: Box::new(b),
        }
    }

    pub fn is_leaf(&self) -> bool {
        matches!(self, Self::Leaf { .. })
    }

    pub fn pane_id(&self) -> Option<PaneId> {
        match self {
            Self::Leaf { pane } => Some(*pane),
            Self::Split { .. } => None,
        }
    }

    pub fn pane_ids(&self) -> Vec<PaneId> {
        let mut result = Vec::new();
        self.collect_pane_ids(&mut result);
        result
    }

    fn collect_pane_ids(&self, result: &mut Vec<PaneId>) {
        match self {
            Self::Leaf { pane } => result.push(*pane),
            Self::Split { a, b, .. } => {
                a.collect_pane_ids(result);
                b.collect_pane_ids(result);
            }
        }
    }

    pub fn pane_count(&self) -> usize {
        match self {
            Self::Leaf { .. } => 1,
            Self::Split { a, b, .. } => a.pane_count() + b.pane_count(),
        }
    }

    pub fn contains_pane(&self, target: PaneId) -> bool {
        match self {
            Self::Leaf { pane } => *pane == target,
            Self::Split { a, b, .. } => a.contains_pane(target) || b.contains_pane(target),
        }
    }

    pub fn depth_of(&self, target: PaneId) -> Option<usize> {
        self.depth_of_inner(target, 0)
    }

    fn depth_of_inner(&self, target: PaneId, current_depth: usize) -> Option<usize> {
        match self {
            Self::Leaf { pane } if *pane == target => Some(current_depth),
            Self::Leaf { .. } => None,
            Self::Split { a, b, .. } => a
                .depth_of_inner(target, current_depth + 1)
                .or_else(|| b.depth_of_inner(target, current_depth + 1)),
        }
    }

    /// This layout with every split's ratio taken from the panes' own sizes,
    /// and the smallest viewport (capped at `max` per axis) at which
    /// [`Self::compute_rects`] gives every pane at least `size_of(pane)`.
    /// Along a split the panes then fit exactly; across it the smaller side
    /// keeps the slack, which no tiling can avoid. `None` when `size_of`
    /// knows nothing about some pane.
    pub fn fitted(
        &self,
        size_of: &impl Fn(PaneId) -> Option<(u16, u16)>,
        max: u16,
    ) -> Option<(LayoutNode, (u16, u16))> {
        let (tree, (mut w, mut h)) = self.reratioed(size_of)?;
        let deficit = |w: u16, h: u16, axis: fn(&Rect, (u16, u16)) -> u16| {
            tree.compute_rects(Rect::new(0, 0, w, h))
                .iter()
                .filter_map(|(pane, rect)| size_of(*pane).map(|size| axis(rect, size)))
                .max()
                .unwrap_or(0)
        };
        // A clamped ratio can still leave a pane short. Widths depend only on
        // the viewport's width and heights only on its height, so each axis
        // grows on its own. A pane gains at most one cell per cell the
        // viewport gains, so growing by the largest shortfall never passes
        // the smallest viewport that fits.
        loop {
            let short = deficit(w, h, |r, (cols, _)| cols.saturating_sub(r.width));
            if short == 0 || w >= max {
                break;
            }
            w = w.saturating_add(short).min(max);
        }
        loop {
            let short = deficit(w, h, |r, (_, rows)| rows.saturating_sub(r.height));
            if short == 0 || h >= max {
                break;
            }
            h = h.saturating_add(short).min(max);
        }
        let size = (w.min(max), h.min(max));
        Some((tree, size))
    }

    /// This tree with each split's ratio taken from its sides' sizes, and
    /// those sizes added along each split, a separator between: the lower
    /// bound [`Self::fitted`] grows from.
    fn reratioed(
        &self,
        size_of: &impl Fn(PaneId) -> Option<(u16, u16)>,
    ) -> Option<(LayoutNode, (u16, u16))> {
        match self {
            Self::Leaf { pane } => Some((self.clone(), size_of(*pane)?)),
            Self::Split { dir, a, b, .. } => {
                let (a, (aw, ah)) = a.reratioed(size_of)?;
                let (b, (bw, bh)) = b.reratioed(size_of)?;
                let ((x, y), size) = match dir {
                    Direction::Vertical => (
                        (aw, bw),
                        (
                            aw.saturating_add(SEPARATOR_SIZE).saturating_add(bw),
                            ah.max(bh),
                        ),
                    ),
                    Direction::Horizontal => (
                        (ah, bh),
                        (
                            aw.max(bw),
                            ah.saturating_add(SEPARATOR_SIZE).saturating_add(bh),
                        ),
                    ),
                };
                let ratio = f32::from(x) / f32::from(x.saturating_add(y).max(1));
                Some((LayoutNode::split(*dir, ratio, a, b), size))
            }
        }
    }

    /// Pane sizes for a window no terminal sizes: those of the smallest
    /// viewport, at most `max`, giving every pane `min`. Past `max` the ratios
    /// yield to `min`; a tree with too many panes for `max` gets `min` each.
    pub fn unattended_sizes(&self, min: (u16, u16), max: (u16, u16)) -> Vec<(PaneId, (u16, u16))> {
        if self.min_extent(Direction::Vertical, min.0) > max.0
            || self.min_extent(Direction::Horizontal, min.1) > max.1
        {
            return self.pane_ids().into_iter().map(|p| (p, min)).collect();
        }
        // Widths depend only on the viewport's width and heights only on its
        // height, and neither shrinks as it grows.
        let rects = |w, h| self.compute_rects(Rect::new(0, 0, w, h));
        let w = (min.0..max.0)
            .find(|&w| rects(w, max.1).iter().all(|(_, r)| r.width >= min.0))
            .unwrap_or(max.0);
        let h = (min.1..max.1)
            .find(|&h| rects(max.0, h).iter().all(|(_, r)| r.height >= min.1))
            .unwrap_or(max.1);
        let mut sizes = Vec::new();
        self.sizes_holding(Rect::new(0, 0, w, h), min, &mut sizes);
        sizes
    }

    /// Cells along `axis` that give every pane under this node `min` of them.
    fn min_extent(&self, axis: Direction, min: u16) -> u16 {
        match self {
            Self::Leaf { .. } => min,
            Self::Split { dir, a, b, .. } => {
                let (a, b) = (a.min_extent(axis, min), b.min_extent(axis, min));
                if *dir == axis {
                    a.saturating_add(SEPARATOR_SIZE).saturating_add(b)
                } else {
                    a.max(b)
                }
            }
        }
    }

    /// [`Self::compute_rects`]'s sizes, but no split takes a side below what
    /// its panes need for `min`. `viewport` must hold [`Self::min_extent`].
    fn sizes_holding(
        &self,
        viewport: Rect,
        min: (u16, u16),
        sizes: &mut Vec<(PaneId, (u16, u16))>,
    ) {
        match self {
            Self::Leaf { pane } => sizes.push((*pane, (viewport.width, viewport.height))),
            Self::Split { dir, ratio, a, b } => {
                let (total, cells) = match dir {
                    Direction::Vertical => (viewport.width, min.0),
                    Direction::Horizontal => (viewport.height, min.1),
                };
                let total = total - SEPARATOR_SIZE;
                let first = first_share(total, *ratio)
                    .clamp(a.min_extent(*dir, cells), total - b.min_extent(*dir, cells));
                let held = f32::from(first) / f32::from(total);
                let (ra, rb) = split_rect(viewport, *dir, held);
                a.sizes_holding(ra, min, sizes);
                b.sizes_holding(rb, min, sizes);
            }
        }
    }

    /// Whether any split asks for something other than two equal halves.
    pub fn has_uneven_split(&self) -> bool {
        match self {
            Self::Leaf { .. } => false,
            Self::Split { ratio, a, b, .. } => {
                (*ratio - 0.5).abs() > 0.001 || a.has_uneven_split() || b.has_uneven_split()
            }
        }
    }

    /// Compute the position and size of each pane given the available viewport.
    pub fn compute_rects(&self, viewport: Rect) -> Vec<(PaneId, Rect)> {
        let mut result = Vec::new();
        self.compute_rects_inner(viewport, &mut result);
        result
    }

    fn compute_rects_inner(&self, viewport: Rect, result: &mut Vec<(PaneId, Rect)>) {
        match self {
            Self::Leaf { pane } => {
                result.push((*pane, viewport));
            }
            Self::Split { dir, ratio, a, b } => {
                let (rect_a, rect_b) = split_rect(viewport, *dir, *ratio);
                a.compute_rects_inner(rect_a, result);
                b.compute_rects_inner(rect_b, result);
            }
        }
    }

    /// Split a pane: replace the target leaf with a Split containing original + new pane.
    pub fn split_pane(
        &self,
        target_pane: PaneId,
        new_pane: PaneId,
        dir: Direction,
        ratio: f32,
    ) -> Option<LayoutNode> {
        match self {
            Self::Leaf { pane } if *pane == target_pane => Some(LayoutNode::split(
                dir,
                ratio,
                LayoutNode::leaf(target_pane),
                LayoutNode::leaf(new_pane),
            )),
            Self::Leaf { .. } => None,
            Self::Split {
                dir: d,
                ratio: r,
                a,
                b,
            } => {
                if let Some(new_a) = a.split_pane(target_pane, new_pane, dir, ratio) {
                    Some(LayoutNode::split(*d, *r, new_a, (**b).clone()))
                } else {
                    b.split_pane(target_pane, new_pane, dir, ratio)
                        .map(|new_b| LayoutNode::split(*d, *r, (**a).clone(), new_b))
                }
            }
        }
    }

    /// Smart split: wider -> vertical, taller -> horizontal, tie -> vertical (PRD 9.1).
    pub fn smart_split(
        &self,
        target_pane: PaneId,
        new_pane: PaneId,
        viewport: Rect,
    ) -> Option<LayoutNode> {
        let rects = self.compute_rects(viewport);
        let pane_rect = rects.iter().find(|(id, _)| *id == target_pane)?.1;

        let dir = if pane_rect.width >= pane_rect.height {
            Direction::Vertical
        } else {
            Direction::Horizontal
        };

        self.split_pane(target_pane, new_pane, dir, 0.5)
    }

    /// Resize a pane by adjusting the ratio of its nearest ancestor split in the given direction.
    pub fn resize_pane(
        &self,
        target_pane: PaneId,
        dir: Direction,
        delta: f32,
    ) -> Option<LayoutNode> {
        match self {
            Self::Leaf { .. } => None,
            Self::Split {
                dir: split_dir,
                ratio,
                a,
                b,
            } => {
                let in_a = a.contains_pane(target_pane);
                let in_b = b.contains_pane(target_pane);

                if !in_a && !in_b {
                    return None;
                }

                if *split_dir == dir {
                    let new_ratio = if in_a {
                        clamp_ratio(*ratio + delta)
                    } else {
                        clamp_ratio(*ratio - delta)
                    };
                    return Some(LayoutNode::split(
                        *split_dir,
                        new_ratio,
                        (**a).clone(),
                        (**b).clone(),
                    ));
                }

                if in_a {
                    a.resize_pane(target_pane, dir, delta)
                        .map(|new_a| LayoutNode::split(*split_dir, *ratio, new_a, (**b).clone()))
                } else {
                    b.resize_pane(target_pane, dir, delta)
                        .map(|new_b| LayoutNode::split(*split_dir, *ratio, (**a).clone(), new_b))
                }
            }
        }
    }

    /// Remove a pane from the layout. Parent split is collapsed, sibling promoted.
    pub fn remove_pane(&self, target: PaneId) -> Option<LayoutNode> {
        match self {
            Self::Leaf { pane } if *pane == target => None,
            Self::Leaf { .. } => None,
            Self::Split { dir, ratio, a, b } => {
                // Direct child removal
                if let Self::Leaf { pane } = a.as_ref()
                    && *pane == target
                {
                    return Some((**b).clone());
                }
                if let Self::Leaf { pane } = b.as_ref()
                    && *pane == target
                {
                    return Some((**a).clone());
                }

                // Recurse
                if a.contains_pane(target) {
                    let new_a = a.remove_pane(target)?;
                    Some(LayoutNode::split(*dir, *ratio, new_a, (**b).clone()))
                } else if b.contains_pane(target) {
                    let new_b = b.remove_pane(target)?;
                    Some(LayoutNode::split(*dir, *ratio, (**a).clone(), new_b))
                } else {
                    None
                }
            }
        }
    }

    /// Swap two panes in the layout tree without changing tree structure.
    pub fn swap_panes(&self, pane_a: PaneId, pane_b: PaneId) -> Option<LayoutNode> {
        if !self.contains_pane(pane_a) || !self.contains_pane(pane_b) {
            return None;
        }
        Some(self.swap_inner(pane_a, pane_b))
    }

    fn swap_inner(&self, pane_a: PaneId, pane_b: PaneId) -> LayoutNode {
        match self {
            Self::Leaf { pane } => {
                if *pane == pane_a {
                    LayoutNode::leaf(pane_b)
                } else if *pane == pane_b {
                    LayoutNode::leaf(pane_a)
                } else {
                    self.clone()
                }
            }
            Self::Split { dir, ratio, a, b } => LayoutNode::split(
                *dir,
                *ratio,
                a.swap_inner(pane_a, pane_b),
                b.swap_inner(pane_a, pane_b),
            ),
        }
    }

    /// Find the pane in the given direction from `current_pane`.
    pub fn directional_focus(
        &self,
        current_pane: PaneId,
        direction: NavDirection,
        viewport: Rect,
    ) -> Option<PaneId> {
        let rects = self.compute_rects(viewport);

        let current_rect = rects.iter().find(|(id, _)| *id == current_pane)?.1;
        let cx = current_rect.x as i32 + current_rect.width as i32 / 2;
        let cy = current_rect.y as i32 + current_rect.height as i32 / 2;

        let mut best: Option<(PaneId, i32)> = None;

        for (id, rect) in &rects {
            if *id == current_pane {
                continue;
            }

            let px = rect.x as i32 + rect.width as i32 / 2;
            let py = rect.y as i32 + rect.height as i32 / 2;

            let is_valid = match direction {
                NavDirection::Left => px < cx,
                NavDirection::Right => px > cx,
                NavDirection::Up => py < cy,
                NavDirection::Down => py > cy,
            };

            if is_valid {
                let primary = match direction {
                    NavDirection::Left | NavDirection::Right => (px - cx).abs(),
                    NavDirection::Up | NavDirection::Down => (py - cy).abs(),
                };
                let secondary = match direction {
                    NavDirection::Left | NavDirection::Right => (py - cy).abs(),
                    NavDirection::Up | NavDirection::Down => (px - cx).abs(),
                };
                let dist = primary * 1000 + secondary;

                if best.is_none() || dist < best.unwrap().1 {
                    best = Some((*id, dist));
                }
            }
        }

        best.map(|(id, _)| id)
    }
}

/// State for a zoomed pane.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZoomState {
    pub saved_layout: LayoutNode,
    pub zoomed_pane: PaneId,
}

/// Layout state for a window: current tree plus optional zoom state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowLayout {
    pub tree: LayoutNode,
    pub zoom: Option<ZoomState>,
}

impl WindowLayout {
    pub fn new(pane: PaneId) -> Self {
        Self {
            tree: LayoutNode::leaf(pane),
            zoom: None,
        }
    }

    pub fn is_zoomed(&self) -> bool {
        self.zoom.is_some()
    }

    pub fn toggle_zoom(&mut self, pane: PaneId) {
        if let Some(ref zoom) = self.zoom {
            if zoom.zoomed_pane == pane {
                self.tree = zoom.saved_layout.clone();
                self.zoom = None;
                return;
            }
            // Different pane — unzoom first
            self.tree = zoom.saved_layout.clone();
            self.zoom = None;
        }

        if self.tree.contains_pane(pane) && self.tree.pane_count() > 1 {
            self.zoom = Some(ZoomState {
                saved_layout: self.tree.clone(),
                zoomed_pane: pane,
            });
            self.tree = LayoutNode::leaf(pane);
        }
    }

    pub fn compute_rects(&self, viewport: Rect) -> Vec<(PaneId, Rect)> {
        self.tree.compute_rects(viewport)
    }

    /// Split a pane. Unzooms first if needed.
    pub fn split_pane(
        &mut self,
        target_pane: PaneId,
        new_pane: PaneId,
        dir: Direction,
        ratio: f32,
    ) -> bool {
        if let Some(zoom) = self.zoom.take() {
            self.tree = zoom.saved_layout;
        }

        if let Some(new_tree) = self.tree.split_pane(target_pane, new_pane, dir, ratio) {
            self.tree = new_tree;
            true
        } else {
            false
        }
    }

    pub fn smart_split(&mut self, target_pane: PaneId, new_pane: PaneId, viewport: Rect) -> bool {
        if let Some(zoom) = self.zoom.take() {
            self.tree = zoom.saved_layout;
        }

        if let Some(new_tree) = self.tree.smart_split(target_pane, new_pane, viewport) {
            self.tree = new_tree;
            true
        } else {
            false
        }
    }

    pub fn remove_pane(&mut self, pane: PaneId) -> bool {
        if let Some(zoom) = self.zoom.take() {
            self.tree = zoom.saved_layout;
        }

        if let Some(new_tree) = self.tree.remove_pane(pane) {
            self.tree = new_tree;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(n: u128) -> PaneId {
        PaneId::from_uuid(uuid::Uuid::from_u128(n))
    }

    fn viewport() -> Rect {
        Rect::new(0, 0, 120, 40)
    }

    // ── Basic construction ────────────────────────────────────

    #[test]
    fn test_single_leaf() {
        let layout = LayoutNode::leaf(p(1));
        assert!(layout.is_leaf());
        assert_eq!(layout.pane_id(), Some(p(1)));
        assert_eq!(layout.pane_count(), 1);
    }

    #[test]
    fn test_split_creates_two_panes() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );
        assert!(!layout.is_leaf());
        assert_eq!(layout.pane_count(), 2);
        assert!(layout.contains_pane(p(1)));
        assert!(layout.contains_pane(p(2)));
        assert!(!layout.contains_pane(p(3)));
    }

    #[test]
    fn test_pane_ids_order() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::split(
                Direction::Horizontal,
                0.5,
                LayoutNode::leaf(p(2)),
                LayoutNode::leaf(p(3)),
            ),
        );
        assert_eq!(layout.pane_ids(), vec![p(1), p(2), p(3)]);
    }

    #[test]
    fn fitted_is_the_viewport_compute_rects_inverts() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::split(
                Direction::Horizontal,
                0.5,
                LayoutNode::leaf(p(2)),
                LayoutNode::leaf(p(3)),
            ),
        );
        let sizes = |pane: PaneId| {
            [(p(1), (80, 24)), (p(2), (80, 12)), (p(3), (80, 11))]
                .into_iter()
                .find(|(id, _)| *id == pane)
                .map(|(_, size)| size)
        };
        let (tree, (w, h)) = layout.fitted(&sizes, 1000).expect("every pane sized");
        assert_eq!((w, h), (161, 24));
        for (pane, rect) in tree.compute_rects(Rect::new(0, 0, w, h)) {
            assert_eq!(Some((rect.width, rect.height)), sizes(pane), "{pane:?}");
        }
        assert!(
            layout
                .fitted(&|pane| (pane != p(3)).then_some((1, 1)), 1000)
                .is_none()
        );
    }

    /// Grids that were never sized from the layout (a detached session's
    /// panes all start 80x24, whatever the split ratios say) still fit
    /// exactly along their splits: nothing cropped, no dead band.
    #[test]
    fn fitted_frames_grids_that_ignore_the_ratios_exactly() {
        let chain = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::split(
                Direction::Vertical,
                0.5,
                LayoutNode::leaf(p(2)),
                LayoutNode::leaf(p(3)),
            ),
        );
        let skewed = LayoutNode::split(
            Direction::Horizontal,
            0.3,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );
        let sizes = |_: PaneId| Some((80, 24));
        for layout in [chain, skewed] {
            let (tree, (w, h)) = layout.fitted(&sizes, 1000).expect("every pane sized");
            for (pane, rect) in tree.compute_rects(Rect::new(0, 0, w, h)) {
                assert_eq!(
                    (rect.width, rect.height),
                    (80, 24),
                    "{pane:?} of a {w}x{h} viewport"
                );
            }
        }
    }

    /// A ratio the clamp will not allow still leaves no pane short.
    #[test]
    fn fitted_crops_no_pane_past_the_ratio_clamp() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );
        let sizes = |pane: PaneId| Some(if pane == p(1) { (4, 2) } else { (200, 2) });
        let (tree, (w, h)) = layout.fitted(&sizes, 1000).expect("every pane sized");
        for (pane, rect) in tree.compute_rects(Rect::new(0, 0, w, h)) {
            let (cols, rows) = sizes(pane).expect("sized");
            assert!(
                rect.width >= cols && rect.height >= rows,
                "{pane:?}: {rect:?}"
            );
        }
    }

    /// Clamped ratios compound down a chain; the fit still lands on the
    /// smallest viewport that holds every pane, in a handful of passes
    /// rather than one per cell of growth.
    #[test]
    fn fitted_reaches_the_smallest_fit_in_few_passes() {
        let mut layout = LayoutNode::leaf(p(0));
        for i in 1..=10 {
            layout = LayoutNode::split(Direction::Vertical, 0.5, layout, LayoutNode::leaf(p(i)));
        }
        let size = |pane: PaneId| Some(if pane == p(0) { (2000, 2) } else { (1, 2) });
        let fits = |tree: &LayoutNode, w: u16| {
            tree.compute_rects(Rect::new(0, 0, w, 2))
                .iter()
                .all(|(pane, rect)| size(*pane).is_some_and(|(cols, _)| rect.width >= cols))
        };
        let lookups = std::cell::Cell::new(0usize);
        let counted = |pane: PaneId| {
            lookups.set(lookups.get() + 1);
            size(pane)
        };

        let (tree, (w, _)) = layout.fitted(&counted, u16::MAX).expect("every pane sized");
        let (_, (lower, _)) = layout.reratioed(&size).expect("every pane sized");
        let smallest = (lower..=u16::MAX)
            .find(|&w| fits(&tree, w))
            .expect("some width fits");
        assert_eq!(
            w, smallest,
            "fitted is not the smallest width that holds every pane"
        );
        assert!(
            lookups.get() <= 20 * 11,
            "{} pane-size lookups to fit 11 panes",
            lookups.get()
        );
    }

    // ── Ratio clamping ────────────────────────────────────────

    #[test]
    fn an_extreme_ratio_leaves_no_pane_without_a_cell() {
        for dir in [Direction::Vertical, Direction::Horizontal] {
            for ratio in [MIN_RATIO, MAX_RATIO] {
                let layout =
                    LayoutNode::split(dir, ratio, LayoutNode::leaf(p(1)), LayoutNode::leaf(p(2)));
                for (_, rect) in layout.compute_rects(Rect::new(0, 0, 9, 9)) {
                    assert!(rect.is_visible(), "{dir:?} {ratio}: {rect:?}");
                }
            }
        }
    }

    #[test]
    fn unattended_sizes_hold_nested_ratios_and_stop_at_the_cap() {
        let leaf = |n| LayoutNode::leaf(p(n));
        let sizes = |layout: LayoutNode| -> Vec<(u16, u16)> {
            let sizes = layout.unattended_sizes((80, 24), (500, 140));
            sizes.into_iter().map(|(_, size)| size).collect()
        };
        let v = Direction::Vertical;
        // The even split inside the grown side shares what that side gained.
        let nested =
            LayoutNode::split(v, 0.3, leaf(1), LayoutNode::split(v, 0.5, leaf(2), leaf(3)));
        assert_eq!(sizes(nested), [(80, 24), (92, 24), (92, 24)]);

        let extreme = |ratio| sizes(LayoutNode::split(v, ratio, leaf(1), leaf(2)));
        assert_eq!(extreme(MIN_RATIO), [(80, 24), (419, 24)]);
        assert_eq!(extreme(MAX_RATIO), [(419, 24), (80, 24)]);

        // A long chain of extreme splits never shrinks a pane.
        let chain = (2..40).fold(leaf(1), |tree, n| {
            LayoutNode::split(v, MIN_RATIO, tree, leaf(n))
        });
        for (cols, rows) in sizes(chain) {
            assert!((80..=500).contains(&cols) && rows == 24, "{cols}x{rows}");
        }
    }

    /// Past the cap the sizes must still fit one window, or a snapshot cannot
    /// draw them.
    #[test]
    fn unattended_sizes_past_the_cap_still_tile_one_window() {
        let leaf = |n| LayoutNode::leaf(p(n));
        let left = LayoutNode::split(Direction::Horizontal, 0.95, leaf(1), leaf(2));
        let layout = LayoutNode::split(Direction::Vertical, 0.5, left, leaf(3));
        let sizes: Vec<_> = layout
            .unattended_sizes((80, 24), (500, 140))
            .into_iter()
            .map(|(_, size)| size)
            .collect();
        assert_eq!(sizes, [(80, 115), (80, 24), (80, 140)]);
    }

    #[test]
    fn test_ratio_clamped_to_min() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.01,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );
        if let LayoutNode::Split { ratio, .. } = layout {
            assert!((ratio - MIN_RATIO).abs() < f32::EPSILON);
        }
    }

    #[test]
    fn test_ratio_clamped_to_max() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.99,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );
        if let LayoutNode::Split { ratio, .. } = layout {
            assert!((ratio - MAX_RATIO).abs() < f32::EPSILON);
        }
    }

    // ── Size calculation ──────────────────────────────────────

    #[test]
    fn test_single_pane_fills_viewport() {
        let layout = LayoutNode::leaf(p(1));
        let rects = layout.compute_rects(viewport());
        assert_eq!(rects.len(), 1);
        assert_eq!(rects[0], (p(1), viewport()));
    }

    #[test]
    fn test_vertical_split_divides_width() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );
        let rects = layout.compute_rects(Rect::new(0, 0, 101, 40));
        assert_eq!(rects[0].1.width, 50);
        assert_eq!(rects[1].1.width, 50);
        assert_eq!(rects[1].1.x, 51);
        assert_eq!(rects[0].1.height, 40);
        assert_eq!(rects[1].1.height, 40);
    }

    #[test]
    fn test_horizontal_split_divides_height() {
        let layout = LayoutNode::split(
            Direction::Horizontal,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );
        let rects = layout.compute_rects(Rect::new(0, 0, 120, 41));
        assert_eq!(rects[0].1.height, 20);
        assert_eq!(rects[1].1.height, 20);
        assert_eq!(rects[1].1.y, 21);
    }

    #[test]
    fn test_nested_splits() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::split(
                Direction::Horizontal,
                0.5,
                LayoutNode::leaf(p(2)),
                LayoutNode::leaf(p(3)),
            ),
        );
        let rects = layout.compute_rects(Rect::new(0, 0, 101, 41));

        assert_eq!(rects.len(), 3);
        assert_eq!(rects[0].0, p(1));
        assert_eq!(rects[0].1.x, 0);
        assert_eq!(rects[0].1.width, 50);
        assert_eq!(rects[0].1.height, 41);

        assert_eq!(rects[1].0, p(2));
        assert_eq!(rects[1].1.x, 51);

        assert_eq!(rects[2].0, p(3));
        assert_eq!(rects[2].1.x, 51);
        assert!(rects[2].1.y > rects[1].1.y);
    }

    // ── Split operation ───────────────────────────────────────

    #[test]
    fn test_split_pane() {
        let layout = LayoutNode::leaf(p(1));
        let new_layout = layout
            .split_pane(p(1), p(2), Direction::Vertical, 0.5)
            .unwrap();

        assert_eq!(new_layout.pane_count(), 2);
        assert!(new_layout.contains_pane(p(1)));
        assert!(new_layout.contains_pane(p(2)));
    }

    #[test]
    fn test_split_nonexistent_pane_returns_none() {
        let layout = LayoutNode::leaf(p(1));
        assert!(
            layout
                .split_pane(p(99), p(2), Direction::Vertical, 0.5)
                .is_none()
        );
    }

    #[test]
    fn test_split_nested_pane() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );
        let new_layout = layout
            .split_pane(p(2), p(3), Direction::Horizontal, 0.5)
            .unwrap();

        assert_eq!(new_layout.pane_count(), 3);
        assert!(new_layout.contains_pane(p(3)));
    }

    // ── Smart split ───────────────────────────────────────────

    #[test]
    fn test_smart_split_wide_viewport_splits_vertical() {
        let layout = LayoutNode::leaf(p(1));
        let new_layout = layout
            .smart_split(p(1), p(2), Rect::new(0, 0, 120, 40))
            .unwrap();

        if let LayoutNode::Split { dir, .. } = new_layout {
            assert_eq!(dir, Direction::Vertical);
        } else {
            panic!("Expected split node");
        }
    }

    #[test]
    fn test_smart_split_tall_viewport_splits_horizontal() {
        let layout = LayoutNode::leaf(p(1));
        let new_layout = layout
            .smart_split(p(1), p(2), Rect::new(0, 0, 40, 120))
            .unwrap();

        if let LayoutNode::Split { dir, .. } = new_layout {
            assert_eq!(dir, Direction::Horizontal);
        } else {
            panic!("Expected split node");
        }
    }

    #[test]
    fn test_smart_split_square_defaults_to_vertical() {
        let layout = LayoutNode::leaf(p(1));
        let new_layout = layout
            .smart_split(p(1), p(2), Rect::new(0, 0, 80, 80))
            .unwrap();

        if let LayoutNode::Split { dir, .. } = new_layout {
            assert_eq!(dir, Direction::Vertical);
        } else {
            panic!("Expected split node");
        }
    }

    // ── Resize ────────────────────────────────────────────────

    #[test]
    fn test_resize_pane() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );

        let resized = layout.resize_pane(p(1), Direction::Vertical, 0.1).unwrap();

        if let LayoutNode::Split { ratio, .. } = resized {
            assert!((ratio - 0.6).abs() < f32::EPSILON);
        }
    }

    #[test]
    fn test_resize_clamps_ratio() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.9,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );

        let resized = layout.resize_pane(p(1), Direction::Vertical, 0.5).unwrap();

        if let LayoutNode::Split { ratio, .. } = resized {
            assert!((ratio - MAX_RATIO).abs() < f32::EPSILON);
        }
    }

    #[test]
    fn test_resize_wrong_direction_returns_none() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );

        assert!(
            layout
                .resize_pane(p(1), Direction::Horizontal, 0.1)
                .is_none()
        );
    }

    // ── Remove ────────────────────────────────────────────────

    #[test]
    fn test_remove_pane_from_split() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );

        let new_layout = layout.remove_pane(p(1)).unwrap();
        assert!(new_layout.is_leaf());
        assert_eq!(new_layout.pane_id(), Some(p(2)));
    }

    #[test]
    fn test_remove_single_pane_returns_none() {
        let layout = LayoutNode::leaf(p(1));
        assert!(layout.remove_pane(p(1)).is_none());
    }

    #[test]
    fn test_remove_from_nested() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::split(
                Direction::Horizontal,
                0.5,
                LayoutNode::leaf(p(2)),
                LayoutNode::leaf(p(3)),
            ),
        );

        let new_layout = layout.remove_pane(p(2)).unwrap();
        assert_eq!(new_layout.pane_count(), 2);
        assert!(new_layout.contains_pane(p(1)));
        assert!(new_layout.contains_pane(p(3)));
        assert!(!new_layout.contains_pane(p(2)));
    }

    // ── Swap ──────────────────────────────────────────────────

    #[test]
    fn test_swap_panes() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );

        let swapped = layout.swap_panes(p(1), p(2)).unwrap();
        let ids = swapped.pane_ids();
        assert_eq!(ids, vec![p(2), p(1)]);
    }

    #[test]
    fn test_swap_nonexistent_pane_returns_none() {
        let layout = LayoutNode::leaf(p(1));
        assert!(layout.swap_panes(p(1), p(99)).is_none());
    }

    // ── Directional focus ─────────────────────────────────────

    #[test]
    fn test_directional_focus_right() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );

        let next = layout.directional_focus(p(1), NavDirection::Right, viewport());
        assert_eq!(next, Some(p(2)));
    }

    #[test]
    fn test_directional_focus_left() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );

        let next = layout.directional_focus(p(2), NavDirection::Left, viewport());
        assert_eq!(next, Some(p(1)));
    }

    #[test]
    fn test_directional_focus_down() {
        let layout = LayoutNode::split(
            Direction::Horizontal,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );

        let next = layout.directional_focus(p(1), NavDirection::Down, viewport());
        assert_eq!(next, Some(p(2)));
    }

    #[test]
    fn test_directional_focus_no_pane_in_direction() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );

        let next = layout.directional_focus(p(1), NavDirection::Left, viewport());
        assert_eq!(next, None);
    }

    // ── Zoom ──────────────────────────────────────────────────

    #[test]
    fn test_zoom_and_unzoom() {
        let mut wl = WindowLayout::new(p(1));
        wl.split_pane(p(1), p(2), Direction::Vertical, 0.5);
        assert_eq!(wl.tree.pane_count(), 2);

        wl.toggle_zoom(p(1));
        assert!(wl.is_zoomed());
        assert_eq!(wl.tree.pane_count(), 1);
        assert_eq!(wl.tree.pane_id(), Some(p(1)));

        wl.toggle_zoom(p(1));
        assert!(!wl.is_zoomed());
        assert_eq!(wl.tree.pane_count(), 2);
    }

    #[test]
    fn test_zoom_single_pane_does_nothing() {
        let mut wl = WindowLayout::new(p(1));
        wl.toggle_zoom(p(1));
        assert!(!wl.is_zoomed());
    }

    #[test]
    fn test_zoom_different_pane_switches() {
        let mut wl = WindowLayout::new(p(1));
        wl.split_pane(p(1), p(2), Direction::Vertical, 0.5);

        wl.toggle_zoom(p(1));
        assert_eq!(wl.tree.pane_id(), Some(p(1)));

        wl.toggle_zoom(p(2));
        assert!(wl.is_zoomed());
        assert_eq!(wl.tree.pane_id(), Some(p(2)));
    }

    #[test]
    fn test_split_while_zoomed_unzooms_first() {
        let mut wl = WindowLayout::new(p(1));
        wl.split_pane(p(1), p(2), Direction::Vertical, 0.5);
        wl.toggle_zoom(p(1));
        assert!(wl.is_zoomed());

        wl.split_pane(p(2), p(3), Direction::Horizontal, 0.5);
        assert!(!wl.is_zoomed());
        assert_eq!(wl.tree.pane_count(), 3);
    }

    #[test]
    fn test_remove_zoomed_pane() {
        let mut wl = WindowLayout::new(p(1));
        wl.split_pane(p(1), p(2), Direction::Vertical, 0.5);
        wl.toggle_zoom(p(1));

        wl.remove_pane(p(1));
        assert!(!wl.is_zoomed());
        assert_eq!(wl.tree.pane_count(), 1);
        assert_eq!(wl.tree.pane_id(), Some(p(2)));
    }

    // ── Depth ─────────────────────────────────────────────────

    #[test]
    fn test_depth() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::split(
                Direction::Horizontal,
                0.5,
                LayoutNode::leaf(p(2)),
                LayoutNode::leaf(p(3)),
            ),
        );

        assert_eq!(layout.depth_of(p(1)), Some(1));
        assert_eq!(layout.depth_of(p(2)), Some(2));
        assert_eq!(layout.depth_of(p(3)), Some(2));
        assert_eq!(layout.depth_of(p(99)), None);
    }

    // ── Serialization ─────────────────────────────────────────

    #[test]
    fn test_layout_serialization_roundtrip() {
        let layout = LayoutNode::split(
            Direction::Vertical,
            0.5,
            LayoutNode::leaf(p(1)),
            LayoutNode::leaf(p(2)),
        );

        let json = serde_json::to_string(&layout).unwrap();
        let deserialized: LayoutNode = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.pane_count(), 2);
        assert!(deserialized.contains_pane(p(1)));
        assert!(deserialized.contains_pane(p(2)));
    }

    #[test]
    fn test_window_layout_serialization() {
        let mut wl = WindowLayout::new(p(1));
        wl.split_pane(p(1), p(2), Direction::Vertical, 0.5);
        wl.toggle_zoom(p(1));

        let json = serde_json::to_string(&wl).unwrap();
        let deserialized: WindowLayout = serde_json::from_str(&json).unwrap();

        assert!(deserialized.is_zoomed());
    }
}
