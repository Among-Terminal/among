//! Reconciling the three size units one layout passes through.
//!
//! The layout tree stores ratios, GTK allocates in pixels, and a terminal
//! reports its size in character cells. All three meet here so that the
//! conversion lives in one place instead of being spread across every pane.

/// A terminal's cell metrics, as reported by VTE.
///
/// The default of zero is deliberate: before VTE reports a size, "unknown" and
/// "zero-sized" behave identically, since both make a cell conversion unsafe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellSize {
    pub width: i32,
    pub height: i32,
}

impl CellSize {
    pub fn is_usable(self) -> bool {
        self.width > 0 && self.height > 0
    }
}

/// A terminal's size expressed both in cells and in pixels.
///
/// Keeping the pixel allocation alongside the cell count lets a pane detect
/// that it was resized without another signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermSize {
    pub columns: i64,
    pub rows: i64,
    pub pixel_width: i32,
    pub pixel_height: i32,
}

/// Convert a pixel allocation into a cell grid.
///
/// Clamps to at least 1x1: a pane dragged smaller than a single cell has no
/// valid cell count, and reporting zero would make programs divide by zero or
/// draw nothing at all.
pub fn cells_for(pixel_width: i32, pixel_height: i32, cell: CellSize) -> (i64, i64) {
    if !cell.is_usable() {
        return (1, 1);
    }
    let columns = (pixel_width / cell.width).max(1) as i64;
    let rows = (pixel_height / cell.height).max(1) as i64;
    (columns, rows)
}

/// The size a terminal should report for a given allocation.
pub fn terminal_size(pixel_width: i32, pixel_height: i32, cell: CellSize) -> TermSize {
    let (columns, rows) = cells_for(pixel_width, pixel_height, cell);
    TermSize {
        columns,
        rows,
        pixel_width,
        pixel_height,
    }
}

/// How a split of `total` pixels divides between its two children.
///
/// The divider takes one pixel out of what the children share, and the first
/// child's size is the stored ratio of what is left, rounded to whole pixels.
/// Every place that turns a ratio into pixels uses this, so the divider a
/// widget is given and the pane shape a split decision sees cannot disagree.
///
/// A real divider is allocated by the theme and may be wider than one pixel;
/// this is the model's shape approximation. The live widget path measures the
/// divider's actual extent so a ratio read from a widget position maps back to
/// the same position.
pub fn split_sizes(total: i32, ratio: f64) -> (i32, i32) {
    let usable = (total - 1).max(0);
    let first = (usable as f64 * ratio.clamp(0.0, 1.0)).round() as i32;
    (first, usable - first)
}

/// The smallest extent along `orientation` that can show one terminal cell.
///
/// A terminal cannot render a partial cell, so a pane below this extent still
/// reports one cell but cannot show it. Zero or negative metrics are treated as
/// one pixel rather than as an impossible pane.
pub fn minimum_cell(cell: CellSize, orientation: crate::tree::Orientation) -> i32 {
    let extent = match orientation {
        crate::tree::Orientation::Vertical => cell.width,
        crate::tree::Orientation::Horizontal => cell.height,
    };
    extent.max(1)
}

/// The positions a divider may take while each side keeps one whole cell.
///
/// A divider controls the whole child frame, but a terminal shows cells inside
/// that frame only after the pane's own chrome: its border, header and, when
/// visible, footer. `leading_chrome` and `trailing_chrome` are those extents
/// along the divider's axis. Reserving them here is what stops a position that
/// technically leaves a cell of frame from showing no cell at all.
///
/// The returned range is empty when the split cannot hold both cells and both
/// chromes; the caller then falls back to the widget's own limits. A `cell` of
/// zero or less means metrics are unknown, so no cell limit is applied.
pub fn divider_limits(
    children_extent: i32,
    cell: i32,
    min_position: i32,
    max_position: i32,
    leading_chrome: i32,
    trailing_chrome: i32,
) -> (i32, i32) {
    if cell <= 0 {
        return (min_position, max_position);
    }
    let leading_chrome = leading_chrome.max(0);
    let trailing_chrome = trailing_chrome.max(0);
    let lower = min_position.max(cell.saturating_add(leading_chrome));
    let upper = max_position.min(
        children_extent
            .saturating_sub(cell)
            .saturating_sub(trailing_chrome),
    );
    (lower, upper)
}

