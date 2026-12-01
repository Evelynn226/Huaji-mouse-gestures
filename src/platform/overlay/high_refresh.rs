//! Incremental, demand-allocated layered windows. Tiles partition physical
//! pixels; the original capsules are rasterized into each tile without clipping
//! their endpoints, so caps, antialiasing and shadows also match at tile edges.

use std::collections::{btree_map::Entry, BTreeMap};
use std::time::Duration;

use super::{Bounds, Frame, Layer, Point, Stroke, WindowClass};

const TILE_SIDE: i32 = 256;
const MAX_TILES: usize = 64; // At most 16 MiB in our DIBs, plus the compositor's copies.
const MAX_APPEND_TILES: usize = 8; // At most 2 MiB of upload per incremental frame.
const MAX_REBUILD_TILES: usize = 48; // At most 12 MiB on cold start/point compaction.
const MAX_PLAN_VISITS: usize = 8192;
const MAX_APPEND_RASTER: usize = 300_000;
const MAX_REBUILD_RASTER: usize = 1_000_000;
const STANDARD_PERIOD: Duration = Duration::from_nanos(16_666_667);

type Key = (i32, i32);
type Segment = (Point, Point);

#[derive(Clone, Copy, PartialEq)]
struct Style {
    stroke: Stroke,
    alpha: u8,
    screen: Bounds,
}

#[derive(Default)]
pub(super) struct Tiles {
    layers: BTreeMap<Key, Layer>,
    path: Vec<Point>,
    style: Option<Style>,
    fallback: bool,
}

impl Tiles {
    pub(super) fn reset(&mut self) {
        self.layers.clear();
        self.path.clear();
        self.style = None;
        self.fallback = false;
    }

    pub(super) fn interval(&self, display_period: Duration) -> Duration {
        if self.fallback {
            display_period.max(STANDARD_PERIOD)
        } else {
            display_period
        }
    }

    pub(super) fn show(
        &mut self,
        class: &WindowClass,
        path: &[Point],
        stroke: Stroke,
        alpha: u8,
        screen: Bounds,
    ) -> bool {
        if self.fallback {
            return false;
        }
        if self
            .try_show(
                class,
                path,
                Style {
                    stroke,
                    alpha,
                    screen,
                },
            )
            .is_none()
        {
            // Don't repeatedly allocate and retry on a complex gesture, and
            // never leave both a partial tile path and the standard path up.
            self.reset();
            self.fallback = true;
            return false;
        }
        true
    }

    fn try_show(&mut self, class: &WindowClass, path: &[Point], style: Style) -> Option<()> {
        let previous = prefix_len(&self.path, self.style, path, style);
        let plan = Plan::new(path, previous, style)?;
        if previous == 0 {
            // A style/screen change or controller point compaction can erase
            // pixels. Drop stale tiles, then clear and redraw retained tiles.
            self.layers.retain(|key, _| plan.jobs.contains_key(key));
        } else {
            let added = plan
                .jobs
                .keys()
                .filter(|key| !self.layers.contains_key(key))
                .count();
            if self.layers.len() + added > MAX_TILES {
                return None;
            }
        }
        for (key, job) in plan.jobs {
            let (layer, fresh) = match self.layers.entry(key) {
                Entry::Occupied(entry) => (entry.into_mut(), false),
                Entry::Vacant(entry) => (entry.insert(Layer::new(class).ok()?), true),
            };
            let clear = previous == 0 || fresh;
            if !layer.paint_if_changed(job.bounds, style.alpha, |frame| {
                job.draw(frame, &style.stroke, clear)
            }) {
                return None;
            }
        }
        self.path.truncate(previous);
        self.path.extend_from_slice(&path[previous..]);
        self.style = Some(style);
        Some(())
    }
}

fn prefix_len(old: &[Point], old_style: Option<Style>, path: &[Point], style: Style) -> usize {
    if old_style == Some(style) && path.starts_with(old) {
        old.len()
    } else {
        0
    }
}

