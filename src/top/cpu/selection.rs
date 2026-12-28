// Keyboard cursor movement for the per-CPU views.
//
// The cursor is identified by CPU id, never by screen position. Layout helpers
// only convert a directional key press into the next CPU id; sorting, paging,
// view switches and terminal resizes therefore keep pointing at the same CPU.

use std::collections::BTreeMap;

use super::collector::CpuUsage;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuDirection {
    Up,
    Down,
    Left,
    Right,
}

/// Number of rows and columns in one page of the numeric CPU grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridShape {
    pub rows: usize,
    pub cols: usize,
}

impl GridShape {
    pub fn new(rows: usize, cols: usize) -> Self {
        Self {
            rows: rows.max(1),
            cols: cols.max(1),
        }
    }

    pub fn per_page(self) -> usize {
        self.rows.saturating_mul(self.cols).max(1)
    }
}

pub fn grid_move(index: usize, total: usize, shape: GridShape, dir: CpuDirection) -> usize {
    if total == 0 {
        return 0;
    }
    let index = index.min(total - 1);
    let per_page = shape.per_page();
    let page_start = (index / per_page) * per_page;
    let local = index - page_start;
    let row = local % shape.rows;
    let col = local / shape.rows;

    let target = match dir {
        CpuDirection::Up if row > 0 => index - 1,
        CpuDirection::Down if row + 1 < shape.rows && index + 1 < total => index + 1,
        CpuDirection::Left if col > 0 => page_start + (col - 1) * shape.rows + row,
        CpuDirection::Right if col + 1 < shape.cols => page_start + (col + 1) * shape.rows + row,
        _ => index,
    };

    if target < total && target / per_page == index / per_page {
        target
    } else {
        index
    }
}

pub fn page_move(index: usize, total: usize, per_page: usize, delta: isize) -> usize {
    if total == 0 {
        return 0;
    }
    let per_page = per_page.max(1);
    let index = index.min(total - 1);
    let pages = total.div_ceil(per_page);
    let page = (index / per_page) as isize + delta;
    let page = page.clamp(0, pages.saturating_sub(1) as isize) as usize;
    let local = index % per_page;
    let page_start = page * per_page;
    let page_end = (page_start + per_page).min(total);
    (page_start + local).min(page_end - 1)
}

/// One visual row of the topology heatmap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopologyRow {
    pub socket_id: usize,
    pub numa_id: usize,
    pub cpu_ids: Vec<usize>,
}

/// Group CPUs the same way the topology renderer lays them out.
pub fn topology_rows(usages: &[CpuUsage]) -> Vec<TopologyRow> {
    let mut grouped: BTreeMap<usize, BTreeMap<usize, Vec<usize>>> = BTreeMap::new();
    for usage in usages {
        if let Some(topo) = &usage.topology {
            grouped
                .entry(topo.socket_id)
                .or_default()
                .entry(topo.numa_node)
                .or_default()
                .push(usage.cpu_id);
        }
    }
    grouped
        .into_iter()
        .flat_map(|(socket_id, numas)| {
            numas
                .into_iter()
                .map(move |(numa_id, cpu_ids)| TopologyRow {
                    socket_id,
                    numa_id,
                    cpu_ids,
                })
        })
        .collect()
}

fn locate(rows: &[TopologyRow], cpu_id: usize) -> Option<(usize, usize)> {
    rows.iter().enumerate().find_map(|(row_idx, row)| {
        row.cpu_ids
            .iter()
            .position(|id| *id == cpu_id)
            .map(|col| (row_idx, col))
    })
}

pub fn topology_move(
    rows: &[TopologyRow],
    current: Option<usize>,
    dir: CpuDirection,
) -> Option<usize> {
    let first = rows.iter().find_map(|row| row.cpu_ids.first().copied())?;
    let Some((row_idx, col)) = current.and_then(|cpu| locate(rows, cpu)) else {
        return Some(first);
    };
    let row = &rows[row_idx];

    let target = match dir {
        CpuDirection::Left => row.cpu_ids[col.saturating_sub(1)],
        CpuDirection::Right => row.cpu_ids[(col + 1).min(row.cpu_ids.len() - 1)],
        CpuDirection::Up if row_idx > 0 => {
            let above = &rows[row_idx - 1];
            above.cpu_ids[col.min(above.cpu_ids.len() - 1)]
        }
        CpuDirection::Down if row_idx + 1 < rows.len() => {
            let below = &rows[row_idx + 1];
            below.cpu_ids[col.min(below.cpu_ids.len() - 1)]
        }
        _ => row.cpu_ids[col],
    };
    Some(target)
}

