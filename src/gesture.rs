//! Direction-sensitive recognition of single-stroke mouse gestures (screen Y points down).

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

pub struct Preset {
    pub id: &'static str,
    pub name: &'static str,
    pub shape: &'static [Point],
    /// An empty binding starts disabled.
    pub default_key: &'static str,
}

/// Templates are polylines in drawing order, not sets of points.
macro_rules! preset {
    ($id:literal, $name:literal, $key:literal; $(($x:expr, $y:expr)),+ $(,)?) => {
        Preset {
            id: $id,
            name: $name,
            shape: &[$(Point::new($x, $y)),+],
            default_key: $key,
        }
    };
}

pub static PRESETS: &[Preset] = &[
    preset!("down-left", "左下斜线", ""; (100., 0.), (0., 100.)),
    preset!("up-right-diag", "右上斜线", ""; (0., 100.), (100., 0.)),
    preset!("down-right", "右下斜线", ""; (0., 0.), (100., 100.)),
    preset!("up-left-diag", "左上斜线", ""; (100., 100.), (0., 0.)),
    preset!("caret", "尖帽（^）", ""; (0., 80.), (80., 0.), (160., 80.)),
    preset!("down", "下", ""; (0., 0.), (0., 100.)),
    preset!("l", "L（先下后右）", ""; (0., 0.), (0., 100.), (100., 100.)),
    preset!("left", "左", "Alt+Left"; (100., 0.), (0., 0.)),
    preset!("left-down", "先左后下", ""; (100., 0.), (0., 0.), (0., 100.)),
    preset!("right", "右", "Alt+Right"; (0., 0.), (100., 0.)),
    preset!("right-down", "先右后下", ""; (0., 0.), (100., 0.), (100., 100.)),
    preset!("right-up", "先右后上", ""; (0., 100.), (100., 100.), (100., 0.)),
    preset!("up", "上", ""; (0., 100.), (0., 0.)),
    preset!("up-down", "先上后下（原路折返）", ""; (0., 100.), (0., 0.), (0., 100.)),
    preset!("up-left", "先上后左", ""; (100., 100.), (100., 0.), (0., 0.)),
    preset!("up-right", "先上后右", ""; (0., 100.), (0., 0.), (100., 0.)),
    preset!("w", "W", ""; (0., 0.), (35., 48.), (70., 0.), (105., 48.), (140., 0.)),
    preset!("close", "关闭（先下后左）", ""; (100., 0.), (100., 100.), (0., 100.)),
    preset!("refresh", "刷新（左尖括号）", "Ctrl+R"; (100., 0.), (0., 48.), (100., 96.)),
    preset!("reopen", "重新打开（右尖括号）", ""; (0., 0.), (100., 48.), (0., 96.)),
];

/// Minimum longer bounding-box side for recognizing an input gesture.
/// The runtime uses this value in logical pixels for click versus gesture.
pub const MIN_RAW_SPAN: f32 = 12.0;
const MIN_RECORDING_SPAN: f64 = 16.0;
const SIMPLIFY_ERROR: f32 = 0.035;
const MIN_BACKTRACK: f32 = 0.065;
const MAX_VERTICES: usize = 48;
const MAX_PATH_LENGTH: f32 = 12.0;
const SAMPLES: usize = 33;
const TIME_WINDOW: usize = 6;
const MAX_SCORE: f32 = 0.17;
const MIN_WIN_MARGIN: f32 = 0.035;
const DUPLICATE_SCORE: f32 = MIN_WIN_MARGIN * 2.0;
const DIRECTION_SIMPLIFY_ERROR: f32 = 0.018;
const DIRECTION_MIN_BACKTRACK: f32 = 0.032;

/// Validate a screen-space recording and return a compact template. The longer
/// bounding-box side is scaled to one; order, aspect ratio, and orientation are kept.
/// Requires at least 16 pixels on one side to store a useful template. Two
/// distinct points are sufficient for a straight gesture.
pub fn clean_recording(raw: &[Point]) -> Result<Vec<Point>, &'static str> {
    prepare(raw, MIN_RECORDING_SPAN)
}

/// Avoid creating near-duplicates that would prevent an existing template from
/// winning recognition even when it was drawn cleanly.
pub fn similar_templates(a: &[Point], b: &[Point]) -> bool {
    let (Ok(a), Ok(b)) = (prepare(a, 0.0), prepare(b, 0.0)) else {
        return false;
    };
    let (a, b) = (profile(&a), profile(&b));
    distance(&a, &b)
        .into_iter()
        .chain(distance(&b, &a))
        .any(|score| score < DUPLICATE_SCORE)
}

/// Check a recording (including a normalized template) against a visible or
/// restored preset. Directional duplicates can differ greatly in their geometry.
pub fn conflicts_with_preset(recorded: &[Point], preset: &Preset) -> bool {
    similar_templates(recorded, preset.shape)
        || preset_directions(preset.id).is_some()
            && recognize_at_extent(recorded, &[(preset.id, preset.shape)], 0.0).is_some()
}

/// Return the original candidate index, or `None` for an unknown/ambiguous stroke.
/// Built-in IDs use their ordered directions; other IDs use their saved shapes.
/// Candidate shapes may be in any scale. Invalid or omitted candidates cannot win.
/// Include visible presets even when unbound to prevent fallback to similar actions.
pub fn recognize(raw: &[Point], candidates: &[(&str, &[Point])]) -> Option<usize> {
    recognize_at_extent(raw, candidates, f64::from(MIN_RAW_SPAN))
}

fn recognize_at_extent(
    raw: &[Point],
    candidates: &[(&str, &[Point])],
    min_extent: f64,
) -> Option<usize> {
    let points = normalize(raw, min_extent).ok()?;
    let geometry = compact(&points, SIMPLIFY_ERROR, MIN_BACKTRACK).ok();
    let input = geometry.as_deref().map(profile);
    let directional_points =
        compact(&points, DIRECTION_SIMPLIFY_ERROR, DIRECTION_MIN_BACKTRACK).ok();
    let fits = directional_points.as_deref().map(direction_fits);
    let has_strict_turn = fits.as_ref().is_some_and(DirectionFits::has_strict_turn);
    let mut preset = None;
    let mut strict_multi = false;
    let mut best = f32::INFINITY;
    let mut runner_up = f32::INFINITY;
    let mut best_custom = f32::INFINITY;
    let mut shape_winner = None;
    for (index, (id, shape)) in candidates.iter().enumerate() {
        let sequence = preset_directions(id);
        if let Some(sequence) = sequence {
            let Some(fits) = &fits else { continue };
            if fits.matches(sequence, false) && (sequence.len() > 1 || !has_strict_turn) {
                if prepare(shape, 0.0).is_ok() {
                    if preset.replace(index).is_some() {
                        return None;
                    }
                    strict_multi = sequence.len() > 1;
                }
                continue;
            }
            // Only special shapes may fall back to geometry, and only if all
            // of their directions still fit. They compete by shape with customs.
            if !matches!(*id, "up-down" | "w") || !fits.matches(sequence, true) {
                continue;
            }
        }
        let Some(input) = &input else { continue };
        let Ok(cleaned) = prepare(shape, 0.0) else {
            continue;
        };
        let Some(score) = distance(input, &profile(&cleaned)) else {
            continue;
        };
        if sequence.is_none() {
            best_custom = best_custom.min(score);
        }
        if score < best {
            runner_up = best;
            best = score;
            shape_winner = Some(index);
        } else if score < runner_up {
            runner_up = score;
        }
    }
    let mut turn_without_winner = has_strict_turn && !strict_multi;
    // Dense small strokes can exceed the fine vertex budget on pixel stairs.
    // Then try the existing bounded geometry compaction for elastic matching
    // only, never to create a new strict direction match.
    let elastic_points = directional_points.as_deref().or(geometry.as_deref());
    if let (false, Some(stroke)) = (has_strict_turn, elastic_points) {
        // Even omitted/disabled straight actions affect how much evidence is
        // required to reinterpret a swipe. Candidate filtering comes last.
        let coarse_fits;
        let swipe_fits = if let Some(fits) = &fits {
            fits
        } else {
            coarse_fits = direction_fits(stroke);
            &coarse_fits
        };
        let clear_swipe = Direction::ALL
            .iter()
            .any(|dir| swipe_fits.matches(&[*dir], false));
        // Outer Some: this stroke looks multi-leg, so don't fall back to a
        // swipe. Inner Some: exactly one preset won by a safe margin.
        let elastic = elastic_alignment(stroke, clear_swipe);
        let alignment = recover_ordered_turn(stroke, clear_swipe, elastic);
        if let Some(alignment) = alignment {
            preset = None;
            if let Some(id) = alignment {
                for (index, (candidate, shape)) in candidates.iter().enumerate() {
                    if *candidate == id
                        && prepare(shape, 0.0).is_ok()
                        && preset.replace(index).is_some()
                    {
                        return None;
                    }
                }
            }
            turn_without_winner = preset.is_none();
        }
    }
    // A custom recording can replace a removed preset; a different preset
    // cannot replace a missing, invalid or ambiguous directional match.
    if turn_without_winner
        && shape_winner.is_some_and(|i| preset_directions(candidates[i].0).is_some())
    {
        return None;
    }
    if let Some(preset) = preset {
        // A weak geometric resemblance may not override a directional match.
        // A near-exact custom collision (e.g. an imported recording) is unsafe.
        return (best_custom >= DUPLICATE_SCORE).then_some(preset);
    }
    if best <= MAX_SCORE && runner_up - best >= MIN_WIN_MARGIN {
        shape_winner
    } else {
        None
    }
}

