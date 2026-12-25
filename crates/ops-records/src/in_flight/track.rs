//! The ground a flight saw: its track on the site's tangent plane, the spans of it where photos
//! may have been taken that no counted record shows, and which cells of the quality map that
//! leaves judged.
//!
//! A cell is judged only when it lies within the candidate reach of the track and no unknown span
//! reaches it. Candidate reach is what one nadir photo surely covered at the lowest planned
//! height; an unknown span reaches as far as its camera could see at the highest planned height,
//! and every cell when that camera looks at or above the horizon. Only the stretch of a span the
//! distance trigger was on (or not known to be off) is unknown: with the trigger off no shutter
//! fires.

use simi_geo::drone::{Geodetic, LocalNed};
use simi_geo::{LonLat, ValidPolygon};

/// The most points a track keeps; past it the spacing doubles and the track is thinned again.
pub(super) const MAX_POINTS: usize = 20_000;
/// The spacing a track starts with, metres.
const SPACING_M: f64 = 1.0;
/// The side of the buckets cells are looked up in, metres.
const BUCKET_M: f64 = 8.0;

/// The site's tangent plane: metres east and north of the middle of its box.
#[derive(Debug, Clone)]
pub(super) struct Plane(LocalNed);

impl Plane {
    pub(super) fn of(site: &ValidPolygon) -> Plane {
        let ring = site.ring();
        let fold = |pick: fn(&LonLat) -> f64| {
            ring.iter()
                .map(pick)
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
                    (lo.min(v), hi.max(v))
                })
        };
        let (lon, lat) = (fold(|p| p.lon), fold(|p| p.lat));
        let centre = Geodetic::new((lat.0 + lat.1) / 2.0, (lon.0 + lon.1) / 2.0, 0.0)
            .expect("a valid polygon lies on the earth");
        Plane(LocalNed::new(centre))
    }

    /// East and north, metres; `None` off the earth.
    pub(super) fn xy(&self, lat: f64, lon: f64) -> Option<(f64, f64)> {
        let [n, e, _] = self.0.to_ned(Geodetic::new(lat, lon, 0.0).ok()?);
        Some((e, n))
    }
}

/// Whether the distance trigger was on where a point was flown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Trigger {
    On,
    Off,
    /// No MISSION_CURRENT told: taken as on.
    Unknown,
}

impl Trigger {
    fn may_shoot(self) -> bool {
        self != Trigger::Off
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct TrackPoint {
    pub t_us: u64,
    pub x: f64,
    pub y: f64,
    pub trigger: Trigger,
    /// The camera's pitch there, degrees, negative below the horizon; `None` when unknown.
    pub pitch_deg: Option<f64>,
}

impl TrackPoint {
    fn at(&self) -> (f64, f64) {
        (self.x, self.y)
    }
}

/// The track, one point per `spacing_m` flown and wherever the trigger or the camera changes.
#[derive(Debug, Clone)]
pub(super) struct Track {
    points: Vec<TrackPoint>,
    spacing_m: f64,
}

impl Default for Track {
    fn default() -> Self {
        Track {
            points: Vec::new(),
            spacing_m: SPACING_M,
        }
    }
}

fn kept(last: &TrackPoint, point: &TrackPoint, spacing_m: f64) -> bool {
    (point.x - last.x).hypot(point.y - last.y) >= spacing_m
        || point.trigger != last.trigger
        || point.pitch_deg != last.pitch_deg
}

impl Track {
    pub(super) fn push(&mut self, point: TrackPoint) {
        if self
            .points
            .last()
            .is_some_and(|last| !kept(last, &point, self.spacing_m))
        {
            return;
        }
        self.points.push(point);
        while self.points.len() > MAX_POINTS {
            self.spacing_m *= 2.0;
            let mut thinned: Vec<TrackPoint> = Vec::with_capacity(self.points.len() / 2);
            let last = self.points.len() - 1;
            for (n, point) in self.points.iter().enumerate() {
                let keep = thinned
                    .last()
                    .is_none_or(|kept_last| n == last || kept(kept_last, point, self.spacing_m));
                if keep {
                    thinned.push(*point);
                }
            }
            self.points = thinned;
        }
    }

    pub(super) fn points(&self) -> &[TrackPoint] {
        &self.points
    }

    pub(super) fn len(&self) -> usize {
        self.points.len()
    }
}

/// How far a span's camera could see.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Reach {
    M(f64),
    All,
}

impl Reach {
    fn max(self, other: Reach) -> Reach {
        match (self, other) {
            (Reach::M(a), Reach::M(b)) => Reach::M(a.max(b)),
            _ => Reach::All,
        }
    }
}

/// The reaches of a flight's capture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Reaches {
    /// Half a nadir photo's footprint diagonal at the lowest planned height.
    pub candidate_m: f64,
    /// The highest planned height.
    pub unknown_agl_m: f64,
    /// Half the camera's diagonal field of view, degrees.
    pub half_diagonal_deg: f64,
    pub trigger_m: f64,
}