struct Job {
    bounds: Bounds,
    segments: Vec<Segment>,
}

impl Job {
    fn draw(&self, frame: &mut Frame<'_>, stroke: &Stroke, clear: bool) -> bool {
        if clear {
            frame.fill(0);
            for &(a, b) in &self.segments {
                stroke.draw(frame, a, b, self.bounds);
            }
            return true;
        }
        let mut changed = false;
        for &(a, b) in &self.segments {
            changed |= stroke.draw_capsule::<true>(frame, a, b, self.bounds);
        }
        changed
    }
}

struct Plan {
    jobs: BTreeMap<Key, Job>,
    remaining_visits: usize,
    remaining_raster: usize,
    max_tiles: usize,
}

impl Plan {
    fn new(path: &[Point], previous: usize, style: Style) -> Option<Self> {
        let append = previous != 0;
        let mut plan = Self {
            jobs: BTreeMap::new(),
            remaining_visits: MAX_PLAN_VISITS,
            remaining_raster: if append {
                MAX_APPEND_RASTER
            } else {
                MAX_REBUILD_RASTER
            },
            max_tiles: if append {
                MAX_APPEND_TILES
            } else {
                MAX_REBUILD_TILES
            },
        };
        if path.len() == 1 && !append {
            plan.add((path[0], path[0]), style)?;
        }
        for (i, pair) in path.windows(2).enumerate().skip(previous.saturating_sub(1)) {
            // A zero-length capsule is already covered by the preceding cap.
            if pair[0] != pair[1] || i == 0 {
                plan.add((pair[0], pair[1]), style)?;
            }
        }
        Some(plan)
    }

    fn add(&mut self, segment: Segment, style: Style) -> Option<()> {
        let (mut a, mut b) = segment;
        // The runtime supplies i32 screen coordinates (stored as f32). Keep
        // the planner's extrapolation well-conditioned for non-runtime inputs.
        if [a.x, a.y, b.x, b.y]
            .iter()
            .any(|x| !x.is_finite() || x.abs() > 2_147_483_648.0)
        {
            return None;
        }
        if a.y > b.y {
            std::mem::swap(&mut a, &mut b);
        }
        let (ax, ay, bx, by) = (
            f64::from(a.x),
            f64::from(a.y),
            f64::from(b.x),
            f64::from(b.y),
        );
        let (dx, dy) = (bx - ax, by - ay);
        let reach = style.stroke.reach;
        let extent = Bounds {
            left: (ax.min(bx) - reach).floor() as i32,
            top: (ay - reach).floor() as i32,
            right: (ax.max(bx) + reach).ceil() as i32,
            bottom: (by + reach).ceil() as i32,
        };
        let Some(extent) = extent.intersection(style.screen) else {
            return Some(());
        };
        // Limit candidate enumeration to a horizontal strip around the line in
        // each tile row, rather than visiting a diagonal's whole bounding box.
        // Refuse extreme virtual desktops that would need unbounded planning.
        let first = tile_index(extent.top);
        let last = tile_index(extent.bottom - 1);
        self.remaining_visits = self
            .remaining_visits
            .checked_sub((last - first + 1) as usize)?;
        let col_span = if dy > 0.0 {
            2.0 * reach * (1.0 + dx.abs() / dy)
        } else {
            dx.abs() + 2.0 * reach
        };
        for y in first..=last {
            let (top, bottom) = tile_limits(y);
            let (t0, t1) = if dy > 0.0 {
                (
                    ((f64::from(top) - reach - ay) / dy).clamp(0.0, 1.0),
                    ((f64::from(bottom) + reach - ay) / dy).clamp(0.0, 1.0),
                )
            } else {
                (0.0, 1.0)
            };
            let (x0, x1) = (ax + t0 * dx, ax + t1 * dx);
            let strip = Bounds {
                left: ((x0.min(x1) - reach).floor() as i32).max(extent.left),
                right: ((x0.max(x1) + reach).ceil() as i32).min(extent.right),
                top: top.max(extent.top),
                bottom: bottom.min(extent.bottom),
            };
            if !strip.is_nonempty() {
                continue;
            }
            let first = tile_index(strip.left);
            let last = tile_index(strip.right - 1);
            self.remaining_visits = self
                .remaining_visits
                .checked_sub((last - first + 1) as usize)?;
            for x in first..=last {
                let key = (x, y);
                let (left, right) = tile_limits(x);
                let bounds = Bounds {
                    left,
                    top,
                    right,
                    bottom,
                }
                .intersection(style.screen)?;
                let width = strip.right.min(bounds.right) - strip.left.max(bounds.left);
                let rows = strip.bottom - strip.top;
                // Upper bound on work: per-row capsule span (rounded outwards)
                // and row setup, including when a candidate tile has no pixels.
                let columns = width.min((col_span.ceil() + 2.0) as i32) as usize;
                self.remaining_raster = self
                    .remaining_raster
                    .checked_sub(rows as usize * (columns + 1))?;
                let full = self.jobs.len() == self.max_tiles;
                let job = match self.jobs.entry(key) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(_) if full => return None,
                    Entry::Vacant(entry) => entry.insert(Job {
                        bounds,
                        segments: Vec::new(),
                    }),
                };
                job.segments.push(segment);
            }
        }
        Some(())
    }
}