fn prepare(raw: &[Point], min_extent: f64) -> Result<Vec<Point>, &'static str> {
    compact(&normalize(raw, min_extent)?, SIMPLIFY_ERROR, MIN_BACKTRACK)
}

fn normalize(raw: &[Point], min_extent: f64) -> Result<Vec<Point>, &'static str> {
    let Some(first) = raw.first() else {
        return Err("轨迹太短，请移动鼠标后再松开右键");
    };
    let (mut min_x, mut max_x) = (first.x, first.x);
    let (mut min_y, mut max_y) = (first.y, first.y);
    for point in raw {
        if !point.x.is_finite() || !point.y.is_finite() {
            return Err("轨迹包含无效坐标");
        }
        min_x = min_x.min(point.x);
        max_x = max_x.max(point.x);
        min_y = min_y.min(point.y);
        max_y = max_y.max(point.y);
    }

    // Use f64 for bounding-box arithmetic so even finite extreme f32 input is safe.
    let width = f64::from(max_x) - f64::from(min_x);
    let height = f64::from(max_y) - f64::from(min_y);
    let extent = width.max(height);
    if extent == 0.0 || extent < min_extent {
        return Err("轨迹太短，请移动鼠标后再松开右键");
    }
    let cx = f64::from(min_x) + width * 0.5;
    let cy = f64::from(min_y) + height * 0.5;
    let mut points: Vec<_> = raw
        .iter()
        .map(|p| {
            Point::new(
                ((f64::from(p.x) - cx) / extent) as f32,
                ((f64::from(p.y) - cy) / extent) as f32,
            )
        })
        .collect();
    points.dedup();
    Ok(points)
}

fn compact(points: &[Point], error: f32, min_backtrack: f32) -> Result<Vec<Point>, &'static str> {
    let cleaned = simplify(points, error, min_backtrack)?;
    if path_length(&cleaned) > MAX_PATH_LENGTH {
        return Err("轨迹太复杂，请用一个清晰的笔画重试");
    }
    Ok(cleaned)
}

fn vector(from: Point, to: Point) -> Point {
    Point::new(to.x - from.x, to.y - from.y)
}

fn dot(a: Point, b: Point) -> f32 {
    a.x * b.x + a.y * b.y
}

fn length_squared(v: Point) -> f32 {
    dot(v, v)
}

fn path_length(points: &[Point]) -> f32 {
    points
        .windows(2)
        .map(|pair| length_squared(vector(pair[0], pair[1])).sqrt())
        .sum()
}

fn simplify(
    points: &[Point],
    max_error: f32,
    min_backtrack: f32,
) -> Result<Vec<Point>, &'static str> {
    let last = points.len() - 1;
    let mut retained = vec![0, last];
    let mut pending = vec![(0, last)];
    while let Some((start, end)) = pending.pop() {
        if end - start < 2 {
            continue;
        }
        let from = points[start];
        let chord = vector(from, points[end]);
        let chord_len = length_squared(chord).sqrt();
        let mut farthest = (0.0, start);
        let mut peak = (0.0, start);
        let mut backtrack = (0.0, start);
        for (index, &point) in points.iter().enumerate().take(end).skip(start + 1) {
            let offset = vector(from, point);
            let along = if chord_len > 0.0 {
                dot(chord, offset) / chord_len
            } else {
                0.0
            };
            let t = if chord_len > 0.0 {
                (along / chord_len).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let error = length_squared(Point::new(offset.x - t * chord.x, offset.y - t * chord.y));
            if error > farthest.0 {
                farthest = (error, index);
            }
            if along > peak.0 {
                peak = (along, index);
            } else if peak.0 - along > backtrack.0 {
                backtrack = (peak.0 - along, peak.1);
            }
        }
        let split = if farthest.0 > max_error * max_error {
            farthest.1
        } else if backtrack.0 > min_backtrack && backtrack.1 > start {
            // A reversal entirely inside the chord has zero perpendicular error.
            backtrack.1
        } else {
            continue;
        };
        if retained.len() == MAX_VERTICES {
            return Err("轨迹太复杂，请用一个清晰的笔画重试");
        }
        retained.push(split);
        pending.push((split, end));
        pending.push((start, split));
    }
    retained.sort_unstable();
    Ok(retained.into_iter().map(|index| points[index]).collect())
}

#[derive(Clone, Copy)]
enum Direction {
    Left,
    Right,
    Up,
    Down,
    UpLeft,
    UpRight,
    DownLeft,
    DownRight,
}

fn preset_directions(id: &str) -> Option<&'static [Direction]> {
    use Direction::*;
    Some(match id {
        "down-left" => &[DownLeft],
        "up-right-diag" => &[UpRight],
        "down-right" => &[DownRight],
        "up-left-diag" => &[UpLeft],
        "caret" => &[UpRight, DownRight],
        "down" => &[Down],
        "l" => &[Down, Right],
        "left" => &[Left],
        "left-down" => &[Left, Down],
        "right" => &[Right],
        "right-down" => &[Right, Down],
        "right-up" => &[Right, Up],
        "up" => &[Up],
        "up-down" => &[Up, Down],
        "up-left" => &[Up, Left],
        "up-right" => &[Up, Right],
        "w" => &[DownRight, UpRight, DownRight, UpRight],
        "close" => &[Down, Left],
        "refresh" => &[DownLeft, DownRight],
        "reopen" => &[DownRight, DownLeft],
        _ => return None,
    })
}

impl Direction {
    const ALL: [Self; 8] = [
        Self::Left,
        Self::Right,
        Self::Up,
        Self::Down,
        Self::UpLeft,
        Self::UpRight,
        Self::DownLeft,
        Self::DownRight,
    ];

    fn signs(self) -> (f32, f32) {
        use Direction::*;
        match self {
            Left => (-1.0, 0.0),
            Right => (1.0, 0.0),
            Up => (0.0, -1.0),
            Down => (0.0, 1.0),
            UpLeft => (-1.0, -1.0),
            UpRight => (1.0, -1.0),
            DownLeft => (-1.0, 1.0),
            DownRight => (1.0, 1.0),
        }
    }

    fn unit(self) -> Point {
        let (x, y) = self.signs();
        let scale = if x != 0.0 && y != 0.0 {
            std::f32::consts::FRAC_1_SQRT_2
        } else {
            1.0
        };
        Point::new(x * scale, y * scale)
    }

    fn accepts(self, chord: Point, travel: Point, relaxed: bool) -> bool {
        let (sx, sy) = self.signs();
        let x = sx * chord.x;
        let y = sy * chord.y;
        // Repeated/substantial motion against either signed component is not
        // rounding or jitter. (Travel minus net displacement is twice retreat.)
        let steady = |net: f32, traveled: f32| net > 0.0 && traveled <= 1.20 * net + 0.036;
        let along_axis = |forward: f32, off_axis: f32, lateral_travel: f32| {
            let slop = if relaxed { 0.34 } else { 0.20 };
            off_axis.abs() <= slop * forward
                && lateral_travel <= (slop + 0.05) * forward + 0.022
                && lateral_travel - off_axis.abs() <= 0.10 * forward + 0.025
        };
        if sx == 0.0 {
            steady(y, travel.y) && along_axis(y, chord.x, travel.x)
        } else if sy == 0.0 {
            steady(x, travel.x) && along_axis(x, chord.y, travel.y)
        } else {
            // Not fixed 45° bins: either component can be much larger than
            // the other. Leave a gap between axis and diagonal confidence.
            let minor = if relaxed { 0.14 } else { 0.25 };
            steady(x, travel.x) && steady(y, travel.y) && x.min(y) >= minor * x.max(y)
        }
    }
}

#[derive(Clone, Copy, Default)]
struct LegFit {
    strict: u8,
    relaxed: u8,
}

struct DirectionFits {
    count: usize,
    legs: Vec<LegFit>,
    stroke_chord: Point,
}