impl Reaches {
    /// From the manifest camera, `None` when it has no usable optics.
    pub(super) fn of(
        camera: &world_api::reshoot::ReshootCamera,
        agl_m: (f64, f64),
        trigger_m: f64,
    ) -> Option<Reaches> {
        let fx = camera.focal_length_mm / camera.sensor_width_mm * f64::from(camera.image_width_px);
        let fy =
            camera.focal_length_mm / camera.sensor_height_mm * f64::from(camera.image_height_px);
        let (half_w, half_h) = (
            f64::from(camera.image_width_px) / 2.0 / fx,
            f64::from(camera.image_height_px) / 2.0 / fy,
        );
        let tan_half = half_w.hypot(half_h);
        let reaches = Reaches {
            candidate_m: agl_m.0.min(agl_m.1) * tan_half,
            unknown_agl_m: agl_m.0.max(agl_m.1),
            half_diagonal_deg: tan_half.atan().to_degrees(),
            trigger_m,
        };
        (reaches.candidate_m.is_finite()
            && reaches.candidate_m > 0.0
            && reaches.half_diagonal_deg.is_finite())
        .then_some(reaches)
    }

    fn unknown(&self, pitch_deg: Option<f64>) -> Reach {
        let Some(pitch) = pitch_deg else {
            return Reach::All;
        };
        let off_nadir = (90.0 + pitch).abs();
        let total = off_nadir + self.half_diagonal_deg;
        if total >= 90.0 {
            Reach::All
        } else {
            Reach::M(self.unknown_agl_m * total.to_radians().tan())
        }
    }
}

/// A counted shutter where it was taken.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Shot {
    pub fc_seq: u32,
    pub t_us: u64,
    pub x: f64,
    pub y: f64,
    pub pitch_deg: Option<f64>,
}

/// What the spans are made from, up to `end_us`.
pub(super) struct Coverage<'a> {
    pub track: &'a [TrackPoint],
    /// In FC sequence order.
    pub counted: &'a [Shot],
    /// A shutter heard after the last counted one was not counted, or is not placed yet.
    pub after_last: bool,
    pub lags: &'a [(u64, u64)],
    pub end_us: u64,
    pub reaches: &'a Reaches,
}

/// What a cell is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Seen {
    Judged,
    Unknown,
    NotFlown,
}

/// One stretch of track and how far its camera could see.
#[derive(Debug, Clone, Copy)]
struct Segment {
    a: (f64, f64),
    b: (f64, f64),
    reach: Reach,
}

impl Segment {
    fn length(&self) -> f64 {
        (self.b.0 - self.a.0).hypot(self.b.1 - self.a.1)
    }
}

/// A place on a span: where, how far its camera saw, and whether the trigger may have been on.
#[derive(Debug, Clone, Copy)]
struct Stop {
    at: (f64, f64),
    reach: Reach,
    may_shoot: bool,
}

fn to_segment(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 == 0.0 {
        0.0
    } else {
        (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0)
    };
    (p.0 - (a.0 + t * dx)).hypot(p.1 - (a.1 + t * dy))
}

/// Cells by bucket.
struct Buckets {
    origin: (f64, f64),
    cols: i64,
    rows: i64,
    cells: Vec<Vec<usize>>,
}

impl Buckets {
    fn of(cells: &[(f64, f64)]) -> Buckets {
        let (mut lo, mut hi) = (
            (f64::INFINITY, f64::INFINITY),
            (f64::NEG_INFINITY, f64::NEG_INFINITY),
        );
        for c in cells {
            lo = (lo.0.min(c.0), lo.1.min(c.1));
            hi = (hi.0.max(c.0), hi.1.max(c.1));
        }
        if cells.is_empty() {
            lo = (0.0, 0.0);
            hi = (0.0, 0.0);
        }
        let cols = ((hi.0 - lo.0) / BUCKET_M).floor() as i64 + 1;
        let rows = ((hi.1 - lo.1) / BUCKET_M).floor() as i64 + 1;
        let mut buckets = Buckets {
            origin: lo,
            cols,
            rows,
            cells: vec![Vec::new(); (cols * rows) as usize],
        };
        for (n, c) in cells.iter().enumerate() {
            let (col, row) = buckets.slot(*c);
            let index = (row * cols + col) as usize;
            buckets.cells[index].push(n);
        }
        buckets
    }

    fn slot(&self, p: (f64, f64)) -> (i64, i64) {
        (
            ((p.0 - self.origin.0) / BUCKET_M).floor() as i64,
            ((p.1 - self.origin.1) / BUCKET_M).floor() as i64,
        )
    }

    /// Marks every cell within `reach` of the segment.
    fn mark(
        &self,
        cells: &[(f64, f64)],
        a: (f64, f64),
        b: (f64, f64),
        reach: f64,
        marked: &mut [bool],
    ) {
        let lo = self.slot((a.0.min(b.0) - reach, a.1.min(b.1) - reach));
        let hi = self.slot((a.0.max(b.0) + reach, a.1.max(b.1) + reach));
        for row in lo.1.max(0)..=hi.1.min(self.rows - 1) {
            for col in lo.0.max(0)..=hi.0.min(self.cols - 1) {
                for &n in &self.cells[(row * self.cols + col) as usize] {
                    if !marked[n] && to_segment(cells[n], a, b) <= reach {
                        marked[n] = true;
                    }
                }
            }
        }
    }
}

