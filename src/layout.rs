use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::config::{Anchor, Config, Flow, MatchRule, NewFilesConfig, SortBy, ZoneConfig};
use crate::desktop::{DesktopIcon, DesktopMetrics, Point, Rect, normalize_id};

// ---------------------------------------------------------------------------
// Reserved screen areas (folder portals, monitor/note panel) that icons must not sit under.
// ---------------------------------------------------------------------------

static RESERVED: OnceLock<Mutex<HashMap<String, Rect>>> = OnceLock::new();
static RESERVED_DIRTY: AtomicBool = AtomicBool::new(false);

fn reserved_map() -> &'static Mutex<HashMap<String, Rect>> {
    RESERVED.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register (or clear with `None`) a screen rectangle that desktop icons should avoid.
pub fn set_reserved_rect(key: &str, rect: Option<Rect>) {
    if let Ok(mut map) = reserved_map().lock() {
        let changed = match rect {
            Some(r) => map.insert(key.to_string(), r) != Some(r),
            None => map.remove(key).is_some(),
        };
        if changed {
            RESERVED_DIRTY.store(true, Ordering::Relaxed);
        }
    }
}

/// Returns true (once) if reserved areas changed since the last call.
pub fn take_reserved_dirty() -> bool {
    RESERVED_DIRTY.swap(false, Ordering::Relaxed)
}

pub fn reserved_rects() -> Vec<Rect> {
    reserved_map()
        .lock()
        .map(|m| m.values().copied().collect())
        .unwrap_or_default()
}

fn cell_hits(grid: &DesktopGrid, col: i32, row: i32, rects: &[Rect]) -> bool {
    let p = grid.cell_to_point(col, row);
    let (l, t, r, b) = (p.x, p.y, p.x + grid.cell_w, p.y + grid.cell_h);
    rects
        .iter()
        .any(|rc| l < rc.right && r > rc.left && t < rc.bottom && b > rc.top)
}

fn mark_reserved_cells(grid: &DesktopGrid, occupied: &mut HashSet<(i32, i32)>) {
    let rects = reserved_rects();
    if rects.is_empty() {
        return;
    }
    for c in 0..grid.cols {
        for r in 0..grid.rows {
            if cell_hits(grid, c, r, &rects) {
                occupied.insert((c, r));
            }
        }
    }
}