fn tile_index(pixel: i32) -> i32 {
    pixel.div_euclid(TILE_SIDE)
}

fn tile_limits(index: i32) -> (i32, i32) {
    let start = index * TILE_SIDE;
    (start, start.saturating_add(TILE_SIDE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Trail;

    fn style(screen: Bounds) -> Style {
        Style {
            stroke: Stroke::new(&Trail::default()),
            alpha: 170,
            screen,
        }
    }

    fn frame(pixels: &mut [u32], bounds: Bounds) -> Frame<'_> {
        let (width, height) = bounds.frame_size().unwrap();
        Frame {
            pixels,
            stride: width as usize,
            width: width as usize,
            height: height as usize,
        }
    }

    fn pixels(bounds: Bounds) -> Vec<u32> {
        let (width, height) = bounds.frame_size().unwrap();
        vec![0; (width * height) as usize]
    }

    type Surfaces = BTreeMap<Key, (Bounds, Vec<u32>)>;

    fn apply(surfaces: &mut Surfaces, plan: Plan, style: Style, rebuild: bool) {
        if rebuild {
            surfaces.retain(|key, _| plan.jobs.contains_key(key));
        }
        for (key, job) in plan.jobs {
            let (bounds, data) = surfaces
                .entry(key)
                .or_insert_with(|| (job.bounds, pixels(job.bounds)));
            if *bounds != job.bounds {
                *bounds = job.bounds;
                *data = pixels(job.bounds);
            }
            job.draw(&mut frame(data, job.bounds), &style.stroke, rebuild);
        }
    }

    fn assert_matches_standard(surfaces: &Surfaces, path: &[Point], style: Style) {
        let screen = style.screen;
        let mut actual = pixels(screen);
        let mut expected = pixels(screen);
        let mut expected_frame = frame(&mut expected, screen);
        if let [only] = path {
            style.stroke.draw(&mut expected_frame, *only, *only, screen);
        }
        for pair in path.windows(2) {
            style
                .stroke
                .draw(&mut expected_frame, pair[0], pair[1], screen);
        }
        let width = expected_frame.width;
        for (bounds, data) in surfaces.values() {
            let tile_width = (bounds.right - bounds.left) as usize;
            for (y, row) in data.chunks_exact(tile_width).enumerate() {
                let offset = (y + (bounds.top - screen.top) as usize) * width
                    + (bounds.left - screen.left) as usize;
                actual[offset..offset + tile_width].copy_from_slice(row);
            }
        }
        assert_eq!(
            actual, expected,
            "tile output differs from the standard rasterizer"
        );
    }

    #[test]
    fn incremental_tiles_match_standard_pixels_at_negative_edges_and_corners() {
        let mut style = style(Bounds {
            left: -280,
            top: -265,
            right: 275,
            bottom: 270,
        });
        style.stroke = Stroke::new(&Trail {
            color: [63, 129, 251],
            width: 7.25,
            ..Trail::default()
        });
        let path = [
            Point::new(-279.25, -263.5),
            Point::new(-254.75, -255.75),
            Point::new(0.25, 0.5),
            Point::new(257.0, 256.75),
            Point::new(0.25, 0.5),
            Point::new(257.0, 256.75),
            Point::new(257.0, 256.75),
            Point::new(266.0, -211.0),
        ];
        let mut surfaces = Surfaces::new();
        for len in 1..=path.len() {
            let plan = Plan::new(&path[..len], len - 1, style).unwrap();
            apply(&mut surfaces, plan, style, len == 1);
            assert_matches_standard(&surfaces, &path[..len], style);
        }

        // Model controller compaction: removed vertices must disappear; new
        // segments are drawn, rather than compositing them over the old path.
        let compacted = [path[0], path[2], path[4], path[6], path[7]];
        let previous = prefix_len(&path, Some(style), &compacted, style);
        assert_eq!(previous, 0);
        apply(
            &mut surfaces,
            Plan::new(&compacted, previous, style).unwrap(),
            style,
            true,
        );
        assert_matches_standard(&surfaces, &compacted, style);
    }

    #[test]
    fn append_touches_only_the_tail_and_retracing_does_not_dirty_pixels() {
        let style = style(Bounds {
            left: 0,
            top: 0,
            right: 3_840,
            bottom: 2_160,
        });
        let start = Point::new(10.0, 800.0);
        let end = Point::new(3_700.0, 800.0);
        let append = Point::new(3_720.0, 800.0);
        let initial = Plan::new(&[start, end], 0, style).unwrap();
        assert_eq!(initial.jobs.len(), 15);
        let plan = Plan::new(&[start, end, append], 2, style).unwrap();
        assert_eq!(plan.jobs.keys().copied().collect::<Vec<_>>(), [(14, 3)]);
        assert_eq!(plan.jobs[&(14, 3)].segments, [(end, append)]);
        let mut surfaces = Surfaces::new();
        apply(&mut surfaces, initial, style, true);
        apply(&mut surfaces, plan, style, false);
        assert!(Plan::new(&[start, end, append], 3, style)
            .unwrap()
            .jobs
            .is_empty());
        let retrace = Plan::new(&[start, end, append, end], 3, style).unwrap();
        for (key, job) in retrace.jobs {
            let (_, data) = surfaces.get_mut(&key).unwrap();
            assert!(!job.draw(&mut frame(data, job.bounds), &style.stroke, false));
        }
    }

    #[test]
    fn representative_4k_diagonal_stays_in_incremental_budget_through_compaction() {
        let style = style(Bounds {
            left: 0,
            top: 0,
            right: 3_840,
            bottom: 2_160,
        });
        let mut path = Vec::new();
        let mut previous = 0;
        let mut used = std::collections::BTreeSet::new();
        for n in 0..768 {
            let t = n as f32 / 767.0;
            path.push(Point::new(8.0 + t * 3_822.0, 8.0 + t * 2_142.0));
            if n % 6 == 5 {
                let plan = Plan::new(&path, previous, style).unwrap();
                assert!(plan.jobs.len() <= 4);
                used.extend(plan.jobs.keys().copied());
                previous = path.len();
            }
        }
        assert!((15..=32).contains(&used.len()));
        let compacted: Vec<_> = path.iter().copied().step_by(2).collect();
        let previous = prefix_len(&path, Some(style), &compacted, style);
        assert_eq!(previous, 0);
        assert!(Plan::new(&compacted, previous, style).is_some());
    }

    #[test]
    fn reuse_requires_matching_points_effective_style_and_screen() {
        let style = style(Bounds {
            left: -280,
            top: -265,
            right: 275,
            bottom: 270,
        });
        let point = Point::new(1.0, 2.0);
        let path = [point, Point::new(3.0, 4.0)];
        assert_eq!(prefix_len(&[point], Some(style), &path, style), 1);
        assert_eq!(prefix_len(&path, Some(style), &[point], style), 0);
        for changed in [
            Style { alpha: 99, ..style },
            Style {
                screen: Bounds {
                    right: 256,
                    ..style.screen
                },
                ..style
            },
            Style {
                stroke: Stroke::new(&Trail {
                    color: [255, 0, 0],
                    ..Trail::default()
                }),
                ..style
            },
        ] {
            assert_eq!(prefix_len(&[point], Some(style), &path, changed), 0);
        }
    }

    #[test]
    fn extreme_append_and_high_raster_cost_decline_before_upload() {
        let style = style(Bounds {
            left: -2_000_000,
            top: -2_000_000,
            right: 2_000_000,
            bottom: 2_000_000,
        });
        let start = Point::new(0.0, 20.0);
        let end = Point::new(3_800.0, 20.0);
        assert!(Plan::new(&[start, end], 1, style).is_none());
        assert!(Plan::new(&[start, Point::new(0.0, 3_000_000.0)], 0, style).is_none());
        assert!(Plan::new(&[start, Point::new(f32::INFINITY, 1.0)], 0, style).is_none());
        let thick = Style {
            stroke: Stroke::new(&Trail {
                width: 64.0,
                ..Trail::default()
            }),
            ..style
        };
        let repeated: Vec<_> = [Point::new(32.0, 128.0), Point::new(240.0, 128.0)]
            .into_iter()
            .cycle()
            .take(128)
            .collect();
        assert!(Plan::new(&repeated, 1, thick).is_none());
    }

    #[test]
    fn fallback_period_is_at_least_60_hz_duration_until_reset() {
        let mut tiles = Tiles {
            fallback: true,
            ..Tiles::default()
        };
        let fast = Duration::from_micros(6250);
        let slow = Duration::from_millis(20);
        assert_eq!(tiles.interval(fast), STANDARD_PERIOD);
        assert_eq!(tiles.interval(slow), slow);
        tiles.reset();
        assert_eq!(tiles.interval(fast), fast);
    }

    #[test]
    #[ignore = "requires a Windows desktop; uploads two tiny overlays entirely offscreen"]
    fn native_tile_upload_smoke() {
        let _dpi = super::super::PhysicalDpi::enter().unwrap();
        let desktop = super::super::virtual_screen().unwrap();
        let x = tile_limits(tile_index(desktop.left - 2 * TILE_SIDE)).0;
        let y = tile_limits(tile_index(desktop.top - 3 * TILE_SIDE)).0 + TILE_SIDE / 2;
        let screen = Bounds {
            left: x - 32,
            top: y - 32,
            right: x + 32,
            bottom: y + 32,
        };
        let style = style(screen);
        let class = WindowClass::register().unwrap();
        let mut tiles = Tiles::default();
        let start = Point::new((x - 16) as f32, y as f32);
        let end = Point::new((x + 8) as f32, y as f32);
        let next = Point::new((x + 16) as f32, y as f32);
        let started = std::time::Instant::now();
        assert!(tiles.show(&class, &[start, end], style.stroke, style.alpha, screen));
        let cold = started.elapsed();
        assert_eq!(tiles.layers.len(), 2);
        assert!(tiles.layers.values().all(|layer| layer.visible));
        let before: Vec<_> = tiles.layers.values().map(|layer| layer.hwnd).collect();
        let started = std::time::Instant::now();
        assert!(tiles.show(
            &class,
            &[start, end, next],
            style.stroke,
            style.alpha,
            screen
        ));
        let update = started.elapsed();
        assert!(tiles.layers.values().map(|layer| layer.hwnd).eq(before));
        tiles.reset();
        assert!(tiles.layers.is_empty());
        eprintln!("Offscreen Win32 uploads (smoke only): cold {cold:?}, append {update:?}");
    }
}