pub fn topology_first(rows: &[TopologyRow]) -> Option<usize> {
    rows.iter().find_map(|row| row.cpu_ids.first().copied())
}

pub fn topology_last(rows: &[TopologyRow]) -> Option<usize> {
    rows.iter()
        .rev()
        .find_map(|row| row.cpu_ids.last().copied())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::top::cpu::collector::CpuTopologyInfo;

    fn shape() -> GridShape {
        // Three rows, two columns: 0 1 2 | 3 4 5 per page.
        GridShape::new(3, 2)
    }

    #[test]
    fn grid_moves_within_columns_and_stops_at_edges() {
        let s = shape();
        assert_eq!(grid_move(0, 6, s, CpuDirection::Down), 1);
        assert_eq!(grid_move(1, 6, s, CpuDirection::Down), 2);
        assert_eq!(grid_move(2, 6, s, CpuDirection::Down), 2);
        assert_eq!(grid_move(0, 6, s, CpuDirection::Right), 3);
        assert_eq!(grid_move(4, 6, s, CpuDirection::Left), 1);
        assert_eq!(grid_move(3, 6, s, CpuDirection::Left), 0);
        assert_eq!(grid_move(0, 6, s, CpuDirection::Left), 0);
        assert_eq!(grid_move(5, 6, s, CpuDirection::Right), 5);
        assert_eq!(grid_move(1, 6, s, CpuDirection::Up), 0);
        assert_eq!(grid_move(0, 6, s, CpuDirection::Up), 0);
    }

    #[test]
    fn grid_does_not_jump_past_a_short_last_column() {
        let s = GridShape::new(3, 2);
        // Page has only four entries: 0 1 2 | 3.
        assert_eq!(grid_move(1, 4, s, CpuDirection::Right), 1);
        assert_eq!(grid_move(2, 4, s, CpuDirection::Right), 2);
        assert_eq!(grid_move(3, 4, s, CpuDirection::Down), 3);
        assert_eq!(grid_move(3, 4, s, CpuDirection::Right), 3);
    }

    #[test]
    fn page_move_keeps_the_position_inside_the_page() {
        assert_eq!(page_move(1, 10, 6, 1), 7);
        assert_eq!(page_move(5, 10, 6, 1), 9);
        assert_eq!(page_move(7, 10, 6, -1), 1);
        assert_eq!(page_move(0, 10, 6, -1), 0);
        assert_eq!(page_move(0, 0, 6, 1), 0);
    }

    fn cpu(cpu_id: usize, socket: usize, numa: usize) -> CpuUsage {
        CpuUsage {
            cpu_id,
            topology: Some(CpuTopologyInfo {
                socket_id: socket,
                core_id: cpu_id,
                numa_node: numa,
                online: true,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn topology_moves_within_and_between_numa_rows() {
        let usages = vec![
            cpu(0, 0, 0),
            cpu(1, 0, 0),
            cpu(2, 0, 0),
            cpu(4, 0, 1),
            cpu(5, 0, 1),
            cpu(8, 1, 2),
        ];
        let rows = topology_rows(&usages);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].cpu_ids, vec![0, 1, 2]);
        assert_eq!(rows[1].cpu_ids, vec![4, 5]);

        assert_eq!(topology_move(&rows, Some(0), CpuDirection::Right), Some(1));
        assert_eq!(topology_move(&rows, Some(2), CpuDirection::Right), Some(2));
        assert_eq!(topology_move(&rows, Some(1), CpuDirection::Down), Some(5));
        assert_eq!(topology_move(&rows, Some(1), CpuDirection::Up), Some(1));
        assert_eq!(topology_move(&rows, Some(4), CpuDirection::Right), Some(5));
        assert_eq!(topology_move(&rows, Some(5), CpuDirection::Down), Some(8));
        assert_eq!(topology_first(&rows), Some(0));
        assert_eq!(topology_last(&rows), Some(8));
    }

    #[test]
    fn topology_skips_cpus_without_topology_data() {
        let mut missing = cpu(3, 0, 0);
        missing.topology = None;
        let rows = topology_rows(&[cpu(0, 0, 0), missing]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cpu_ids, vec![0]);
    }
}