/// Normalized IDs of desktop icons currently hidden underneath a reserved area.
pub fn icons_covered_by_reserved(metrics: &DesktopMetrics, icons: &[DesktopIcon]) -> HashSet<String> {
    let rects = reserved_rects();
    let mut out = HashSet::new();
    if rects.is_empty() {
        return out;
    }
    let grid = DesktopGrid::from_metrics(metrics, icons);
    for icon in icons {
        let (c, r) = grid.point_to_cell(icon.pos);
        if grid.in_bounds(c, r) && cell_hits(&grid, c, r, &rects) {
            out.insert(normalize_id(&icon.id));
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct DesktopGrid {
    pub origin_x: i32,
    pub origin_y: i32,
    pub cell_w: i32,
    pub cell_h: i32,
    pub cols: i32,
    pub rows: i32,
}

impl DesktopGrid {
    /// Derive a native-aligned desktop icon grid from Windows metrics and existing icon coordinates.
    pub fn from_metrics(metrics: &DesktopMetrics, existing_icons: &[DesktopIcon]) -> Self {
        let cell_w = metrics.spacing.x.max(48);
        let cell_h = metrics.spacing.y.max(48);
        let wa = metrics.work_area;

        let mut x_mods: HashMap<i32, usize> = HashMap::new();
        let mut y_mods: HashMap<i32, usize> = HashMap::new();

        for icon in existing_icons {
            if icon.pos.x >= wa.left
                && icon.pos.x < wa.right
                && icon.pos.y >= wa.top
                && icon.pos.y < wa.bottom
            {
                let xm = (icon.pos.x - wa.left).rem_euclid(cell_w);
                let ym = (icon.pos.y - wa.top).rem_euclid(cell_h);
                *x_mods.entry(xm).or_insert(0) += 1;
                *y_mods.entry(ym).or_insert(0) += 1;
            }
        }

        let best_x_off = x_mods
            .into_iter()
            .max_by_key(|&(_, count)| count)
            .map(|(off, _)| off)
            .unwrap_or(0);
        let best_y_off = y_mods
            .into_iter()
            .max_by_key(|&(_, count)| count)
            .map(|(off, _)| off)
            .unwrap_or(0);

        let origin_x = wa.left + best_x_off;
        let origin_y = wa.top + best_y_off;

        let usable_w = (wa.right - origin_x).max(cell_w);
        let usable_h = (wa.bottom - origin_y).max(cell_h);

        let cols = (usable_w / cell_w).max(1);
        let rows = (usable_h / cell_h).max(1);

        Self {
            origin_x,
            origin_y,
            cell_w,
            cell_h,
            cols,
            rows,
        }
    }

    pub fn cell_to_point(&self, col: i32, row: i32) -> Point {
        Point {
            x: self.origin_x + col * self.cell_w,
            y: self.origin_y + row * self.cell_h,
        }
    }

    pub fn point_to_cell(&self, pt: Point) -> (i32, i32) {
        let col = ((pt.x - self.origin_x) as f64 / self.cell_w as f64).round() as i32;
        let row = ((pt.y - self.origin_y) as f64 / self.cell_h as f64).round() as i32;
        (col, row)
    }

    pub fn in_bounds(&self, col: i32, row: i32) -> bool {
        col >= 0 && col < self.cols && row >= 0 && row < self.rows
    }
}

#[derive(Debug, Clone)]
pub struct PlannedMove {
    pub id: String,
    pub display_name: String,
    pub zone: String,
    pub from: Point,
    pub to: Point,
    pub cell: (i32, i32),
}

#[derive(Debug, Clone)]
pub struct LayoutPlan {
    pub grid: DesktopGrid,
    pub moves: Vec<PlannedMove>,
}

impl LayoutPlan {
    pub fn changed_moves(&self) -> Vec<&PlannedMove> {
        self.moves
            .iter()
            .filter(|m| (m.from.x - m.to.x).abs() > 2 || (m.from.y - m.to.y).abs() > 2)
            .collect()
    }
}

/// Compute a full invisible-zone layout plan for all desktop icons.
pub fn compute_full_layout(
    config: &Config,
    metrics: &DesktopMetrics,
    icons: &[DesktopIcon],
) -> LayoutPlan {
    let grid = DesktopGrid::from_metrics(metrics, icons);
    let mut occupied: HashSet<(i32, i32)> = HashSet::new();
    mark_reserved_cells(&grid, &mut occupied);

    let mut buckets: Vec<Vec<&DesktopIcon>> = vec![Vec::new(); config.zones.len()];
    let fallback_idx = config
        .zones
        .iter()
        .position(|z| z.rules.fallback)
        .or_else(|| config.zones.len().checked_sub(1));

    for icon in icons {
        if let Some(idx) = match_zone_index(&config.zones, icon).or(fallback_idx) {
            buckets[idx].push(icon);
        }
    }

    let mut moves = Vec::with_capacity(icons.len());

    for (zone, mut group) in config.zones.iter().zip(buckets.into_iter()) {
        sort_icons(&mut group, zone.sort_by);
        let candidates = zone_candidate_cells(zone, &grid, config);

        for icon in group {
            let cell = pick_free_cell(&candidates, &grid, &mut occupied);
            let to = grid.cell_to_point(cell.0, cell.1);
            moves.push(PlannedMove {
                id: icon.id.clone(),
                display_name: icon.display_name.clone(),
                zone: zone.name.clone(),
                from: icon.pos,
                to,
                cell,
            });
        }
    }

    LayoutPlan { grid, moves }
}

/// Place newly arrived icons into the dedicated `new_files` zone (or matching zone if disabled),
/// avoiding every cell already occupied by existing icons.
pub fn compute_new_arrivals_layout(
    config: &Config,
    metrics: &DesktopMetrics,
    icons: &[DesktopIcon],
    new_ids: &HashSet<String>,
) -> LayoutPlan {
    let grid = DesktopGrid::from_metrics(metrics, icons);
    let mut occupied: HashSet<(i32, i32)> = HashSet::new();
    mark_reserved_cells(&grid, &mut occupied);
    let mut to_place: Vec<&DesktopIcon> = Vec::new();

    for icon in icons {
        if new_ids.contains(&normalize_id(&icon.id)) {
            to_place.push(icon);
        } else {
            let cell = grid.point_to_cell(icon.pos);
            if grid.in_bounds(cell.0, cell.1) {
                occupied.insert(cell);
            }
        }
    }

    if config.new_files.enabled {
        let candidates = new_files_candidate_cells(&config.new_files, &grid, config);
        let mut moves = Vec::with_capacity(to_place.len());
        for icon in to_place {
            let cell = pick_free_cell(&candidates, &grid, &mut occupied);
            let to = grid.cell_to_point(cell.0, cell.1);
            moves.push(PlannedMove {
                id: icon.id.clone(),
                display_name: icon.display_name.clone(),
                zone: "new-files".to_string(),
                from: icon.pos,
                to,
                cell,
            });
        }
        return LayoutPlan { grid, moves };
    }

    compute_incremental_layout(config, metrics, icons, new_ids)
}

/// Compute placements ONLY for newly added icons (`new_ids`) using standard zone rules.
pub fn compute_incremental_layout(
    config: &Config,
    metrics: &DesktopMetrics,
    icons: &[DesktopIcon],
    new_ids: &HashSet<String>,
) -> LayoutPlan {
    let grid = DesktopGrid::from_metrics(metrics, icons);
    let mut occupied: HashSet<(i32, i32)> = HashSet::new();
    mark_reserved_cells(&grid, &mut occupied);
    let mut to_place: Vec<&DesktopIcon> = Vec::new();

    for icon in icons {
        if new_ids.contains(&normalize_id(&icon.id)) {
            to_place.push(icon);
        } else {
            let cell = grid.point_to_cell(icon.pos);
            if grid.in_bounds(cell.0, cell.1) {
                occupied.insert(cell);
            }
        }
    }

    let fallback_idx = config
        .zones
        .iter()
        .position(|z| z.rules.fallback)
        .or_else(|| config.zones.len().checked_sub(1));

    let mut moves = Vec::new();
    for icon in to_place {
        let Some(zone_idx) = match_zone_index(&config.zones, icon).or(fallback_idx) else {
            continue;
        };
        let zone = &config.zones[zone_idx];
        let candidates = zone_candidate_cells(zone, &grid, config);
        let cell = pick_free_cell(&candidates, &grid, &mut occupied);
        let to = grid.cell_to_point(cell.0, cell.1);
        moves.push(PlannedMove {
            id: icon.id.clone(),
            display_name: icon.display_name.clone(),
            zone: zone.name.clone(),
            from: icon.pos,
            to,
            cell,
        });
    }

    LayoutPlan { grid, moves }
}

/// Check whether a given grid cell falls inside the dedicated new-files primary bounding box.
pub fn is_in_new_files_zone(cell: (i32, i32), nf: &NewFilesConfig, grid: &DesktopGrid, config: &Config) -> bool {
    let max_cols = nf.max_cols.max(1).min(grid.cols);
    let max_rows = nf.max_rows.max(1).min(grid.rows);
    let (start_col, col_step, start_row, row_step) = anchor_origin(
        nf.anchor,
        nf.offset_cols,
        nf.offset_rows,
        max_cols,
        grid,
        config,
    );
    let c0 = start_col;
    let c1 = start_col + (max_cols - 1) * col_step;
    let r0 = start_row;
    let r1 = start_row + (max_rows - 1) * row_step;
    cell.0 >= c0.min(c1) && cell.0 <= c0.max(c1) && cell.1 >= r0.min(r1) && cell.1 <= r0.max(r1)
}

fn match_zone_index(zones: &[ZoneConfig], icon: &DesktopIcon) -> Option<usize> {
    zones
        .iter()
        .position(|z| !z.rules.fallback && rule_matches(&z.rules, icon))
}

fn rule_matches(rule: &MatchRule, icon: &DesktopIcon) -> bool {
    let has_any_criteria =
        !rule.kinds.is_empty() || !rule.extensions.is_empty() || !rule.name_contains.is_empty();
    if !has_any_criteria {
        return false;
    }

    if !rule.kinds.is_empty() && !rule.kinds.contains(&icon.kind) {
        return false;
    }

    if !rule.extensions.is_empty() {
        let Some(ext) = icon.extension.as_deref() else {
            return false;
        };
        if !rule
            .extensions
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(ext))
        {
            return false;
        }
    }

    if !rule.name_contains.is_empty() {
        let lower_name = icon.display_name.to_ascii_lowercase();
        if !rule
            .name_contains
            .iter()
            .any(|needle| lower_name.contains(&needle.to_ascii_lowercase()))
        {
            return false;
        }
    }

    true
}

fn sort_icons(group: &mut [&DesktopIcon], sort_by: SortBy) {
    match sort_by {
        SortBy::KeepOrder => {}
        SortBy::Name => group.sort_by(|a, b| {
            a.display_name
                .to_ascii_lowercase()
                .cmp(&b.display_name.to_ascii_lowercase())
        }),
        SortBy::Extension => group.sort_by(|a, b| {
            a.extension
                .as_deref()
                .unwrap_or("")
                .cmp(b.extension.as_deref().unwrap_or(""))
                .then_with(|| {
                    a.display_name
                        .to_ascii_lowercase()
                        .cmp(&b.display_name.to_ascii_lowercase())
                })
        }),
        SortBy::ModifiedDesc => group.sort_by(|a, b| {
            b.modified_unix
                .unwrap_or(0)
                .cmp(&a.modified_unix.unwrap_or(0))
                .then_with(|| {
                    a.display_name
                        .to_ascii_lowercase()
                        .cmp(&b.display_name.to_ascii_lowercase())
                })
        }),
        SortBy::Kind => group.sort_by(|a, b| {
            a.kind
                .to_string()
                .cmp(&b.kind.to_string())
                .then_with(|| {
                    a.display_name
                        .to_ascii_lowercase()
                        .cmp(&b.display_name.to_ascii_lowercase())
                })
        }),
    }
}

fn anchor_origin(
    anchor: Anchor,
    offset_cols: i32,
    offset_rows: i32,
    max_cols: i32,
    grid: &DesktopGrid,
    config: &Config,
) -> (i32, i32, i32, i32) {
    let pad_c = config.general.edge_padding_cols.max(0);
    let pad_r = config.general.edge_padding_rows.max(0);

    let (start_col, col_step) = match anchor {
        Anchor::TopLeft | Anchor::BottomLeft => (pad_c + offset_cols, 1),
        Anchor::TopRight | Anchor::BottomRight => (grid.cols - 1 - pad_c - offset_cols, -1),
        Anchor::TopCenter | Anchor::BottomCenter => {
            let center_start = ((grid.cols - max_cols) / 2).max(pad_c) + offset_cols;
            (center_start.clamp(0, (grid.cols - 1).max(0)), 1)
        }
    };

    let (start_row, row_step) = match anchor {
        Anchor::TopLeft | Anchor::TopRight | Anchor::TopCenter => (pad_r + offset_rows, 1),
        Anchor::BottomLeft | Anchor::BottomRight | Anchor::BottomCenter => {
            (grid.rows - 1 - pad_r - offset_rows, -1)
        }
    };

    (start_col, col_step, start_row, row_step)
}

fn new_files_candidate_cells(
    nf: &NewFilesConfig,
    grid: &DesktopGrid,
    config: &Config,
) -> Vec<(i32, i32)> {
    let max_cols = nf.max_cols.max(1).min(grid.cols);
    let max_rows = nf.max_rows.max(1).min(grid.rows);
    let (start_col, col_step, start_row, row_step) = anchor_origin(
        nf.anchor,
        nf.offset_cols,
        nf.offset_rows,
        max_cols,
        grid,
        config,
    );

    let mut cells = Vec::new();
    let mut seen = HashSet::new();

    push_region(
        &mut cells,
        &mut seen,
        grid,
        start_col,
        col_step,
        max_cols,
        start_row,
        row_step,
        max_rows,
        nf.flow,
    );

    // Spillover across full grid if dedicated new-files box fills up.
    push_region(
        &mut cells,
        &mut seen,
        grid,
        start_col,
        col_step,
        grid.cols,
        start_row,
        row_step,
        grid.rows,
        nf.flow,
    );

    cells
}

fn zone_candidate_cells(
    zone: &ZoneConfig,
    grid: &DesktopGrid,
    config: &Config,
) -> Vec<(i32, i32)> {
    let max_cols = zone.max_cols.unwrap_or(grid.cols).max(1).min(grid.cols);
    let max_rows = zone.max_rows.unwrap_or(grid.rows).max(1).min(grid.rows);
    let (start_col, col_step, start_row, row_step) = anchor_origin(
        zone.anchor,
        zone.offset_cols,
        zone.offset_rows,
        max_cols,
        grid,
        config,
    );

    let mut cells = Vec::new();
    let mut seen = HashSet::new();

    push_region(
        &mut cells,
        &mut seen,
        grid,
        start_col,
        col_step,
        max_cols,
        start_row,
        row_step,
        max_rows,
        zone.flow,
    );

    push_region(
        &mut cells,
        &mut seen,
        grid,
        start_col,
        col_step,
        grid.cols,
        start_row,
        row_step,
        grid.rows,
        zone.flow,
    );

    cells
}

#[allow(clippy::too_many_arguments)]
fn push_region(
    out: &mut Vec<(i32, i32)>,
    seen: &mut HashSet<(i32, i32)>,
    grid: &DesktopGrid,
    start_col: i32,
    col_step: i32,
    col_count: i32,
    start_row: i32,
    row_step: i32,
    row_count: i32,
    flow: Flow,
) {
    match flow {
        Flow::ColumnFirst => {
            for dc in 0..col_count {
                let c = start_col + dc * col_step;
                for dr in 0..row_count {
                    let r = start_row + dr * row_step;
                    if grid.in_bounds(c, r) && seen.insert((c, r)) {
                        out.push((c, r));
                    }
                }
            }
        }
        Flow::RowFirst => {
            for dr in 0..row_count {
                let r = start_row + dr * row_step;
                for dc in 0..col_count {
                    let c = start_col + dc * col_step;
                    if grid.in_bounds(c, r) && seen.insert((c, r)) {
                        out.push((c, r));
                    }
                }
            }
        }
    }
}

fn pick_free_cell(
    candidates: &[(i32, i32)],
    grid: &DesktopGrid,
    occupied: &mut HashSet<(i32, i32)>,
) -> (i32, i32) {
    for &cell in candidates {
        if occupied.insert(cell) {
            return cell;
        }
    }
    for c in 0..grid.cols {
        for r in 0..grid.rows {
            if occupied.insert((c, r)) {
                return (c, r);
            }
        }
    }
    (0, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{IconKind, Rect};

    fn sample_metrics() -> DesktopMetrics {
        DesktopMetrics {
            work_area: Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            },
            monitor_area: Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            dpi: 96,
            spacing: Point { x: 80, y: 100 },
            auto_arrange: false,
            snap_to_grid: true,
            display_key: "1920x1080_work1920x1040_dpi96".into(),
            desktop_dirs: vec![],
        }
    }

    fn mk_icon(id: &str, name: &str, kind: IconKind, ext: Option<&str>, pos: Point) -> DesktopIcon {
        DesktopIcon {
            id: id.into(),
            display_name: name.into(),
            kind,
            extension: ext.map(String::from),
            modified_unix: Some(100),
            pos,
        }
    }

    #[test]
    fn full_layout_produces_unique_in_bounds_cells() {
        let cfg = Config::default();
        let metrics = sample_metrics();
        let mut icons = vec![
            mk_icon("::{PC}", "This PC", IconKind::Virtual, None, Point { x: 0, y: 5 }),
            mk_icon("::{BIN}", "Recycle Bin", IconKind::Virtual, None, Point { x: 0, y: 105 }),
            mk_icon("C:\\Desktop\\Docs", "Docs", IconKind::Folder, None, Point { x: 80, y: 5 }),
            mk_icon("C:\\Desktop\\report.pdf", "report.pdf", IconKind::File, Some("pdf"), Point { x: 80, y: 105 }),
            mk_icon("C:\\Desktop\\temp.bin", "temp.bin", IconKind::File, Some("bin"), Point { x: 160, y: 5 }),
        ];
        for i in 0..35 {
            icons.push(mk_icon(
                &format!("C:\\Desktop\\app{i}.lnk"),
                &format!("App {i}"),
                IconKind::Shortcut,
                Some("lnk"),
                Point { x: 0, y: 5 },
            ));
        }

        let plan = compute_full_layout(&cfg, &metrics, &icons);
        assert_eq!(plan.moves.len(), icons.len());

        let mut used = HashSet::new();
        for m in &plan.moves {
            assert!(plan.grid.in_bounds(m.cell.0, m.cell.1), "out of bounds: {:?}", m);
            assert!(used.insert(m.cell), "duplicate cell {:?} for {}", m.cell, m.display_name);
        }
    }

    #[test]
    fn new_arrivals_land_in_bottom_center_zone() {
        let cfg = Config::default();
        let metrics = sample_metrics();
        let icons = vec![
            mk_icon("C:\\Desktop\\old.pdf", "old.pdf", IconKind::File, Some("pdf"), Point { x: 1840, y: 5 }),
            mk_icon("C:\\Desktop\\brand_new.zip", "brand_new.zip", IconKind::File, Some("zip"), Point { x: 0, y: 5 }),
        ];
        let mut new_ids = HashSet::new();
        new_ids.insert(normalize_id("C:\\Desktop\\brand_new.zip"));

        let plan = compute_new_arrivals_layout(&cfg, &metrics, &icons, &new_ids);
        assert_eq!(plan.moves.len(), 1);
        assert_eq!(plan.moves[0].zone, "new-files");
        assert!(is_in_new_files_zone(
            plan.moves[0].cell,
            &cfg.new_files,
            &plan.grid,
            &cfg
        ));
    }
}
