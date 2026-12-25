use snaildock_domain::{MatrixLayoutMode, MatrixSplitRatios};

use super::state::MatrixSplitterAxis;
use crate::ui_kit::pick;

pub const MATRIX_SPLITTER_THICKNESS_BASE: f32 = 10.0;
pub const THREE_COL_MIN_WIDTH_PT: f32 = 1680.0;
pub const TWO_COL_MIN_WIDTH_PT: f32 = 760.0;
const SNAP_EPS: f32 = 0.015;

type L = MatrixLayoutMode;
type A = MatrixSplitterAxis;
type D = MatrixFocusDirection;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatrixFocusDirection {
    Left,
    Right,
    Up,
    Down,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedMatrixLayout {
    pub effective_mode: MatrixLayoutMode,
    pub max_visible_panes: usize,
    pub degraded: bool,
}

pub fn resolve_live_matrix_layout(req: MatrixLayoutMode, w: f32, n: usize) -> ResolvedMatrixLayout {
    let d = match req {
        L::Auto if n <= 2 => L::SplitHorizontal,
        L::Auto if n == 3 && w >= THREE_COL_MIN_WIDTH_PT => L::ThreeColumns,
        L::Auto if n == 3 => L::MainLeftTwoRight,
        L::Auto => L::Grid2x2,
        other => other,
    };
    let (m, p, deg) = match d {
        _ if w < TWO_COL_MIN_WIDTH_PT && n <= 1 => (L::SplitHorizontal, 1, false),
        _ if w < TWO_COL_MIN_WIDTH_PT => (L::SplitVertical, 2, d != L::SplitVertical),
        L::ThreeColumns if w < THREE_COL_MIN_WIDTH_PT => (L::MainLeftTwoRight, 3, true),
        L::SplitHorizontal | L::SplitVertical => (d, 2, false),
        L::MainLeftTwoRight | L::ThreeColumns => (d, 3, false),
        L::Grid2x2 | L::Auto => (L::Grid2x2, 4, false),
    };
    ResolvedMatrixLayout {
        effective_mode: m,
        max_visible_panes: p,
        degraded: deg,
    }
}

pub fn matrix_neighbor_slot(
    mode: MatrixLayoutMode,
    n: usize,
    slot: usize,
    dir: MatrixFocusDirection,
) -> usize {
    let (last, cur) = (n.saturating_sub(1), slot.min(n.saturating_sub(1)));
    let sh = matches!(mode, L::SplitHorizontal | L::ThreeColumns);
    let sv = mode == L::SplitVertical;
    let next = match (mode, dir) {
        _ if n <= 1 => 0,
        _ if (sh && dir == D::Left) || (sv && dir == D::Up) => cur.saturating_sub(1),
        _ if (sh && dir == D::Right) || (sv && dir == D::Down) => cur.saturating_add(1),
        (L::MainLeftTwoRight, D::Right) if cur == 0 => 1,
        (L::MainLeftTwoRight, D::Left) if cur == 1 || cur == 2 => 0,
        (L::MainLeftTwoRight, D::Down) if cur == 1 => 2,
        (L::MainLeftTwoRight, D::Up) if cur == 2 => 1,
        (L::Grid2x2 | L::Auto, _) => {
            let (r, c) = (cur / 2, cur % 2);
            let i = [r * 2, r * 2 + 1, r.saturating_sub(1) * 2 + c, 2 + c][dir as usize];
            pick(i < n, i, cur)
        }
        _ => cur,
    };
    next.min(last)
}

fn ratio_slot(r: &mut MatrixSplitRatios, axis: A, n3: usize) -> &mut f32 {
    match axis {
        A::SplitHorizontal => &mut r.split_h,
        A::SplitVertical => &mut r.split_v,
        A::MainLeftCol => &mut r.main_left_col,
        A::MainLeftRightRow => &mut r.main_left_right_row,
        A::ThreeColFirst if n3 <= 2 => &mut r.split_h,
        A::ThreeColFirst => &mut r.three_col_first,
        A::ThreeColSecond => &mut r.three_col_second,
        A::GridRow => &mut r.grid_row,
        A::GridTopCol => &mut r.grid_top_col,
        A::GridBottomCol => &mut r.grid_bottom_col,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn apply_matrix_splitter_drag(
    r: &mut MatrixSplitRatios,
    axis: MatrixSplitterAxis,
    n3: usize,
    ox: f32,
    oy: f32,
    w: f32,
    h: f32,
    sp: f32,
    mx: f32,
    my: f32,
) {
    type R = MatrixSplitRatios;
    *r = r.sanitized();
    let (min, max, sp) = (R::MIN_RATIO, R::MAX_RATIO, sp.max(0.0));
    let r1 = |m: f32, o: f32, d: f32| ((m - o - sp * 0.5) / (d - sp).max(1.0)).clamp(min, max);
    let r3 =
        |k: f32, lo: f32, hi: f32| ((mx - ox - sp * k) / (w - 2.0 * sp).max(1.0)).clamp(lo, hi);
    let snap = |v: f32, o: f32| pick((v - o).abs() <= SNAP_EPS, o, v);
    let val = match axis {
        A::SplitVertical | A::MainLeftRightRow | A::GridRow => r1(my, oy, h),
        A::ThreeColFirst if n3 > 2 => r3(0.5, min, (r.three_col_second - min).max(min)),
        A::ThreeColSecond => r3(1.5, (r.three_col_first + min).min(max), max),
        A::GridTopCol => snap(r1(mx, ox, w), r.grid_bottom_col),
        A::GridBottomCol => snap(r1(mx, ox, w), r.grid_top_col),
        _ => r1(mx, ox, w),
    };
    *ratio_slot(r, axis, n3) = val;
}

pub fn reset_matrix_splitter(r: &mut MatrixSplitRatios, axis: MatrixSplitterAxis, n3: usize) {
    let mut d = MatrixSplitRatios::default();
    if axis == A::ThreeColSecond || (axis == A::ThreeColFirst && n3 > 2) {
        (r.three_col_first, r.three_col_second) = (d.three_col_first, d.three_col_second);
    } else {
        *ratio_slot(r, axis, n3) = *ratio_slot(&mut d, axis, n3);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_matrix_layout_degradation_neighbors_and_splitters() {
        for (m, w, c, exp) in [
            (L::ThreeColumns, 1440.0, 3, (true, L::MainLeftTwoRight, 3)),
            (L::ThreeColumns, 1720.0, 3, (false, L::ThreeColumns, 3)),
            (L::Auto, 1440.0, 4, (false, L::Grid2x2, 4)),
            (L::Grid2x2, 620.0, 4, (true, L::SplitVertical, 2)),
        ] {
            let r = resolve_live_matrix_layout(m, w, c);
            assert_eq!((r.degraded, r.effective_mode, r.max_visible_panes), exp);
        }
        for (m, n, s, d, exp) in [
            (L::Grid2x2, 4, 0, D::Right, 1),
            (L::Grid2x2, 4, 0, D::Down, 2),
            (L::Grid2x2, 4, 3, D::Left, 2),
            (L::Grid2x2, 4, 3, D::Up, 1),
            (L::MainLeftTwoRight, 3, 0, D::Right, 1),
            (L::MainLeftTwoRight, 3, 1, D::Down, 2),
            (L::MainLeftTwoRight, 3, 2, D::Left, 0),
        ] {
            assert_eq!(matrix_neighbor_slot(m, n, s, d), exp);
        }
        let mut r = MatrixSplitRatios::default();
        let eq = |a: f32, b: f32| (a - b).abs() < 1e-4;
        let drag = |r: &mut _, a, n, b: [f32; 4], x, y| {
            apply_matrix_splitter_drag(r, a, n, b[0], b[1], b[2], b[3], 10.0, x, y);
        };
        let s1 = [100.0, 50.0, 1010.0, 810.0];
        let s0 = [0.0, 0.0, 1010.0, 810.0];
        let s2 = [0.0, 0.0, 1020.0, 800.0];
        for (a, n, b, mx, my) in [
            (A::MainLeftCol, 3, s1, 705.0, 200.0),
            (A::MainLeftRightRow, 3, s1, 705.0, 255.0),
            (A::SplitHorizontal, 2, s0, -500.0, 0.0),
            (A::SplitVertical, 2, s0, 0.0, 9999.0),
            (A::ThreeColFirst, 3, s2, 900.0, 0.0),
            (A::GridTopCol, 4, s0, 355.0, 0.0),
        ] {
            drag(&mut r, a, n, b, mx, my);
        }
        assert!(eq(r.main_left_col, 0.60) && eq(r.main_left_right_row, 0.25));
        assert!(eq(r.split_h, 0.15) && eq(r.split_v, 0.85));
        assert!(eq(r.three_col_first, 2.0 / 3.0 - 0.15));
        assert!(eq(r.grid_top_col, 0.35) && eq(r.grid_bottom_col, 0.50));
        drag(&mut r, A::GridBottomCol, 4, s0, 365.0, 0.0);
        assert!(eq(r.grid_bottom_col, 0.35));
        reset_matrix_splitter(&mut r, A::MainLeftCol, 3);
        reset_matrix_splitter(&mut r, A::ThreeColFirst, 3);
        assert!(eq(r.main_left_col, 0.5) && eq(r.three_col_first, 1.0 / 3.0));
        assert!(eq(r.three_col_second, 2.0 / 3.0));
        let mut b = MatrixSplitRatios::default();
        (b.split_h, b.three_col_first, b.three_col_second) = (f32::NAN, 0.9, 0.1);
        let b = b.sanitized();
        assert!(eq(b.split_h, 0.5) && b.three_col_second >= b.three_col_first + 0.15 - 1e-5);
    }
}