fn direction_fits(points: &[Point]) -> DirectionFits {
    let count = points.len();
    let mut legs = vec![LegFit::default(); count * count];
    // A leg must be long enough to be intentional, not comparable in length
    // to the other legs. Both bounds are independent of event sampling rate.
    let min_leg = (0.06 * path_length(points)).max(0.05);
    for start in 0..count - 1 {
        let origin = points[start];
        let mut travel = Point::new(0.0, 0.0);
        let mut length = 0.0;
        for end in start + 1..count {
            let step = vector(points[end - 1], points[end]);
            travel.x += step.x.abs();
            travel.y += step.y.abs();
            length += length_squared(step).sqrt();
            let chord = vector(origin, points[end]);
            let span = length_squared(chord).sqrt();
            if span < min_leg || span < 0.86 * length {
                continue;
            }
            // Fit the body's direction, not endpoint tangents. The corridor
            // lets adjacent legs meet at a rounded apex but doesn't turn an
            // L, a wide arc or multiple substantial turns into a single leg.
            let corridor = 0.018 + 0.14 * span;
            if points[start + 1..end].iter().any(|&point| {
                let v = vector(origin, point);
                (v.x * chord.y - v.y * chord.x).abs() > corridor * span
            }) {
                continue;
            }
            let fit = &mut legs[start * count + end];
            for direction in Direction::ALL {
                let bit = 1 << direction as u8;
                if direction.accepts(chord, travel, false) {
                    fit.strict |= bit;
                }
                if direction.accepts(chord, travel, true) {
                    fit.relaxed |= bit;
                }
            }
        }
    }
    DirectionFits {
        count,
        legs,
        stroke_chord: vector(points[0], points[count - 1]),
    }
}

impl DirectionFits {
    fn has_strict_turn(&self) -> bool {
        PRESETS
            .iter()
            .filter_map(|preset| preset_directions(preset.id))
            .any(|other| other.len() > 1 && self.matches(other, false))
    }

    fn matches(&self, sequence: &[Direction], mut relaxed: bool) -> bool {
        if let [direction] = sequence {
            let (sx, sy) = direction.signs();
            if sx == 0.0 || sy == 0.0 {
                // Slight tilt is normal for a straight cardinal swipe. Keep
                // the stricter axis requirement on legs next to a turn.
                relaxed = true;
            } else {
                // Without a turn, leave more space between a tilted axis
                // and an intentional diagonal than for multi-leg strokes.
                let x = self.stroke_chord.x.abs();
                let y = self.stroke_chord.y.abs();
                if x.min(y) < 0.55 * x.max(y) {
                    return false;
                }
            }
        }
        // Accept only partitions that explain the entire stroke in order.
        // No skipped segments means a valid prefix is not also a valid match.
        let mut reachable = [false; MAX_VERTICES];
        reachable[0] = true;
        for &direction in sequence {
            let bit = 1 << direction as u8;
            let mut next = [false; MAX_VERTICES];
            for (start, &reached) in reachable[..self.count - 1].iter().enumerate() {
                if !reached {
                    continue;
                }
                let row = &self.legs[start * self.count..(start + 1) * self.count];
                for (fit, matched) in row.iter().zip(&mut next).skip(start + 1) {
                    let mask = if relaxed { fit.relaxed } else { fit.strict };
                    *matched |= mask & bit != 0;
                }
            }
            reachable = next;
        }
        reachable[self.count - 1]
    }
}

// One DP cell per arc-length sample and template leg. The template supplies
// directions but not leg durations; even a distinctly shorter leg gets a vote.
const ELASTIC_STEPS: usize = 48;
const ELASTIC_MAX_SCORE: f32 = 0.185;
const ELASTIC_WIN_MARGIN: f32 = 0.045;

struct ElasticStroke {
    points: [Point; ELASTIC_STEPS + 1],
    step: f32,
    // Per-direction prefix sums of tangent cost, forward support and bad steps.
    costs: [[f32; ELASTIC_STEPS + 1]; 8],
    support: [[u8; ELASTIC_STEPS + 1]; 8],
    against: [[u8; ELASTIC_STEPS + 1]; 8],
    lateral: [[f32; ELASTIC_STEPS + 1]; 8],
}

impl ElasticStroke {
    fn new(stroke: &[Point]) -> Self {
        let length = path_length(stroke);
        let points: [Point; ELASTIC_STEPS + 1] = resample(stroke, length);
        let mut result = Self {
            points,
            step: length / ELASTIC_STEPS as f32,
            costs: [[0.; ELASTIC_STEPS + 1]; 8],
            support: [[0; ELASTIC_STEPS + 1]; 8],
            against: [[0; ELASTIC_STEPS + 1]; 8],
            lateral: [[0.; ELASTIC_STEPS + 1]; 8],
        };
        for (i, pair) in points.windows(2).enumerate() {
            let step = vector(pair[0], pair[1]);
            let tangent = unit(step);
            for dir in Direction::ALL {
                let d = dir as usize;
                let axis = dir.unit();
                let similarity = dot(tangent, axis).clamp(-1., 1.);
                result.costs[d][i + 1] = result.costs[d][i] + 1. - similarity;
                result.support[d][i + 1] = result.support[d][i] + u8::from(similarity >= 0.77);
                result.against[d][i + 1] = result.against[d][i] + u8::from(similarity < 0.29);
                result.lateral[d][i + 1] = result.lateral[d][i] + cross(axis, step).abs();
            }
        }
        result
    }

    fn leg(&self, start: usize, end: usize, direction: Direction, swipe: bool) -> Option<f32> {
        let d = direction as usize;
        let steps = (end - start) as f32;
        let span = steps * self.step;
        let min_span = if swipe { 0.115 } else { 0.055 };
        if steps < 3. || span < min_span {
            return None;
        }
        let chord = vector(self.points[start], self.points[end]);
        let axis = direction.unit();
        let chord_fit = dot(unit(chord), axis);
        let lateral_detour =
            0.5 * (self.lateral[d][end] - self.lateral[d][start] - cross(axis, chord).abs());
        let support = f32::from(self.support[d][end] - self.support[d][start]);
        let against = f32::from(self.against[d][end] - self.against[d][start]);
        // Require actual travel in every direction, not just a tangent at a
        // corner. Limit substantial extra motion, not small component reversals.
        let (x, y) = direction.signs();
        let min_chord_fit = if x == 0. || y == 0. { 0.875 } else { 0.80 };
        if chord_fit < min_chord_fit
            || support < 0.52 * steps
            || support * self.step < min_span * 0.77
            || against * self.step > 0.042 + 0.09 * span
            // A rounded corner can drift sideways. Substantial travel that
            // then undoes that drift can hide an entirely different turn.
            || lateral_detour > 0.048 + 0.10 * span
        {
            return None;
        }
        let angular_cost = (self.costs[d][end] - self.costs[d][start]) / steps;
        Some(0.7 * angular_cost + 0.3 * (1. - chord_fit))
    }

    fn has_wrong_end(&self, direction: Direction, start: bool) -> bool {
        let d = direction as usize;
        // A long foreign direction reaching an endpoint is another leg, not
        // rounding in the middle of this leg or a short endpoint hook.
        let window = ((0.16 / self.step).ceil() as usize).clamp(4, ELASTIC_STEPS);
        let left = if start { 0 } else { ELASTIC_STEPS - window };
        self.support[d][left + window] - self.support[d][left] <= 1
            && (self.costs[d][left + window] - self.costs[d][left]) / window as f32 > 0.29
    }

    fn score(&self, sequence: &[Direction], swipe: bool) -> Option<f32> {
        if self.has_wrong_end(sequence[0], true) || self.has_wrong_end(*sequence.last()?, false) {
            return None;
        }
        // Only the ends may be trimmed (e.g. a small finger/mouse hook). Both
        // the extent-relative and length-relative budgets apply, and trimming
        // has a cost. Nothing in the middle of the stroke can be skipped.
        let hook = (0.07 / self.step) as usize;
        let hook = hook.min(3);
        let hook_cost = |steps: usize| 1.4 * steps as f32 * self.step;
        let mut previous = [f32::INFINITY; ELASTIC_STEPS + 1];
        for (i, cost) in previous.iter_mut().enumerate().take(hook + 1) {
            *cost = hook_cost(i);
        }
        let mut splits = [[0; ELASTIC_STEPS + 1]; 4];
        for (&direction, splits) in sequence.iter().zip(&mut splits) {
            let mut current = [f32::INFINITY; ELASTIC_STEPS + 1];
            for (start, &prefix) in previous.iter().enumerate() {
                if !prefix.is_finite() {
                    continue;
                }
                for (end, best) in current.iter_mut().enumerate().skip(start + 3) {
                    if let Some(leg) = self.leg(start, end, direction, swipe) {
                        let candidate = prefix + leg / sequence.len() as f32;
                        if candidate < *best {
                            *best = candidate;
                            splits[end] = start;
                        }
                    }
                }
            }
            previous = current;
        }
        let (end, score) = (ELASTIC_STEPS - hook..=ELASTIC_STEPS)
            .map(|end| (end, previous[end] + hook_cost(ELASTIC_STEPS - end)))
            .min_by(|a, b| a.1.total_cmp(&b.1))?;
        if score > ELASTIC_MAX_SCORE {
            return None;
        }

        // A single diagonal can straddle two angular bins, but cannot supply
        // distinct observed leg directions. A reversal requires more evidence
        // than an ordinary corner, and a valid swipe is harder to displace.
        let mut end = end;
        let mut next = None;
        for (&direction, splits) in sequence.iter().zip(&splits).rev() {
            let start = splits[end];
            let chord = unit(vector(self.points[start], self.points[end]));
            if let Some((next_chord, next_direction)) = next {
                let reversal = dot(direction.unit(), next_direction) < -0.9;
                let max_cosine = if reversal {
                    -0.45
                } else if swipe {
                    0.72
                } else {
                    0.83
                };
                if dot(chord, next_chord) > max_cosine {
                    return None;
                }
            }
            next = Some((chord, direction.unit()));
            end = start;
        }
        Some(score)
    }
}