/// Snap a divider position to whole terminal cells.
///
/// `position` and the result are the leading child's frame extent along the
/// divider's axis, in pixels. `children_extent` is the space both children
/// share with the divider excluded. `min_position` and `max_position` are the
/// widget's own limits. `leading_chrome` and `trailing_chrome` are the pixels
/// each side spends before its terminal content. A `cell` of zero or less means
/// the terminal has not reported metrics yet; the position is then only
/// clamped.
///
/// The result puts the terminal content on a whole number of cells and stays
/// inside the widget's limits. When the split cannot hold one cell on each
/// side, snapping is skipped rather than forcing a position the widget would
/// reject. When the split has room for both chromes and both cells but no cell
/// boundary lies inside that room, the position is clamped to the room instead
/// of dropping to the widget's limit and starving the trailing side.
pub fn snap_position(
    position: i32,
    cell: i32,
    children_extent: i32,
    min_position: i32,
    max_position: i32,
    leading_chrome: i32,
    trailing_chrome: i32,
) -> i32 {
    let clamp = |value: i32| value.clamp(min_position, max_position);
    if cell <= 0 {
        return clamp(position);
    }
    let leading_chrome = leading_chrome.max(0);
    let trailing_chrome = trailing_chrome.max(0);
    if children_extent
        < cell
            .saturating_mul(2)
            .saturating_add(leading_chrome)
            .saturating_add(trailing_chrome)
    {
        return clamp(position);
    }
    let (lower, upper) = divider_limits(
        children_extent,
        cell,
        min_position,
        max_position,
        leading_chrome,
        trailing_chrome,
    );
    if lower > upper {
        return clamp(position);
    }
    // Cell boundaries are counted from the leading terminal's content, so the
    // frame gets the chrome plus a whole number of cells.
    let content_lower = lower - leading_chrome;
    let content_upper = (upper - leading_chrome).max(0);
    let first_cell = content_lower / cell + i32::from(content_lower % cell != 0);
    let last_cell = content_upper / cell;
    if first_cell > last_cell {
        return position.clamp(lower, upper);
    }
    let wanted = (f64::from(position - leading_chrome) / f64::from(cell)).round() as i32;
    (leading_chrome + wanted.clamp(first_cell, last_cell) * cell).clamp(lower, upper)
}

/// The position one keyboard step asks for.
///
/// A share-sized step can round back into the cell the divider already sits on,
/// which would make a repeated key press ask for the same position forever. In
/// that case the next legal cell boundary in the requested direction is used,
/// so a step that produces movement keeps its nominal size and a step that
/// would not still advances. Without cell metrics there is no grid to advance
/// along, so the clamped nominal step is returned unchanged.
#[allow(clippy::too_many_arguments)]
pub fn stepped_position(
    current: i32,
    step: i32,
    cell: i32,
    children_extent: i32,
    min_position: i32,
    max_position: i32,
    leading_chrome: i32,
    trailing_chrome: i32,
    grows: bool,
) -> i32 {
    let desired = if grows {
        current.saturating_add(step)
    } else {
        current.saturating_sub(step)
    };
    let snap = |position: i32| {
        snap_position(
            position,
            cell,
            children_extent,
            min_position,
            max_position,
            leading_chrome,
            trailing_chrome,
        )
    };
    let target = snap(desired);
    if target != current || cell <= 0 {
        return target;
    }
    let adjacent = if grows {
        current.saturating_add(cell)
    } else {
        current.saturating_sub(cell)
    };
    snap(adjacent)
}

/// The terminal size a resize hint should show inside a pane frame.
///
/// `along` is the frame extent on the divider's axis and `cross` the other
/// axis. `chrome` is the leading pane's frame-minus-terminal extent on both
/// axes. Reporting the terminal rather than the frame is what keeps the hint
/// from promising a row or column the pane does not actually show.
pub fn hint_terminal_size(
    horizontal: bool,
    along: i32,
    cross: i32,
    cell: CellSize,
    chrome: (i32, i32),
) -> (i32, i32) {
    let (along_chrome, cross_chrome) = if horizontal {
        (chrome.0, chrome.1)
    } else {
        (chrome.1, chrome.0)
    };
    let along = (along - along_chrome).max(0);
    let cross = (cross - cross_chrome).max(0);
    let (columns, rows) = if horizontal {
        cells_for(along, cross, cell)
    } else {
        cells_for(cross, along, cell)
    };
    (columns as i32, rows as i32)
}

