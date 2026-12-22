//! Equal, row-major cells. The trailing cells (and any remainder of a point
//! division) stay empty instead of changing the size of the other windows.

use super::Rect;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Grid {
    pub(crate) columns: usize,
}

impl Grid {
    pub(crate) fn for_count(count: usize) -> Self {
        let root = count.isqrt();
        Self {
            columns: (root + usize::from(root * root < count)).max(1),
        }
    }

    /// Keep the usual shape if it fits. Otherwise try the nearest column count
    /// that can give every tile the largest observed minimum width and height.
    /// A workspace with three or more windows must not become a single row.
    pub(crate) fn fitting(count: usize, output: Rect, minimum: (i32, i32)) -> Option<Self> {
        let preferred = Self::for_count(count);
        let fits = |columns: usize| {
            let rows = count.div_ceil(columns).max(1);
            output.width / extent_count(columns) >= minimum.0
                && output.height / extent_count(rows) >= minimum.1
        };
        if count <= 1 || fits(preferred.columns) {
            return Some(preferred);
        }
        let max_columns = if count >= 3 { count - 1 } else { count };
        (1..=max_columns)
            .filter(|&columns| fits(columns))
            .min_by_key(|&columns| {
                (
                    columns == 1,
                    columns.abs_diff(preferred.columns),
                    count.div_ceil(columns) * columns - count,
                )
            })
            .map(|columns| Self { columns })
    }

    pub(crate) fn cells(self, count: usize, output: Rect) -> impl Iterator<Item = Rect> {
        let width = output.width / extent_count(self.columns);
        let height = output.height / extent_count(count.div_ceil(self.columns).max(1));
        (0..count).map(move |index| Rect {
            x: output.x + (index % self.columns) as i32 * width,
            y: output.y + (index / self.columns) as i32 * height,
            width,
            height,
        })
    }
}

fn extent_count(value: usize) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

/// The default equal grid for `count` windows, in row-major order. Pass the
/// layout canvas when applying [`crate::spacing::Spacing`] afterward.
pub fn grid_cells(output: Rect, count: usize) -> impl Iterator<Item = Rect> {
    Grid::for_count(count).cells(count, output)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTPUT: Rect = Rect {
        x: -1203,
        y: 29,
        width: 1203,
        height: 803,
    };

    #[test]
    fn grid_uses_equal_cells_even_when_dimensions_do_not_divide_or_a_row_is_short() {
        assert_eq!(grid_cells(OUTPUT, 0).count(), 0);
        assert_eq!(grid_cells(OUTPUT, 1).collect::<Vec<_>>(), [OUTPUT]);
        let four: Vec<_> = grid_cells(OUTPUT, 4).collect();
        assert!(
            four.iter()
                .all(|cell| (cell.width, cell.height) == (601, 401))
        );
        assert_eq!((four[3].x, four[3].y), (-602, 430));
        let five: Vec<_> = grid_cells(OUTPUT, 5).collect();
        assert!(
            five.iter()
                .all(|cell| (cell.width, cell.height) == (401, 401))
        );
        assert_eq!((five[4].x, five[4].y), (-802, 430));
    }

    #[test]
    fn grid_can_change_shape_to_keep_equal_cells_above_known_minimums() {
        assert_eq!(
            Grid::fitting(4, OUTPUT, (850, 150)),
            Some(Grid { columns: 1 })
        );
        assert_eq!(Grid::fitting(4, OUTPUT, (200, 500)), None);
        assert_eq!(Grid::fitting(4, OUTPUT, (850, 500)), None);
    }
}