fn cross(a: Point, b: Point) -> f32 {
    a.x * b.y - a.y * b.x
}

// A proper transverse self-crossing is not a bent leg. Near-parallel overlaps
// are allowed (including the intended up/down retrace and small lateral drift).
fn crosses_itself(stroke: &[Point]) -> bool {
    for (i, a) in stroke.windows(2).enumerate() {
        let r = vector(a[0], a[1]);
        for b in stroke.windows(2).skip(i + 2) {
            let s = vector(b[0], b[1]);
            let det = cross(r, s);
            if det * det <= 0.16 * length_squared(r) * length_squared(s) {
                continue;
            }
            let diff = vector(a[0], b[0]);
            let t = cross(diff, s) / det;
            let u = cross(diff, r) / det;
            if (0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u) {
                return true;
            }
        }
    }
    false
}

/// `None` means no credible multi-leg explanation; `Some(None)` means that
/// a turn was found but the best sequences are too close to choose safely.
fn elastic_alignment(stroke: &[Point], swipe: bool) -> Option<Option<&'static str>> {
    if stroke.len() < 3 || crosses_itself(stroke) {
        return None;
    }
    let stroke = ElasticStroke::new(stroke);
    let mut best = None;
    let mut best_score = f32::INFINITY;
    let mut runner_up = f32::INFINITY;
    for preset in PRESETS {
        let Some(sequence) = preset_directions(preset.id).filter(|s| s.len() > 1) else {
            continue;
        };
        if let Some(score) = stroke.score(sequence, swipe) {
            if score < best_score {
                runner_up = best_score;
                best = Some(preset.id);
                best_score = score;
            } else {
                runner_up = runner_up.min(score);
            }
        }
    }
    best.map(|id| (runner_up - best_score >= ELASTIC_WIN_MARGIN).then_some(id))
}

// The elastic fit uses absolute-direction cones and picks a lowest-cost split
// before checking the observed bend. Near release, a short intended leg can be
// drowned out by a hook or a shallow chevron can fit neither diagonal cone.
// Only these two presets get a second pass for an ordered change in dominant
// motion. Applying the relaxed fit to every corner can remap an unrelated or
// reversed stroke, or absorb a third leg into a shallow chevron.
#[derive(Clone, Copy)]
enum OrderedTurn {
    UpLeft,
    Reopen,
}

impl OrderedTurn {
    fn id(self) -> &'static str {
        match self {
            Self::UpLeft => "up-left",
            Self::Reopen => "reopen",
        }
    }

    fn axes(self) -> (Point, Point) {
        let first = match self {
            Self::UpLeft => Direction::Up,
            Self::Reopen => Direction::Right,
        };
        (first.unit(), Direction::Left.unit())
    }

    fn score(self, first: TurnLeg, second: TurnLeg, short: f32, step: f32) -> Option<f32> {
        let bend = dot(unit(first.chord), unit(second.chord));
        let (a, b) = self.axes();
        let (u, v) = (dot(first.chord, a), dot(second.chord, b));
        if u < short || v < short || bend > 0.63 {
            return None;
        }
        // Both directed components must describe sustained motion, not just
        // end-to-end chords that hide a third leg or several small zigzags.
        if first.retreat(a, u) > 0.016 + 0.12 * u || second.retreat(b, v) > 0.012 + 0.15 * v {
            return None;
        }
        let score = match self {
            Self::UpLeft => {
                let a_off = dot(first.chord, b).abs();
                let b_off = dot(second.chord, a).abs();
                if a_off > 0.42 * u
                    || b_off > 0.55 * v
                    || first.retreat(b, a_off) > 0.034 + 0.13 * u
                    || second.retreat(a, b_off) > 0.019 + 0.16 * v
                {
                    return None;
                }
                0.5 * (1. - (dot(unit(first.chord), a) + dot(unit(second.chord), b)) * 0.5)
                    + 0.27 * (a_off / u + b_off / v)
            }
            Self::Reopen => {
                let down = Point::new(0., 1.);
                let (drop, finish) = (first.chord.y, second.chord.y);
                let second_up = second.retreat(down, finish.abs()) + (-finish).max(0.);
                // The opening must move both down and right. A flat return
                // is fine, but a rising finish needs descent on the return
                // itself; a down-right then up-left stroke is not a chevron.
                if drop < 0.12
                    || u < 0.13
                    || drop < 0.25 * u
                    || u < 0.26 * drop
                    || first.retreat(down, drop) > 0.020 + 0.12 * drop
                    || finish < -(0.027 + 0.13 * v)
                    || (finish < -0.5 * step && second.travel.y + finish < 0.025)
                    || second_up > 0.049 + 0.12 * v
                    || finish > 3.9 * v
                {
                    return None;
                }
                let opening = Point::new(a.x, 1.);
                0.40 * (1. - dot(unit(first.chord), unit(opening))) + 0.10 * (-finish / v).max(0.)
            }
        };
        // Near a rounded corner the tangent need not change immediately, but
        // a broad loop or an otherwise disconnected bend must not pass.
        let slack = |leg: TurnLeg| 1. - length_squared(leg.chord).sqrt() / leg.length;
        let slack = slack(first) + slack(second);
        (slack <= 0.29).then_some(score + 0.40 * slack + 0.08 * bend)
    }
}

#[derive(Clone, Copy)]
struct TurnLeg {
    chord: Point,
    travel: Point,
    length: f32,
}

impl TurnLeg {
    fn retreat(self, axis: Point, net: f32) -> f32 {
        0.5 * (dot(self.travel, Point::new(axis.x.abs(), axis.y.abs())) - net)
    }
}

fn recover_ordered_turn(
    stroke: &[Point],
    swipe: bool,
    elastic: Option<Option<&'static str>>,
) -> Option<Option<&'static str>> {
    let turns: &[_] = match elastic {
        None => &[OrderedTurn::UpLeft, OrderedTurn::Reopen],
        // A release hook pointing right or down can be misread as the last
        // leg of an otherwise upward gesture. Test for a real leftward leg.
        Some(Some("up-right" | "up-down")) => &[OrderedTurn::UpLeft],
        // In particular, do not break an elastic tie even if only one of
        // its candidates is enabled or appears in the recovery search.
        _ => return elastic,
    };
    if stroke.len() < 3 {
        return elastic;
    }
    let length = path_length(stroke);
    let step = length / ELASTIC_STEPS as f32;
    let points: [Point; ELASTIC_STEPS + 1] = resample(stroke, length);
    let mut travel = [Point::new(0., 0.); ELASTIC_STEPS + 1];
    for (i, pair) in points.windows(2).enumerate() {
        let d = vector(pair[0], pair[1]);
        travel[i + 1] = Point::new(travel[i].x + d.x.abs(), travel[i].y + d.y.abs());
    }
    let leg = |a: usize, b: usize| TurnLeg {
        chord: vector(points[a], points[b]),
        travel: vector(travel[a], travel[b]),
        length: (b - a) as f32 * step,
    };
    let short = if swipe { 0.088 } else { 0.073 };
    let hook = ((0.10 / step) as usize).min(4);
    // Trimming a normally progressing endpoint is not allowed. Otherwise
    // the search could cut off evidence for another (longer) leg.
    let trimmable = |axis, a, b| a == b || dot(unit(vector(points[a], points[b])), axis) < 0.38;
    let mut best = None;
    let mut best_score = f32::INFINITY;
    let mut runner_up = f32::INFINITY;
    // A fitted leg needs a coherent body. Even a monotone path can have a
    // third leg (e.g. down-left, then straight left), without any retreat.
    let in_corridor = |start: usize, end: usize, chord: Point| {
        let width = 0.022 + 0.18 * length_squared(chord).sqrt();
        let heading = unit(chord);
        points[start + 1..end]
            .iter()
            .all(|&p| cross(heading, vector(points[start], p)).abs() <= width)
    };
    for &turn in turns {
        let (a, b) = turn.axes();
        let mut score = f32::INFINITY;
        for start in 0..=hook {
            if !trimmable(a, 0, start) {
                continue;
            }
            for end in ELASTIC_STEPS - hook..=ELASTIC_STEPS {
                if !trimmable(b, end, ELASTIC_STEPS) {
                    continue;
                }
                for pivot in start + 3..=end - 3 {
                    let (first, second) = (leg(start, pivot), leg(pivot, end));
                    let Some(fit) = turn.score(first, second, short, step) else {
                        continue;
                    };
                    let end_trim = (ELASTIC_STEPS - end) as f32 * step;
                    // Only replace an elastic winner when the observed left
                    // leg is substantially longer than the discarded hook.
                    if elastic.is_some() && dot(second.chord, b) < 2. * end_trim {
                        continue;
                    }
                    // A chevron must come back from its observed horizontal
                    // extreme, not merely point the right way for one sample.
                    if matches!(turn, OrderedTurn::Reopen)
                        && points[start..=end]
                            .iter()
                            .any(|&p| dot(vector(points[pivot], p), a) > 0.027)
                    {
                        continue;
                    }
                    let fit = fit + 0.80 * (start as f32 * step + end_trim);
                    if fit < score
                        && in_corridor(start, pivot, first.chord)
                        && in_corridor(pivot, end, second.chord)
                        && !crosses_itself(&points[start..=end])
                    {
                        score = fit;
                    }
                }
            }
        }
        if score < best_score {
            runner_up = best_score;
            best_score = score;
            best = Some(turn.id());
        } else {
            runner_up = runner_up.min(score);
        }
    }
    best.map(|id| (runner_up - best_score >= ELASTIC_WIN_MARGIN).then_some(id))
        .or(elastic)
}