impl Coverage<'_> {
    fn flown(&self) -> &[TrackPoint] {
        let end = self.track.partition_point(|p| p.t_us <= self.end_us);
        &self.track[..end]
    }

    fn shot_stop(&self, shot: &Shot) -> Stop {
        Stop {
            at: (shot.x, shot.y),
            reach: self.reaches.unknown(shot.pitch_deg),
            may_shoot: true,
        }
    }

    fn point_stop(&self, point: &TrackPoint) -> Stop {
        Stop {
            at: point.at(),
            reach: self.reaches.unknown(point.pitch_deg),
            may_shoot: point.trigger.may_shoot(),
        }
    }

    /// The segments the trigger may have been on along `stops`.
    fn segments(stops: &[Stop]) -> Vec<Segment> {
        let one = |stop: &Stop| Segment {
            a: stop.at,
            b: stop.at,
            reach: stop.reach,
        };
        if let [only] = stops {
            return only.may_shoot.then(|| one(only)).into_iter().collect();
        }
        stops
            .windows(2)
            .filter(|w| w[0].may_shoot || w[1].may_shoot)
            .map(|w| Segment {
                a: w[0].at,
                b: w[1].at,
                reach: w[0].reach.max(w[1].reach),
            })
            .collect()
    }

    /// The track from the counted shot `from` (or the track's start) to `to` (or `end_us`).
    fn between(&self, from: Option<&Shot>, to: Option<&Shot>) -> Vec<Segment> {
        let after = |t: u64| from.is_none_or(|from| t > from.t_us);
        let before = |t: u64| to.map_or(t <= self.end_us, |to| t < to.t_us);
        let mut stops: Vec<Stop> = from.map(|shot| self.shot_stop(shot)).into_iter().collect();
        stops.extend(
            self.flown()
                .iter()
                .filter(|point| after(point.t_us) && before(point.t_us))
                .map(|point| self.point_stop(point)),
        );
        stops.extend(to.map(|shot| self.shot_stop(shot)));
        Self::segments(&stops)
    }

    /// The length the trigger may have been on after `shot`, to `end_us`.
    fn on_after(&self, shot: &Shot) -> f64 {
        self.between(Some(shot), None)
            .iter()
            .map(Segment::length)
            .sum()
    }

    /// The track over a window the feed lost frames in: the last point at or before it to the
    /// first at or after it.
    fn lag_segments(&self, (start, end): (u64, u64)) -> Vec<Segment> {
        let flown = self.flown();
        if flown.is_empty() {
            return Vec::new();
        }
        let from = flown.partition_point(|p| p.t_us <= start).saturating_sub(1);
        let to = flown
            .partition_point(|p| p.t_us < end)
            .min(flown.len() - 1)
            .max(from);
        let stops: Vec<Stop> = flown[from..=to]
            .iter()
            .map(|point| self.point_stop(point))
            .collect();
        Self::segments(&stops)
    }

    fn unknown_segments(&self) -> Vec<Segment> {
        let counted = self.counted;
        let mut segments = self.between(None, counted.first());
        for pair in counted.windows(2) {
            if pair[1].fc_seq != pair[0].fc_seq + 1 {
                segments.extend(self.between(Some(&pair[0]), Some(&pair[1])));
            }
        }
        for lag in self.lags.iter().filter(|(start, _)| *start <= self.end_us) {
            segments.extend(self.lag_segments(*lag));
        }
        if let Some(last) = counted.last()
            && (self.after_last || self.on_after(last) > self.reaches.trigger_m)
        {
            segments.extend(self.between(Some(last), None));
        }
        segments
    }

    /// What each cell (east and north, metres) is.
    pub(super) fn seen(&self, cells: &[(f64, f64)]) -> Vec<Seen> {
        let buckets = Buckets::of(cells);
        let mut unknown = vec![false; cells.len()];
        for segment in self.unknown_segments() {
            match segment.reach {
                Reach::All => {
                    unknown.fill(true);
                    break;
                }
                Reach::M(m) => buckets.mark(cells, segment.a, segment.b, m, &mut unknown),
            }
        }
        let mut near = vec![false; cells.len()];
        let flown = self.flown();
        let reach = self.reaches.candidate_m;
        if let [only] = flown {
            buckets.mark(cells, only.at(), only.at(), reach, &mut near);
        }
        for w in flown.windows(2) {
            buckets.mark(cells, w[0].at(), w[1].at(), reach, &mut near);
        }
        unknown
            .iter()
            .zip(&near)
            .map(|(unknown, near)| match (unknown, near) {
                (true, _) => Seen::Unknown,
                (false, true) => Seen::Judged,
                (false, false) => Seen::NotFlown,
            })
            .collect()
    }
}