/// The pixel box a pane occupies within a layout of the given size.
///
/// Computed from the tree's ratios rather than read from a widget: a widget's
/// allocation is unavailable between being reparented and the next allocation
/// pass, which is exactly the moment a split asks for the pane's shape.
pub fn pane_box(
    node: &crate::tree::Node,
    width: i32,
    height: i32,
    target: crate::tree::PaneId,
) -> Option<(i32, i32)> {
    if width <= 0 || height <= 0 {
        return None;
    }
    match node {
        crate::tree::Node::Pane { id } => (*id == target).then_some((width, height)),
        crate::tree::Node::Split {
            orientation,
            ratio,
            first,
            second,
        } => {
            let ratio = ratio.clamp(0.0, 1.0);
            let total = match orientation {
                crate::tree::Orientation::Vertical => width,
                crate::tree::Orientation::Horizontal => height,
            };
            // The divider takes one pixel out of what the children share.
            let usable = (total - 1).max(0);
            let first_size = (usable as f64 * ratio).round() as i32;
            let second_size = usable - first_size;
            match orientation {
                crate::tree::Orientation::Vertical => {
                    let (fw, sw) = (first_size, second_size);
                    pane_box(first, fw, height, target)
                        .or_else(|| pane_box(second, sw, height, target))
                }
                crate::tree::Orientation::Horizontal => {
                    let (fh, sh) = (first_size, second_size);
                    pane_box(first, width, fh, target)
                        .or_else(|| pane_box(second, width, sh, target))
                }
            }
        }
    }
}

/// The absolute rectangle a pane occupies within a layout of the given size.
///
/// Position as well as size, because a test that drives the pointer has to know
/// where a pane actually is on screen, not only how big it is.
pub fn pane_rect(
    node: &crate::tree::Node,
    width: i32,
    height: i32,
    target: crate::tree::PaneId,
) -> Option<(i32, i32, i32, i32)> {
    fn walk(
        node: &crate::tree::Node,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        target: crate::tree::PaneId,
    ) -> Option<(i32, i32, i32, i32)> {
        match node {
            crate::tree::Node::Pane { id } => (*id == target).then_some((x, y, w, h)),
            crate::tree::Node::Split {
                orientation,
                ratio,
                first,
                second,
            } => {
                let ratio = ratio.clamp(0.0, 1.0);
                let total = match orientation {
                    crate::tree::Orientation::Vertical => w,
                    crate::tree::Orientation::Horizontal => h,
                };
                let usable = (total - 1).max(0);
                let first_size = (usable as f64 * ratio).round() as i32;
                let second_size = usable - first_size;
                match orientation {
                    crate::tree::Orientation::Vertical => walk(first, x, y, first_size, h, target)
                        .or_else(|| walk(second, x + first_size + 1, y, second_size, h, target)),
                    crate::tree::Orientation::Horizontal => {
                        walk(first, x, y, w, first_size, target)
                            .or_else(|| walk(second, x, y + first_size + 1, w, second_size, target))
                    }
                }
            }
        }
    }
    if width <= 0 || height <= 0 {
        return None;
    }
    walk(node, 0, 0, width, height, target)
}