struct Profile {
    points: [Point; SAMPLES],
    directions: [Point; SAMPLES],
    length: f32,
}

fn resample<const N: usize>(stroke: &[Point], length: f32) -> [Point; N] {
    let mut points = [stroke[0]; N];
    points[N - 1] = stroke[stroke.len() - 1];
    let (mut index, mut traversed) = (1, 0.0);
    let mut segment = vector(stroke[0], stroke[1]);
    let mut segment_length = length_squared(segment).sqrt();
    for (sample, point) in points.iter_mut().enumerate().take(N - 1).skip(1) {
        let target = length * sample as f32 / (N - 1) as f32;
        while index + 1 < stroke.len() && traversed + segment_length < target {
            traversed += segment_length;
            index += 1;
            segment = vector(stroke[index - 1], stroke[index]);
            segment_length = length_squared(segment).sqrt();
        }
        let from = stroke[index - 1];
        let t = if segment_length > 0.0 {
            ((target - traversed) / segment_length).clamp(0.0, 1.0)
        } else {
            0.0
        };
        *point = Point::new(from.x + t * segment.x, from.y + t * segment.y);
    }
    points
}

fn unit(v: Point) -> Point {
    let len = length_squared(v).sqrt();
    if len > 1e-5 {
        Point::new(v.x / len, v.y / len)
    } else {
        Point::new(0., 0.)
    }
}

fn profile(stroke: &[Point]) -> Profile {
    let length = path_length(stroke);
    let points: [Point; SAMPLES] = resample(stroke, length);
    let directions = std::array::from_fn(|i| {
        unit(vector(
            points[i.saturating_sub(1)],
            points[(i + 1).min(SAMPLES - 1)],
        ))
    });
    Profile {
        points,
        directions,
        length,
    }
}

fn direction_error(a: Point, b: Point) -> f32 {
    if length_squared(a) == 0.0 || length_squared(b) == 0.0 {
        0.0 // Tangent undefined at the exact apex of a retrace.
    } else {
        1.0 - dot(a, b).clamp(-1.0, 1.0)
    }
}

