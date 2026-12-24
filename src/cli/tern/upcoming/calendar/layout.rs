//! Reserve a line for a short entry's label without adding those pixels to
//! its measured duration. Positions are fractions of the displayed window.

use super::Entry;
use serde::{Deserialize, Serialize};
use std::ops::Range;

pub(super) const LABEL_PX: u32 = 24;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Zoom {
    Fit,
    Pct67,
    #[default]
    Pct100,
    Pct133,
    Pct200,
    Pct300,
    Pct400,
    Pct600,
}

impl Zoom {
    pub const ALL: [Self; 8] = [
        Self::Fit,
        Self::Pct67,
        Self::Pct100,
        Self::Pct133,
        Self::Pct200,
        Self::Pct300,
        Self::Pct400,
        Self::Pct600,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Fit => "Fit day",
            Self::Pct67 => "67%",
            Self::Pct100 => "100%",
            Self::Pct133 => "133%",
            Self::Pct200 => "200%",
            Self::Pct300 => "300%",
            Self::Pct400 => "400%",
            Self::Pct600 => "600%",
        }
    }

    pub fn can_step(self, closer: bool) -> bool {
        if closer {
            self as usize + 1 < Self::ALL.len()
        } else {
            self != Self::Fit
        }
    }

    pub fn step(&mut self, closer: bool) {
        if self.can_step(closer) {
            let i = *self as usize;
            *self = Self::ALL[if closer { i + 1 } else { i - 1 }];
        }
    }

    pub fn scale(self, start: u32, end: u32, fit_px: u32) -> Scale {
        let minutes = end - start;
        let pixels = |per_hour: u32| (per_hour * minutes).div_ceil(60).max(LABEL_PX);
        // Height in pixels, axis tick and dense group sizes in minutes.
        let (height, tick, group) = match self {
            Self::Fit => (fit_px, 120, 120),
            Self::Pct67 => (pixels(60), 30, 30),
            Self::Pct100 => (pixels(90), 30, 15),
            Self::Pct133 => (pixels(120), 15, 10),
            Self::Pct200 => (pixels(180), 15, 10),
            Self::Pct300 => (pixels(270), 10, 5),
            Self::Pct400 => (pixels(360), 5, 5),
            Self::Pct600 => (pixels(540), 5, 2),
        };
        Scale {
            height,
            tick,
            start,
            minutes,
            group,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Scale {
    pub height: u32,
    pub tick: u32,
    start: u32,
    minutes: u32,
    group: u32,
}

pub(super) struct Block {
    /// Positions among the entries that were laid out.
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

/// Entries of a day to lay out side by side: all that match, or those of one
/// machine. `visible` holds their indices in wall-clock order.
#[derive(Clone, Copy)]
pub(super) struct Rows<'a> {
    pub entries: &'a [Entry],
    pub visible: &'a [usize],
}

impl<'a> Rows<'a> {
    pub fn at(self, index: usize) -> &'a Entry {
        &self.entries[self.visible[index]]
    }

    pub fn bands(self, scale: Scale, limit: usize) -> Vec<Band> {
        let mut bands = Vec::<Band>::new();
        let limit = limit.max(1);
        let line = f64::from(LABEL_PX) / f64::from(scale.height.max(LABEL_PX));
        let start = f64::from(scale.start);
        let minutes = f64::from(scale.minutes);
        // Allow for normalization roundoff at exact clock boundaries.
        let wall_minute = |top: f64| top.mul_add(minutes, start) + 1e-12;
        let len = self.visible.len();
        let mut i = 0;
        while i < len {
            let slice = self.at(i).slice;
            let top = slice.top.min(1. - line);
            let line_end = (top + line).min(1.);
            let mut bottom = slice.bottom.max(line_end);
            let mut end = i + 1;
            if limit < len - i {
                let next = self.at(i + limit).slice.top;
                if next < line_end {
                    // Group to the next wall-clock boundary, not the next
                    // multiple of the group size from the window's start.
                    let group = scale.group;
                    let until = f64::from((wall_minute(slice.top) as u32 / group + 1) * group);
                    if wall_minute(next) < until {
                        let mut group_end = ((until - start) / minutes).min(1.);
                        end = i + limit + 1;
                        while end < len {
                            let top = self.at(end).slice.top;
                            if wall_minute(top) >= until {
                                // Exact clock boundaries can round slightly
                                // differently when normalized by the caller.
                                group_end = group_end.min(top);
                                break;
                            }
                            end += 1;
                        }
                        bottom = group_end.max(line_end);
                    }
                }
            }

            if bands.last().is_none_or(|band| band.bottom <= top) {
                bands.push(Band {
                    top,
                    bottom,
                    lanes: Vec::new(),
                });
            }
            let band = bands.last_mut().unwrap();
            let block = Block {
                rows: i..end,
                top,
                bottom,
            };
            i = end;
            if let Some(lane) = band
                .lanes
                .iter_mut()
                .find(|lane| lane.last().unwrap().bottom <= top)
            {
                lane.push(block);
            } else if band.lanes.len() < limit {
                band.lanes.push(vec![block]);
            } else {
                // Merge only contiguous rows. Keep the footprint so a chain
                // of short overlaps cannot swallow the rest of the column.
                let last = band
                    .lanes
                    .iter_mut()
                    .map(|lane| lane.last_mut().unwrap())
                    .find(|last| last.rows.end == block.rows.start)
                    .unwrap();
                last.rows.end = end;
                continue;
            }
            band.bottom = band.bottom.max(bottom);
        }
        bands
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Day, Entry, Kind, Origin, Slice, Source};
    use super::*;
    use chrono::{DateTime, Utc};
    use std::rc::Rc;

    fn markers(positions: impl IntoIterator<Item = f64>) -> Day {
        let source = Rc::new(Source {
            task: "check".into(),
            repo: "/repo".into(),
            worker: None,
            kind: Kind::Plan {
                origin: Origin::Regular,
                reason: None,
                estimate: None,
                prefers: false,
            },
        });
        let at = DateTime::<Utc>::UNIX_EPOCH;
        let entries: Vec<_> = positions
            .into_iter()
            .enumerate()
            .map(|(i, top)| Entry {
                id: i.to_string(),
                source: Rc::clone(&source),
                at,
                slice: Slice {
                    date: at.date_naive(),
                    start: at,
                    end: at,
                    top,
                    bottom: top,
                },
            })
            .collect();
        let visible = (0..entries.len()).collect();
        Day { entries, visible }
    }

    fn rows(bands: &[Band]) -> Vec<Range<usize>> {
        let mut rows: Vec<_> = bands
            .iter()
            .flat_map(|band| band.lanes.iter().flatten())
            .map(|block| block.rows.clone())
            .collect();
        rows.sort_unstable_by_key(|range| range.start);
        rows
    }

    #[test]
    fn zoom_steps_through_window_scales() {
        let mut zoom = Zoom::default();
        assert_eq!(zoom.label(), "100%");
        assert_eq!(zoom.scale(401, 418, 853).height, 26);
        zoom.step(false);
        zoom.step(false);
        assert!(!zoom.can_step(false));

        for (level, (label, height, tick)) in Zoom::ALL.into_iter().zip([
            ("Fit day", 853, 120),
            ("67%", 1440, 30),
            ("100%", 2160, 30),
            ("133%", 2880, 15),
            ("200%", 4320, 15),
            ("300%", 6480, 10),
            ("400%", 8640, 5),
            ("600%", 12960, 5),
        ]) {
            assert_eq!(zoom, level);
            assert_eq!(zoom.label(), label);
            let scale = zoom.scale(0, 1440, 853);
            assert_eq!((scale.height, scale.tick), (height, tick));
            zoom.step(true);
        }
        assert!(!zoom.can_step(true));

        let saved = serde_json::to_string(&zoom).unwrap();
        assert_eq!(serde_json::from_str::<Zoom>(&saved).unwrap(), zoom);
        assert!(serde_json::from_str::<Zoom>(r#""unknown""#).is_err());
    }

    #[test]
    fn custom_window_groups_end_at_wall_clock_boundaries() {
        let (start, end) = (461, 517);
        let fraction = |minute| f64::from(minute) / 1440.;
        let position =
            |minute| (fraction(minute) - fraction(start)) / (fraction(end) - fraction(start));
        let day = markers((start..510).map(position));
        let bands = day
            .rows(&day.visible)
            .bands(Zoom::Pct200.scale(start, end, 0), 1);
        assert_eq!(rows(&bands), [0..9, 9..19, 19..29, 29..39, 39..49]);
    }

    #[test]
    fn high_zoom_keeps_distinct_clock_groups_and_readable_heights() {
        let day = markers((0..60).flat_map(|minute| [f64::from(minute) / 60.; 2]));
        for (zoom, group) in [(Zoom::Pct300, 5), (Zoom::Pct400, 5), (Zoom::Pct600, 2)] {
            let scale = zoom.scale(0, 60, 0);
            let bands = day.rows(&day.visible).bands(scale, 2);
            let group_rows = group * 2;
            assert!(
                rows(&bands)
                    .into_iter()
                    .eq((0..120).step_by(group_rows).map(|i| i..i + group_rows))
            );
            for block in bands.iter().flat_map(|band| band.lanes.iter().flatten()) {
                assert!(
                    (block.bottom - block.top) * f64::from(scale.height)
                        >= f64::from(LABEL_PX) - 1e-12
                );
                assert!(block.top >= 0. && block.bottom <= 1.);
            }
        }
    }

    #[test]
    fn a_single_lane_does_not_turn_tight_overlaps_into_a_daylong_block() {
        let day = markers((0..60).map(|minute| f64::from(minute) / 60.));
        let scale = Zoom::Pct600.scale(0, 60, 0);
        let bands = day.rows(&day.visible).bands(scale, 1);
        assert!(bands.iter().all(|band| band.lanes.len() == 1));
        assert!(bands.windows(2).all(|pair| pair[0].bottom <= pair[1].top));
        assert!(rows(&bands).into_iter().flatten().eq(0..60));
        assert!(bands.iter().all(|band| {
            (band.bottom - band.top) * f64::from(scale.height) <= f64::from(LABEL_PX) + 1e-12
        }));
    }

    #[test]
    fn a_marker_near_the_window_end_keeps_a_label_inside_the_grid() {
        let position = 0.99;
        let scale = Zoom::default().scale(480, 540, 0);
        let day = markers([position]);
        let bands = day.rows(&day.visible).bands(scale, 1);
        let block = &bands[0].lanes[0][0];
        assert_eq!(block.bottom, 1.);
        assert!(block.top < position);
        assert!(((block.bottom - block.top) * f64::from(scale.height) - 24.).abs() < 1e-12);
    }

    #[test]
    fn overlapping_marker_targets_use_separate_lanes() {
        let scale = Zoom::Pct100.scale(0, 60, 0);
        let day = markers([0., 0.25]);
        let bands = day.rows(&day.visible).bands(scale, 2);
        let [band] = bands.as_slice() else {
            panic!("targets less than 24 pixels apart must share a band");
        };
        let [left, right] = band.lanes.as_slice() else {
            panic!("overlapping targets must occupy separate lanes");
        };
        assert_eq!((left[0].rows.clone(), right[0].rows.clone()), (0..1, 1..2));
    }

    #[test]
    fn a_one_minute_window_still_has_space_for_its_card() {
        let scale = Zoom::Pct67.scale(1439, 1440, 0);
        let day = markers([0.5]);
        let bands = day.rows(&day.visible).bands(scale, 1);
        let block = &bands[0].lanes[0][0];
        assert!((block.bottom - block.top) * f64::from(scale.height) >= f64::from(LABEL_PX));
        assert_eq!((block.top, block.bottom), (0., 1.));
    }

    #[test]
    fn fit_can_use_the_whole_window_for_a_label_without_spilling_outside_it() {
        let day = markers([0., 0.1, 0.5, 0.99]);
        for fit_px in [0, 8] {
            let scale = Zoom::Fit.scale(482, 491, fit_px);
            assert_eq!(scale.height, fit_px);
            let bands = day.rows(&day.visible).bands(scale, 1);
            assert_eq!(bands.len(), 1);
            assert_eq!(bands[0].lanes.len(), 1);
            assert_eq!((bands[0].top, bands[0].bottom), (0., 1.));
            assert_eq!(bands[0].lanes[0].len(), 1);
            assert_eq!(bands[0].lanes[0][0].rows, 0..4);
        }
    }
}
