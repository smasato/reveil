//! Wall-clock positions are fractions of a local day. Reserve a line for a
//! short entry's label without adding those pixels to its measured duration.

use super::Day;
use std::ops::Range;

#[derive(Clone, Copy)]
pub(super) struct Zoom(usize);

impl Default for Zoom {
    fn default() -> Self {
        Self(1)
    }
}

impl Zoom {
    /// Pixels per hour and the number of evenly spaced groups per hour
    /// when even side-by-side labels won't fit.
    const LEVELS: [(u32, u32); 4] = [(60, 2), (90, 4), (120, 6), (180, 6)];

    pub fn height(self) -> u32 {
        Self::LEVELS[self.0].0 * 24
    }

    pub fn can_step(self, closer: bool) -> bool {
        if closer {
            self.0 + 1 < Self::LEVELS.len()
        } else {
            self.0 > 0
        }
    }

    pub fn step(&mut self, closer: bool) {
        if self.can_step(closer) {
            self.0 = self.0.saturating_add_signed(if closer { 1 } else { -1 });
        }
    }

    fn line(self) -> f64 {
        19. / f64::from(self.height())
    }
}

pub(super) struct Block {
    pub rows: Range<usize>,
    pub top: f64,
    pub bottom: f64,
}

/// Reclaim the whole column as soon as an overlap ends.
pub(super) struct Band {
    pub top: f64,
    pub bottom: f64,
    pub lanes: Vec<Vec<Block>>,
}

impl Day {
    pub(super) fn bands(&self, zoom: Zoom, limit: usize) -> Vec<Band> {
        let mut bands = Vec::<Band>::new();
        let groups = f64::from(Zoom::LEVELS[zoom.0].1 * 24);
        let mut i = 0;
        while i < self.visible.len() {
            let slice = self.at(i).slice;
            let top = slice.top.min(1. - zoom.line());
            let mut bottom = slice.bottom.max(top + zoom.line());
            // Align dense groups to the clock rather than a rolling window
            // that shifts the entire day when one occurrence disappears.
            let until = ((slice.top * groups).floor() + 1.) / groups;
            let mut end = i + 1;
            if i + limit < self.visible.len()
                && self.at(i + limit).slice.top < until.min(top + zoom.line())
            {
                end += limit;
                while end < self.visible.len() && self.at(end).slice.top < until {
                    end += 1;
                }
                bottom = until.max(top + zoom.line());
            }
            if bands.last().is_none_or(|band| band.bottom <= top) {
                bands.push(Band {
                    top,
                    bottom,
                    lanes: Vec::new(),
                });
            }
            let band = bands.last_mut().unwrap();
            band.bottom = band.bottom.max(bottom);
            let block = Block {
                rows: i..end,
                top,
                bottom,
            };
            if let Some(lane) = band
                .lanes
                .iter_mut()
                .find(|lane| lane.last().unwrap().bottom <= top)
            {
                lane.push(block);
            } else if band.lanes.len() < limit {
                band.lanes.push(vec![block]);
            } else {
                // The last emitted block ends at row i, even if a previous
                // lane was reused. Merge contiguous rows, never other lanes.
                let last = band
                    .lanes
                    .iter_mut()
                    .map(|lane| lane.last_mut().unwrap())
                    .find(|block| block.rows.end == i)
                    .unwrap();
                last.rows.end = end;
                last.bottom = last.bottom.max(bottom);
            }
            i = end;
        }
        bands
    }
}