fn distance(input: &Profile, template: &Profile) -> Option<f32> {
    let length_ratio = input.length / template.length;
    if !(0.68..=1.47).contains(&length_ratio) {
        return None;
    }
    for i in [0, SAMPLES - 1] {
        if length_squared(vector(input.points[i], template.points[i])) > 0.29 * 0.29
            || direction_error(input.directions[i], template.directions[i]) > 0.65
        {
            return None;
        }
    }

    // A narrow, monotone alignment window accommodates unequal leg lengths and
    // hand-drawn bends, without rotating or reversing the gesture or skipping a leg.
    let mut previous = [f32::INFINITY; SAMPLES + 1];
    previous[0] = 0.0;
    for i in 1..=SAMPLES {
        let mut current = [f32::INFINITY; SAMPLES + 1];
        let start = i.saturating_sub(TIME_WINDOW).max(1);
        let end = (i + TIME_WINDOW).min(SAMPLES);
        for j in start..=end {
            let position = length_squared(vector(input.points[i - 1], template.points[j - 1]));
            let direction = direction_error(input.directions[i - 1], template.directions[j - 1]);
            current[j] =
                position + 0.045 * direction + previous[j - 1].min(previous[j]).min(current[j - 1]);
        }
        previous = current;
    }
    Some((previous[SAMPLES] / SAMPLES as f32).sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidates() -> Vec<(&'static str, &'static [Point])> {
        PRESETS
            .iter()
            .map(|preset| (preset.id, preset.shape))
            .collect()
    }

    fn expect(raw: &[Point], id: &str) {
        assert_eq!(
            recognize(raw, &candidates()).map(|i| PRESETS[i].id),
            Some(id)
        );
    }

    #[test]
    fn near_duplicate_templates_are_detected_without_merging_reversed_strokes() {
        let left = [Point::new(80.0, 0.0), Point::new(0.0, 0.0)];
        let left_noisy = [Point::new(300.0, 20.0), Point::new(100.0, 18.0)];
        let right = [left[1], left[0]];
        assert!(similar_templates(&left, &left_noisy));
        assert!(!similar_templates(&left, &right));
    }

    #[test]
    fn recognizes_every_preset_at_different_scales_and_positions() {
        for preset in PRESETS {
            expect(preset.shape, preset.id);
            for scale in [0.22, 0.75, 2.8] {
                let translated: Vec<_> = preset
                    .shape
                    .iter()
                    .map(|p| Point::new(-510.0 + p.x * scale, 240.0 + p.y * scale))
                    .collect();
                expect(&translated, preset.id);
            }
        }
    }

    #[test]
    fn recording_uses_longer_bounding_box_side_not_total_distance() {
        let origin = Point::new(20., 20.);
        assert!(clean_recording(&[origin, Point::new(35., 35.)]).is_err());
        assert!(clean_recording(&[origin, Point::new(36., 20.)]).is_ok());
        expect(&[origin, Point::new(36., 36.)], "down-right");
    }

    #[test]
    fn input_minimum_is_twelve_pixels_but_recordings_still_need_sixteen() {
        let origin = Point::new(20., 20.);
        assert_eq!(
            recognize(&[origin, Point::new(31., 31.)], &candidates()),
            None
        );
        let small = [origin, Point::new(32., 32.)];
        expect(&small, "down-right");
        assert!(clean_recording(&small).is_err());
    }

    #[test]
    fn only_navigation_and_refresh_are_enabled_by_default() {
        let defaults: Vec<_> = PRESETS
            .iter()
            .filter(|preset| !preset.default_key.is_empty())
            .map(|preset| (preset.id, preset.default_key))
            .collect();
        assert_eq!(
            defaults,
            [
                ("left", "Alt+Left"),
                ("right", "Alt+Right"),
                ("refresh", "Ctrl+R")
            ]
        );
    }

    #[test]
    fn tolerates_jitter_uneven_speed_rounded_corners_and_unequal_legs() {
        let l = [
            Point::new(20., 10.),
            Point::new(20., 10.),
            Point::new(19., 16.),
            Point::new(21., 42.),
            Point::new(19., 70.),
            Point::new(20., 86.),
            Point::new(23., 93.),
            Point::new(29., 97.),
            Point::new(55., 99.),
            Point::new(81., 96.),
        ];
        expect(&l, "l");
        let left = [
            Point::new(201., 40.),
            Point::new(200., 39.),
            Point::new(184., 41.),
            Point::new(183., 42.),
            Point::new(100., 47.),
        ];
        expect(&left, "left");
        let refresh = [
            Point::new(215., 25.),
            Point::new(160., 52.),
            Point::new(125., 71.),
            Point::new(130., 76.),
            Point::new(167., 95.),
            Point::new(214., 112.),
        ];
        expect(&refresh, "refresh");
        let w = [
            Point::new(15., 30.),
            Point::new(27., 53.),
            Point::new(45., 75.),
            Point::new(59., 50.),
            Point::new(78., 29.),
            Point::new(95., 55.),
            Point::new(108., 77.),
            Point::new(122., 61.),
            Point::new(139., 36.),
        ];
        expect(&w, "w");
    }

    fn chevron(left_first: bool, angles: [f32; 2], lengths: [f32; 2]) -> [Point; 3] {
        let sign = if left_first { -1.0 } else { 1.0 };
        let [a, b] = angles.map(f32::to_radians);
        let start = Point::new(300.0, -200.0);
        let turn = Point::new(
            start.x + sign * lengths[0] * a.cos(),
            start.y + lengths[0] * a.sin(),
        );
        let end = Point::new(
            turn.x - sign * lengths[1] * b.cos(),
            turn.y + lengths[1] * b.sin(),
        );
        [start, turn, end]
    }

    fn lerp(a: Point, b: Point, t: f32) -> Point {
        Point::new(a.x + t * (b.x - a.x), a.y + t * (b.y - a.y))
    }

    fn rounded_with_jitter([start, turn, end]: [Point; 3]) -> Vec<Point> {
        let entry = lerp(start, turn, 0.79);
        let exit = lerp(turn, end, 0.21);
        let mut points = vec![start, start];
        for t in [0.06, 0.20, 0.50, 0.86] {
            points.push(lerp(start, entry, t));
        }
        for i in 0..=8 {
            let t = i as f32 / 8.0;
            points.push(lerp(lerp(entry, turn, t), lerp(turn, exit, t), t));
        }
        for t in [0.11, 0.36, 0.71, 0.98] {
            points.push(lerp(exit, end, t));
        }
        for (i, point) in points.iter_mut().enumerate().skip(2) {
            point.x += (i as f32 * 2.1).sin() * 0.7;
            point.y += (i as f32 * 1.7).cos() * 0.6;
        }
        points.push(end);
        points
    }

    #[test]
    fn recognizes_chevrons_by_order_across_angles_lengths_and_rounded_turns() {
        for (left_first, id) in [(true, "refresh"), (false, "reopen")] {
            for angles in [[18.0, 18.0], [70.0, 70.0], [18.0, 70.0], [70.0, 18.0]] {
                for lengths in [[100.0, 100.0], [55.0, 165.0], [165.0, 55.0]] {
                    let stroke = chevron(left_first, angles, lengths);
                    for raw in [stroke.to_vec(), rounded_with_jitter(stroke)] {
                        assert_eq!(
                            recognize(&raw, &candidates()).map(|i| PRESETS[i].id),
                            Some(id),
                            "{id}, angles {angles:?}, lengths {lengths:?}, {} samples",
                            raw.len(),
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn tolerates_slight_cardinal_tilt_without_guessing_at_the_diagonal_boundary() {
        let minor = 100.0 * 15.0_f32.to_radians().tan();
        let start = Point::new(300.0, -200.0);
        for (x, y, id) in [
            (-100., minor, "left"),
            (100., -minor, "right"),
            (minor, -100., "up"),
            (-minor, 100., "down"),
        ] {
            let stroke = [start, Point::new(start.x + x, start.y + y)];
            expect(&stroke, id);
            let preset = PRESETS.iter().find(|preset| preset.id == id).unwrap();
            assert!(conflicts_with_preset(&stroke, preset));
        }
        for slope in [0.4, 0.5] {
            let uncertain = [start, Point::new(start.x + 100., start.y + 100. * slope)];
            assert_eq!(recognize(&uncertain, &candidates()), None);
        }
    }

    #[test]
    fn refresh_rejects_wrong_order_direction_and_extra_legs() {
        let refresh = PRESETS.iter().find(|p| p.id == "refresh").unwrap();
        let only_refresh = [(refresh.id, refresh.shape)];
        let stroke = chevron(true, [31.0, 60.0], [100.0, 88.0]);
        let [start, turn, end] = stroke;
        let reverse = [end, turn, start];
        let repeated = [start, turn, end, turn, end];
        let extra = [start, turn, end, Point::new(end.x + 75.0, end.y)];
        let rd_ru = [
            Point::new(0., 0.),
            Point::new(100., 70.),
            Point::new(200., 0.),
        ];
        let l = [
            Point::new(10., 0.),
            Point::new(10., 100.),
            Point::new(120., 100.),
        ];
        expect(&l, "l");
        expect(&stroke[..2], "down-left");
        for wrong in [
            &stroke[..2],
            &chevron(false, [31.0, 60.0], [100.0, 88.0]),
            &reverse,
            &repeated,
            &extra,
            &rd_ru,
            &l,
        ] {
            assert_eq!(recognize(wrong, &only_refresh), None, "{wrong:?}");
        }
        for unknown in [&reverse[..], &repeated, &extra, &rd_ru] {
            assert_eq!(recognize(unknown, &candidates()), None, "{unknown:?}");
        }
    }

    #[test]
    fn omitted_preset_does_not_win_and_its_path_can_be_rerecorded() {
        let refresh = PRESETS.iter().find(|p| p.id == "refresh").unwrap();
        let reopen = PRESETS.iter().find(|p| p.id == "reopen").unwrap();
        let raw = chevron(true, [18.0, 70.0], [55.0, 165.0]);
        let recorded = clean_recording(&raw).unwrap();
        assert!(!similar_templates(&recorded, refresh.shape));
        assert!(conflicts_with_preset(&recorded, refresh));
        assert!(!conflicts_with_preset(&recorded, reopen));

        let mut visible = candidates();
        visible.retain(|(id, _)| *id != refresh.id);
        assert_eq!(recognize(&raw, &visible), None);
        let steep = chevron(true, [70., 70.], [55., 165.]);
        assert_eq!(recognize(&steep, &visible), None); // no fallthrough to `down`
        visible.push(("my-refresh", &recorded));
        assert_eq!(recognize(&raw, &visible), Some(visible.len() - 1));
        // Reintroducing a conflicting preset does not silently choose an action.
        visible.push((refresh.id, refresh.shape));
        assert_eq!(recognize(&raw, &visible), None);
        visible.reverse();
        assert_eq!(recognize(&raw, &visible), None);
        assert_eq!(recognize(&raw, &[(refresh.id, &[])]), None);
    }

    #[test]
    fn preserves_retraces_and_distinguishes_direction_and_prefixes() {
        let retrace = [
            Point::new(50., 100.),
            Point::new(47., 64.),
            Point::new(46., 12.),
            Point::new(49., 27.),
            Point::new(52., 83.),
        ];
        expect(&retrace, "up-down");
        expect(&retrace[..3], "up");
        expect(&retrace[2..], "down");
        expect(&[Point::new(100., 0.), Point::new(0., 0.)], "left");
        expect(&[Point::new(0., 0.), Point::new(100., 0.)], "right");
        let left_down = [
            Point::new(100., 0.),
            Point::new(0., 0.),
            Point::new(0., 90.),
        ];
        expect(&left_down, "left-down");
        assert_eq!(recognize(&left_down, &[("left", &left_down[..2])]), None);
        let interior_reversal = [
            Point::new(0., 0.),
            Point::new(80., 0.),
            Point::new(45., 0.),
            Point::new(130., 0.),
        ];
        assert_eq!(clean_recording(&interior_reversal).unwrap().len(), 4);
    }

    #[test]
    fn cleans_and_recognizes_saved_custom_templates() {
        let raw = [
            Point::new(80., 12.),
            Point::new(50., 11.),
            Point::new(20., 20.),
            Point::new(15., 57.),
            Point::new(28., 80.),
            Point::new(78., 83.),
        ];
        let cleaned = clean_recording(&raw).unwrap();
        assert!(cleaned.iter().all(|p| p.x.abs() <= 0.5 && p.y.abs() <= 0.5));
        assert!(cleaned[0].x > cleaned[1].x);
        let mut templates = candidates();
        assert_eq!(recognize(&raw, &templates), None);
        templates.push(("invalid", &[]));
        templates.push(("custom", &cleaned));
        let another_recording: Vec<_> = raw
            .iter()
            .map(|p| Point::new(p.x * 3. + 20., p.y * 3. - 10.))
            .collect();
        assert_eq!(
            recognize(&another_recording, &templates),
            Some(PRESETS.len() + 1)
        );

        let line = clean_recording(&[Point::new(10., 20.), Point::new(110., 70.)]).unwrap();
        assert_eq!(line, [Point::new(-0.5, -0.25), Point::new(0.5, 0.25)]);
    }

    fn hand_drawn_samples() -> Vec<(&'static str, &'static str, Vec<Point>)> {
        // Deliberately asymmetric sampled curves in screen coordinates. These
        // aren't rotated/scaled copies of the presets or of each other.
        type Sample = (&'static str, &'static str, &'static [(i16, i16)]);
        let samples: &[Sample] = &[
            (
                "wide L with start hook",
                "l",
                &[
                    (11, 6),
                    (5, 7),
                    (3, 19),
                    (6, 44),
                    (11, 63),
                    (20, 80),
                    (36, 93),
                    (60, 100),
                    (85, 103),
                    (106, 100),
                ],
            ),
            (
                "tall L with short finish",
                "l",
                &[
                    (7, 1),
                    (0, 11),
                    (0, 34),
                    (6, 61),
                    (3, 92),
                    (8, 117),
                    (14, 131),
                    (29, 138),
                    (43, 137),
                    (46, 133),
                ],
            ),
            (
                "short approach into long tilted finish",
                "l",
                &[
                    (0, 0),
                    (-3, 10),
                    (-5, 26),
                    (0, 39),
                    (11, 45),
                    (32, 50),
                    (65, 52),
                    (105, 65),
                    (124, 65),
                ],
            ),
            (
                "left chevron with wide bottom turn",
                "refresh",
                &[
                    (100, 8),
                    (88, 9),
                    (69, 12),
                    (49, 24),
                    (35, 40),
                    (29, 53),
                    (32, 67),
                    (47, 80),
                    (66, 100),
                    (72, 109),
                ],
            ),
            (
                "left chevron light second stroke",
                "refresh",
                &[
                    (130, 2),
                    (123, -3),
                    (108, 3),
                    (83, 15),
                    (56, 28),
                    (24, 53),
                    (10, 69),
                    (9, 77),
                    (18, 87),
                    (30, 91),
                    (39, 99),
                ],
            ),
            (
                "chevron right with drifting tip",
                "reopen",
                &[
                    (0, 2),
                    (13, 0),
                    (28, 10),
                    (53, 21),
                    (65, 37),
                    (70, 49),
                    (64, 63),
                    (56, 72),
                    (37, 85),
                    (12, 90),
                    (3, 99),
                ],
            ),
            (
                "up then down around a U-turn",
                "up-down",
                &[
                    (30, 115),
                    (25, 108),
                    (22, 90),
                    (15, 62),
                    (16, 35),
                    (21, 18),
                    (32, 10),
                    (44, 18),
                    (50, 37),
                    (58, 60),
                    (54, 81),
                    (60, 93),
                ],
            ),
            (
                "up with short off-axis retrace",
                "up-down",
                &[
                    (42, 147),
                    (38, 142),
                    (39, 120),
                    (30, 91),
                    (32, 63),
                    (29, 32),
                    (30, 13),
                    (36, 7),
                    (45, 14),
                    (49, 30),
                    (58, 44),
                    (58, 49),
                ],
            ),
            (
                "uneven W with rounded valleys",
                "w",
                &[
                    (0, 0),
                    (8, 16),
                    (17, 37),
                    (28, 52),
                    (39, 51),
                    (51, 25),
                    (62, 12),
                    (71, 12),
                    (84, 29),
                    (103, 62),
                    (117, 72),
                    (128, 65),
                    (137, 46),
                    (142, 40),
                ],
            ),
            (
                "W with long opening and short middle",
                "w",
                &[
                    (-4, 2),
                    (3, 1),
                    (19, 13),
                    (40, 40),
                    (59, 67),
                    (69, 70),
                    (76, 62),
                    (82, 44),
                    (91, 40),
                    (99, 48),
                    (109, 67),
                    (123, 75),
                    (136, 67),
                    (154, 42),
                    (166, 35),
                ],
            ),
            (
                "W with steep opening and shallow middle",
                "w",
                &[
                    (3, 1),
                    (-1, 8),
                    (2, 25),
                    (9, 47),
                    (15, 62),
                    (25, 66),
                    (43, 53),
                    (53, 43),
                    (66, 44),
                    (84, 63),
                    (104, 82),
                    (119, 86),
                    (131, 78),
                    (135, 64),
                    (147, 49),
                    (153, 50),
                ],
            ),
            (
                "asymmetric W with clipped final hook",
                "w",
                &[
                    (0, 4),
                    (12, 35),
                    (27, 64),
                    (38, 74),
                    (50, 71),
                    (71, 46),
                    (90, 31),
                    (100, 34),
                    (112, 48),
                    (129, 82),
                    (137, 86),
                    (145, 79),
                    (155, 55),
                    (163, 54),
                    (160, 59),
                ],
            ),
            (
                "close with right drift before turning left",
                "close",
                &[
                    (114, 0),
                    (118, 11),
                    (130, 25),
                    (134, 54),
                    (129, 79),
                    (116, 90),
                    (93, 90),
                    (60, 85),
                    (40, 88),
                    (13, 82),
                    (8, 77),
                ],
            ),
            (
                "left then down with a wide bend",
                "left-down",
                &[
                    (136, 0),
                    (125, -6),
                    (102, 0),
                    (71, 3),
                    (43, 8),
                    (29, 15),
                    (21, 26),
                    (18, 45),
                    (10, 62),
                    (13, 75),
                ],
            ),
            (
                "right then down with slanted arms",
                "right-down",
                &[
                    (2, 8),
                    (0, 1),
                    (17, -1),
                    (39, 6),
                    (71, 3),
                    (100, 10),
                    (115, 24),
                    (110, 46),
                    (116, 65),
                    (121, 94),
                ],
            ),
            (
                "right then up with early sag",
                "right-up",
                &[
                    (0, 110),
                    (10, 113),
                    (34, 122),
                    (62, 119),
                    (90, 116),
                    (108, 105),
                    (117, 89),
                    (115, 71),
                    (124, 49),
                    (121, 19),
                    (114, 15),
                ],
            ),
            (
                "up then left with a short horizontal",
                "up-left",
                &[
                    (106, 152),
                    (110, 137),
                    (107, 114),
                    (111, 84),
                    (101, 62),
                    (100, 43),
                    (91, 30),
                    (75, 27),
                    (58, 28),
                    (47, 24),
                ],
            ),
            (
                "up then right with bent rise",
                "up-right",
                &[
                    (0, 104),
                    (-5, 92),
                    (-1, 66),
                    (7, 40),
                    (14, 25),
                    (28, 16),
                    (53, 13),
                    (78, 18),
                    (104, 19),
                    (111, 16),
                ],
            ),
            (
                "accent with an uneven rounded cap",
                "caret",
                &[
                    (-1, 99),
                    (-6, 94),
                    (4, 73),
                    (16, 61),
                    (27, 39),
                    (46, 21),
                    (63, 14),
                    (75, 23),
                    (91, 35),
                    (103, 58),
                    (127, 64),
                ],
            ),
        ];
        samples
            .iter()
            .map(|&(label, id, coords)| {
                (
                    label,
                    id,
                    coords
                        .iter()
                        .map(|&(x, y)| Point::new(x.into(), y.into()))
                        .collect(),
                )
            })
            .collect()
    }

    #[test]
    fn elastic_legs_recognize_hand_drawn_curves() {
        let candidates = candidates();
        let mut missed = Vec::new();
        for (label, id, raw) in hand_drawn_samples() {
            let result = recognize(&raw, &candidates).map(|i| candidates[i].0);
            if result != Some(id) {
                missed.push((label, id, result));
            }
        }
        assert!(missed.is_empty(), "missed samples: {missed:#?}");
    }

    #[test]
    fn elastic_legs_reject_wrong_order_prefixes_and_extra_turns() {
        let candidates = candidates();
        let samples = hand_drawn_samples();
        let sample = |label| &samples.iter().find(|sample| sample.0 == label).unwrap().2;
        let l = sample("wide L with start hook");
        let w = sample("W with steep opening and shallow middle");
        let refresh = sample("left chevron with wide bottom turn");
        let reversed_l: Vec<_> = l.iter().copied().rev().collect();
        let reversed_refresh: Vec<_> = refresh.iter().copied().rev().collect();
        let mut extra_turn = l.clone();
        extra_turn.extend([
            Point::new(109., 85.),
            Point::new(115., 57.),
            Point::new(119., 40.),
        ]);
        let mut crossed = w.clone();
        crossed.push(Point::new(10., 28.));
        for (label, raw) in [
            ("reverse L", reversed_l.as_slice()),
            ("reverse chevron", reversed_refresh.as_slice()),
            ("W missing its final rise", &w[..12]),
            ("L followed by a third leg", &extra_turn),
            ("crossed W", &crossed),
        ] {
            assert_eq!(
                recognize(raw, &candidates).map(|i| candidates[i].0),
                None,
                "{label}"
            );
        }
        for (id, raw) in [("l", &l[..5]), ("refresh", &refresh[..6]), ("w", &w[..12])] {
            let only = [*candidates
                .iter()
                .find(|(candidate, _)| *candidate == id)
                .unwrap()];
            assert_eq!(recognize(raw, &only), None, "prefix of {id}");
        }
        let swipe = [
            Point::new(0., 0.),
            Point::new(45., 4.),
            Point::new(107., 1.),
            Point::new(114., 8.),
        ];
        expect(&swipe, "right");
        let almost_diagonal = [
            Point::new(0., 0.),
            Point::new(18., 19.),
            Point::new(44., 42.),
            Point::new(72., 65.),
            Point::new(100., 87.),
        ];
        expect(&almost_diagonal, "down-right");
        let only_multi: Vec<_> = candidates
            .iter()
            .copied()
            .filter(|(id, _)| preset_directions(id).unwrap().len() > 1)
            .collect();
        assert_eq!(recognize(&swipe, &only_multi), None);
        assert_eq!(recognize(&almost_diagonal, &only_multi), None);
    }

    #[test]
    fn elastic_legs_use_coarse_compaction_for_dense_pixel_stairs() {
        let mut point = Point::new(0., 0.);
        let mut raw = vec![point];
        let mut leg_ends = Vec::new();
        for (steps, dy) in [(7, 1.), (5, -1.), (7, 1.), (5, -1.)] {
            for _ in 0..steps {
                point.x += 1.;
                raw.push(point);
                point.y += dy;
                raw.push(point);
            }
            leg_ends.push(raw.len());
        }
        let points = normalize(&raw, f64::from(MIN_RAW_SPAN)).unwrap();
        assert!(compact(&points, DIRECTION_SIMPLIFY_ERROR, DIRECTION_MIN_BACKTRACK).is_err());
        assert!(compact(&points, SIMPLIFY_ERROR, MIN_BACKTRACK).is_ok());
        expect(&raw, "w");
        assert_eq!(recognize(&raw[..leg_ends[2]], &candidates()), None);
        raw.push(Point::new(3., 2.));
        assert_eq!(recognize(&raw, &candidates()), None);
    }

    #[test]
    fn elastic_omitted_presets_and_custom_collisions_are_not_remapped() {
        let (_, id, raw) = &hand_drawn_samples()[0];
        let preset = PRESETS.iter().find(|p| p.id == *id).unwrap();
        let cleaned = clean_recording(raw).unwrap();
        assert!(!similar_templates(&cleaned, preset.shape));
        assert!(conflicts_with_preset(&cleaned, preset));
        let mut visible = candidates();
        visible.retain(|(id, _)| *id != preset.id);
        assert_eq!(recognize(raw, &visible), None);
        assert_eq!(recognize(raw, &[(preset.id, &[])]), None);
        visible.push(("my-own-l", &cleaned));
        assert_eq!(recognize(raw, &visible), Some(visible.len() - 1));
        visible.push((preset.id, preset.shape));
        assert_eq!(recognize(raw, &visible), None);
        visible.reverse();
        assert_eq!(recognize(raw, &visible), None);
        assert_eq!(recognize(raw, &[(preset.id, preset.shape); 2]), None);
    }

    #[test]
    fn elastic_competing_presets_need_a_clear_margin() {
        let raw = [
            (49., 5.),
            (43., 0.),
            (37.8, 25.),
            (33., 51.),
            (30., 69.),
            (42., 80.),
            (61., 90.),
            (85., 98.),
            (106., 101.),
            (100., 107.),
        ]
        .map(|(x, y)| Point::new(x, y));
        let stroke = compact(
            &normalize(&raw, 0.).unwrap(),
            DIRECTION_SIMPLIFY_ERROR,
            DIRECTION_MIN_BACKTRACK,
        )
        .unwrap();
        assert!(!direction_fits(&stroke).has_strict_turn());
        assert_eq!(elastic_alignment(&stroke, false), Some(None));
        assert_eq!(recognize(&raw, &candidates()), None);
        for id in ["l", "refresh"] {
            let preset = PRESETS.iter().find(|preset| preset.id == id).unwrap();
            assert_eq!(recognize(&raw, &[(preset.id, preset.shape)]), None);
        }
    }

    fn trace(coords: &[(i16, i16)]) -> Vec<Point> {
        coords
            .iter()
            .map(|&(x, y)| Point::new(x.into(), y.into()))
            .collect()
    }

    #[test]
    fn ordered_turn_recovers_short_rounded_unequal_legs() {
        // Reconstructed screen-space strokes, not exact preset polylines.
        // 0.3.1 mislabeled the first as up-right and missed the others.
        let samples: &[(&str, &[(i16, i16)])] = &[
            (
                "up-left",
                &[
                    (482, 351),
                    (483, 354),
                    (486, 353),
                    (483, 335),
                    (483, 311),
                    (486, 281),
                    (480, 265),
                    (471, 258),
                    (461, 257),
                    (455, 254),
                    (459, 254),
                    (462, 254),
                ],
            ),
            (
                "up-left",
                &[
                    (530, 760),
                    (533, 770),
                    (531, 749),
                    (534, 724),
                    (530, 693),
                    (532, 671),
                    (531, 649),
                    (527, 638),
                    (516, 637),
                    (508, 642),
                    (512, 642),
                    (517, 644),
                ],
            ),
            (
                "reopen",
                &[
                    (203, 187),
                    (198, 187),
                    (206, 190),
                    (227, 199),
                    (258, 221),
                    (285, 239),
                    (299, 255),
                    (300, 265),
                    (292, 268),
                    (274, 269),
                    (251, 272),
                    (243, 273),
                    (250, 271),
                ],
            ),
            (
                "reopen",
                &[
                    (81, 36),
                    (101, 45),
                    (142, 60),
                    (178, 81),
                    (200, 98),
                    (205, 104),
                    (200, 108),
                    (188, 108),
                    (183, 108),
                    (188, 109),
                ],
            ),
            (
                "reopen",
                &[
                    (710, 382),
                    (708, 378),
                    (721, 384),
                    (747, 396),
                    (778, 417),
                    (804, 432),
                    (813, 443),
                    (814, 447),
                    (809, 451),
                    (800, 453),
                    (782, 452),
                    (767, 446),
                    (761, 445),
                    (768, 448),
                ],
            ),
        ];
        for &(id, coords) in samples {
            expect(&trace(coords), id);
        }
    }

    #[test]
    fn ordered_turn_rejects_wrong_order_third_legs_and_swipe_kinks() {
        type Case = (&'static str, &'static [(i16, i16)], Option<&'static str>);
        let cases: &[Case] = &[
            (
                "up-left",
                &[
                    (225, 340),
                    (173, 344),
                    (138, 342),
                    (120, 332),
                    (115, 315),
                    (118, 275),
                    (119, 242),
                ],
                None,
            ),
            (
                "up-left",
                &[
                    (355, 525),
                    (355, 497),
                    (357, 456),
                    (360, 409),
                    (359, 378),
                    (357, 368),
                    (353, 362),
                ],
                Some("up"),
            ),
            (
                "up-left",
                &[
                    (140, 130),
                    (141, 100),
                    (142, 70),
                    (140, 38),
                    (133, 29),
                    (114, 27),
                    (90, 26),
                    (85, 31),
                    (88, 55),
                    (93, 78),
                ],
                None,
            ),
            (
                "reopen",
                &[
                    (243, 273),
                    (251, 272),
                    (274, 269),
                    (292, 268),
                    (300, 265),
                    (299, 255),
                    (285, 239),
                    (258, 221),
                    (227, 199),
                    (206, 190),
                    (203, 187),
                ],
                None,
            ),
            (
                "reopen",
                &[
                    (81, 36),
                    (101, 45),
                    (142, 60),
                    (178, 81),
                    (200, 98),
                    (205, 102),
                    (199, 104),
                ],
                Some("down-right"),
            ),
            (
                "reopen",
                &[
                    (10, 30),
                    (32, 43),
                    (55, 59),
                    (77, 76),
                    (94, 92),
                    (82, 82),
                    (60, 66),
                    (31, 48),
                ],
                None,
            ),
            // Substantial same-way movement after the chevron's return isn't a hook.
            (
                "reopen",
                &[(300, -200), (386, -148), (342, -72), (267, -72)],
                None,
            ),
        ];
        let candidates = candidates();
        for &(id, coords, expected) in cases {
            let raw = trace(coords);
            let only = [*candidates
                .iter()
                .find(|(candidate, _)| *candidate == id)
                .unwrap()];
            assert_eq!(recognize(&raw, &only), None, "{id}: {coords:?}");
            assert_eq!(
                recognize(&raw, &candidates).map(|i| candidates[i].0),
                expected,
                "{coords:?}"
            );
        }
    }

    #[test]
    fn ordered_turn_preserves_close_vs_reopen_ambiguity() {
        let raw = trace(&[
            (525, 155),
            (523, 152),
            (530, 166),
            (543, 194),
            (552, 218),
            (562, 247),
            (566, 262),
            (564, 270),
            (554, 276),
            (546, 276),
            (538, 280),
            (541, 274),
        ]);
        let candidates = candidates();
        assert_eq!(recognize(&raw, &candidates), None);
        for id in ["close", "reopen"] {
            let only = [*candidates
                .iter()
                .find(|(candidate, _)| *candidate == id)
                .unwrap()];
            assert_eq!(recognize(&raw, &only), None);
        }
    }

    #[test]
    fn rejects_invalid_unknown_and_ambiguous_strokes() {
        let tiny = [Point::new(3., 3.), Point::new(8., 6.)];
        for invalid in [&[][..], &tiny[..1], &tiny[..]] {
            assert!(clean_recording(invalid).is_err());
            assert_eq!(recognize(invalid, &candidates()), None);
        }
        assert!(clean_recording(&[Point::new(1., 1.), Point::new(f32::NAN, 24.)]).is_err());
        assert!(clean_recording(&[Point::new(-f32::MAX, 0.), Point::new(f32::MAX, 0.)]).is_ok());
        let scribble: Vec<_> = (0..28)
            .flat_map(|_| {
                [
                    Point::new(0., 0.),
                    Point::new(80., 90.),
                    Point::new(-30., 100.),
                ]
            })
            .collect();
        assert_eq!(recognize(&scribble, &candidates()), None);
        let square = [
            Point::new(0., 0.),
            Point::new(100., 0.),
            Point::new(100., 100.),
            Point::new(0., 100.),
            Point::new(0., 0.),
        ];
        assert_eq!(recognize(&square, &candidates()), None);
        let almost_w = [
            Point::new(0., 0.),
            Point::new(35., 48.),
            Point::new(70., 0.),
            Point::new(105., 48.),
        ];
        assert_eq!(recognize(&almost_w, &candidates()), None);
        let right = [Point::new(0., 0.), Point::new(100., 0.)];
        assert_eq!(recognize(&right, &[("a", &right), ("b", &right)]), None);
        let in_between = [Point::new(0., 0.), Point::new(100., 50.)];
        assert_eq!(recognize(&in_between, &candidates()), None);
    }
}