/// Whether a resize actually changed the reported terminal size.
///
/// Comparing whole cells rather than raw pixels is deliberate: a divider moving
/// inside one cell is not a resize the terminal should react to, and pushing
/// it would make full-screen programs redraw constantly.
pub fn size_changed(previous: Option<TermSize>, next: TermSize) -> bool {
    match previous {
        None => true,
        Some(prev) => prev.columns != next.columns || prev.rows != next.rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CELL: CellSize = CellSize {
        width: 9,
        height: 18,
    };

    #[test]
    fn a_split_shares_what_the_divider_leaves() {
        assert_eq!(split_sizes(1071, 0.2), (214, 856));
        assert_eq!(split_sizes(801, 0.5), (400, 400));
        // No room for a divider, or a ratio outside 0..=1, never goes negative.
        assert_eq!(split_sizes(0, 0.5), (0, 0));
        assert_eq!(split_sizes(101, 1.5), (100, 0));
    }

    #[test]
    fn a_divider_position_snaps_to_a_cell_boundary() {
        // 95px with 9px cells is between 10 and 11 cells; 11 is nearer.
        assert_eq!(snap_position(95, 9, 400, 0, 400, 0, 0), 99);
        // 89px is nearer 10 cells than 9.
        assert_eq!(snap_position(89, 9, 400, 0, 400, 0, 0), 90);
    }

    #[test]
    fn a_divider_keeps_one_cell_on_each_side() {
        // Asking for zero cells leaves the leading side at one whole cell.
        assert_eq!(snap_position(2, 9, 400, 0, 400, 0, 0), 9);
        // Asking for everything leaves the trailing side at one whole cell.
        assert_eq!(snap_position(398, 9, 400, 0, 400, 0, 0), 387);
    }

    #[test]
    fn a_split_without_room_for_two_cells_only_clamps() {
        // 10px cannot hold two 9px cells; the position is not snapped.
        assert_eq!(snap_position(4, 9, 10, 0, 10, 0, 0), 4);
        assert_eq!(snap_position(4, 9, 10, 2, 8, 0, 0), 4);
    }

    #[test]
    fn unknown_cell_metrics_do_not_snap() {
        assert_eq!(snap_position(95, 0, 400, 0, 400, 0, 0), 95);
        assert_eq!(snap_position(-5, 0, 400, 0, 400, 0, 0), 0);
    }

    #[test]
    fn a_snapped_position_respects_the_widget_limits() {
        // The nearest cell boundary above the widget's maximum is not used.
        assert_eq!(snap_position(395, 9, 400, 0, 391, 0, 0), 387);
        // The widget's own minimum above the cell floor wins.
        assert_eq!(snap_position(2, 9, 400, 20, 400, 0, 0), 27);
    }

    #[test]
    fn a_position_reserves_pane_chrome_before_a_whole_cell() {
        // A 18px row plus 28px of header and borders leaves the leading side
        // at 46px; the trailing side keeps the same room at the other end.
        assert_eq!(snap_position(0, 18, 400, 0, 400, 28, 28), 46);
        assert_eq!(snap_position(400, 18, 400, 0, 400, 28, 28), 352);
        // Snapping starts at the terminal content, so the frame carries the
        // chrome plus whole cells rather than being a multiple of a cell.
        assert_eq!(snap_position(180, 18, 400, 0, 400, 28, 28), 172);
    }

    #[test]
    fn no_cell_boundary_inside_the_room_clamps_to_the_room() {
        // 60px and 61px both leave room for an 18px cell on each side, but
        // neither is a multiple of 18. The request must not fall back to the
        // widget limit and starve the trailing side.
        assert_eq!(snap_position(79, 18, 79, 60, 79, 0, 0), 61);
        assert_eq!(snap_position(60, 18, 79, 60, 79, 0, 0), 60);
    }

    #[test]
    fn a_keyboard_step_advances_when_it_snaps_back() {
        // 150px of room and 18px cells: a 5% step is 8px. From 72px both 80
        // and 64 round back into the same cell, so the step must take the
        // adjacent cell boundary instead of repeating the same request.
        assert_eq!(stepped_position(72, 8, 18, 150, 0, 150, 0, 0, true), 90);
        assert_eq!(stepped_position(72, 8, 18, 150, 0, 150, 0, 0, false), 54);
        // A nominal step that produces movement keeps its snapped result.
        assert_eq!(stepped_position(36, 20, 18, 150, 0, 150, 0, 0, true), 54);
        // Without metrics there is no grid to advance along.
        assert_eq!(stepped_position(72, 8, 0, 150, 0, 150, 0, 0, true), 80);
    }

    #[test]
    fn a_resize_hint_measures_the_terminal_inside_the_frame() {
        // A side-by-side frame: its border and header are not terminal space.
        assert_eq!(hint_terminal_size(true, 940, 800, CELL, (2, 28)), (104, 42));
        // A stacked frame subtracts the chrome along the other axis.
        assert_eq!(hint_terminal_size(false, 500, 800, CELL, (2, 28)), (88, 26));
        // Without chrome the frame would overstate the row count.
        assert_eq!(hint_terminal_size(true, 940, 800, CELL, (0, 0)), (104, 44));
    }

    #[test]
    fn minimum_cell_follows_the_divider_axis() {
        assert_eq!(
            minimum_cell(CELL, crate::tree::Orientation::Vertical),
            CELL.width
        );
        assert_eq!(
            minimum_cell(CELL, crate::tree::Orientation::Horizontal),
            CELL.height
        );
        assert_eq!(
            minimum_cell(
                CellSize {
                    width: 0,
                    height: 0
                },
                crate::tree::Orientation::Vertical
            ),
            1
        );
    }

    #[test]
    fn a_pane_box_is_computed_from_the_tree() {
        use crate::tree::{Node, Orientation, PaneId};
        let tree = Node::single_pane(PaneId(1))
            .split_pane(PaneId(1), Orientation::Vertical, PaneId(2))
            .unwrap();
        // 801 usable pixels split evenly, divider excluded.
        assert_eq!(pane_box(&tree, 801, 600, PaneId(1)), Some((400, 600)));
        assert_eq!(pane_box(&tree, 801, 600, PaneId(2)), Some((400, 600)));
    }

    #[test]
    fn a_nested_pane_box_reflects_its_branch() {
        use crate::tree::{Node, Orientation, PaneId};
        let tree = Node::single_pane(PaneId(1))
            .split_pane(PaneId(1), Orientation::Vertical, PaneId(2))
            .unwrap()
            .split_pane(PaneId(2), Orientation::Horizontal, PaneId(3))
            .unwrap();
        // Pane 1 keeps full height; panes 2 and 3 share the right half's height.
        assert_eq!(pane_box(&tree, 801, 601, PaneId(1)), Some((400, 601)));
        assert_eq!(pane_box(&tree, 801, 601, PaneId(2)), Some((400, 300)));
        assert_eq!(pane_box(&tree, 801, 601, PaneId(3)), Some((400, 300)));
    }

    #[test]
    fn a_pane_rect_carries_its_position() {
        use crate::tree::{Node, Orientation, PaneId};
        let tree = Node::single_pane(PaneId(1))
            .split_pane(PaneId(1), Orientation::Vertical, PaneId(2))
            .unwrap();
        assert_eq!(
            pane_rect(&tree, 801, 600, PaneId(1)),
            Some((0, 0, 400, 600))
        );
        // The second pane starts after the first pane and the divider.
        assert_eq!(
            pane_rect(&tree, 801, 600, PaneId(2)),
            Some((401, 0, 400, 600))
        );
    }

    #[test]
    fn a_stacked_pane_rect_carries_a_y_offset() {
        use crate::tree::{Node, Orientation, PaneId};
        let tree = Node::single_pane(PaneId(1))
            .split_pane(PaneId(1), Orientation::Horizontal, PaneId(2))
            .unwrap();
        assert_eq!(
            pane_rect(&tree, 800, 601, PaneId(2)),
            Some((0, 301, 800, 300))
        );
    }

    #[test]
    fn an_unknown_pane_has_no_box() {
        use crate::tree::{Node, PaneId};
        let tree = Node::single_pane(PaneId(1));
        assert_eq!(pane_box(&tree, 800, 600, PaneId(9)), None);
    }

    #[test]
    fn pixels_convert_to_whole_cells() {
        assert_eq!(cells_for(720, 360, CELL), (80, 20));
        assert_eq!(cells_for(721, 359, CELL), (80, 19));
    }

    #[test]
    fn an_allocation_smaller_than_one_cell_clamps_to_one() {
        assert_eq!(cells_for(3, 5, CELL), (1, 1));
        assert_eq!(cells_for(0, 0, CELL), (1, 1));
        assert_eq!(cells_for(-10, -10, CELL), (1, 1));
    }

    #[test]
    fn unusable_cell_metrics_do_not_divide_by_zero() {
        let degenerate = CellSize {
            width: 0,
            height: 0,
        };
        assert_eq!(cells_for(720, 360, degenerate), (1, 1));
    }

    #[test]
    fn terminal_size_keeps_the_pixel_allocation() {
        let size = terminal_size(720, 360, CELL);
        assert_eq!(size.columns, 80);
        assert_eq!(size.rows, 20);
        assert_eq!(size.pixel_width, 720);
        assert_eq!(size.pixel_height, 360);
    }

    #[test]
    fn sub_cell_pixel_changes_are_not_reported_as_a_resize() {
        let a = terminal_size(720, 360, CELL);
        let b = terminal_size(724, 362, CELL);
        assert!(!size_changed(Some(a), b));
    }

    #[test]
    fn crossing_a_cell_boundary_is_reported_as_a_resize() {
        let a = terminal_size(720, 360, CELL);
        let b = terminal_size(729, 360, CELL);
        assert!(size_changed(Some(a), b));
    }

    #[test]
    fn the_first_size_is_always_a_resize() {
        let a = terminal_size(720, 360, CELL);
        assert!(size_changed(None, a));
    }
}
