//! The 5 m destination margin measured on the ground, against a local east-north-up frame built
//! from GRS80 alone, at the corners of the area UTM-K judges (`simi_geo::in_area`). UTM-K grid
//! metres differ from ground metres by the scale factor; inside the area the margin stays within
//! 1 cm of 5 m.

use ops_api::{FenceKind, FenceName, Position, Sysid};
use ops_vehicle::fence::{AppliesTo, ClampResult, Fence, FenceSet, Margin, clamp};
use simi_geo::tm::{AREA_MARGIN_DEG, AREA_OF_USE};
use simi_geo::{LonLat, Utmk, ValidPolygon, from_utmk, in_area, to_utmk};

const A: f64 = 6_378_137.0;
const F: f64 = 1.0 / 298.257_222_101;

fn ecef(p: LonLat) -> [f64; 3] {
    let e2 = F * (2.0 - F);
    let (lat, lon) = (p.lat.to_radians(), p.lon.to_radians());
    let n = A / (1.0 - e2 * lat.sin().powi(2)).sqrt();
    [
        n * lat.cos() * lon.cos(),
        n * lat.cos() * lon.sin(),
        n * (1.0 - e2) * lat.sin(),
    ]
}

/// East and north of `origin`, in ground metres.
fn enu(origin: LonLat, p: LonLat) -> (f64, f64) {
    let (o, q) = (ecef(origin), ecef(p));
    let d = [q[0] - o[0], q[1] - o[1], q[2] - o[2]];
    let (lat, lon) = (origin.lat.to_radians(), origin.lon.to_radians());
    let east = -lon.sin() * d[0] + lon.cos() * d[1];
    let north = -lat.sin() * lon.cos() * d[0] - lat.sin() * lon.sin() * d[1] + lat.cos() * d[2];
    (east, north)
}

fn segment_distance(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (ex, ey) = (b.0 - a.0, b.1 - a.1);
    let t = (((p.0 - a.0) * ex + (p.1 - a.1) * ey) / (ex * ex + ey * ey)).clamp(0.0, 1.0);
    (p.0 - a.0 - t * ex).hypot(p.1 - a.1 - t * ey)
}

/// The last longitude inside the area on the parallel `lat`, walking out from 127.5E.
fn edge_lon(lat: f64, toward: f64) -> f64 {
    let (mut inside, mut outside) = (127.5, toward);
    for _ in 0..60 {
        let mid = (inside + outside) / 2.0;
        if in_area(LonLat { lon: mid, lat }) {
            inside = mid;
        } else {
            outside = mid;
        }
    }
    inside
}

fn offset(c: LonLat, u: f64, v: f64) -> LonLat {
    let p = to_utmk(c);
    from_utmk(Utmk {
        x: p.x + u,
        y: p.y + v,
    })
}

fn position(p: LonLat) -> Position {
    Position {
        lat_deg: p.lat,
        lon_deg: p.lon,
    }
}

#[test]
fn the_margin_is_5_m_on_the_ground_to_a_centimetre_at_the_area_corners() {
    let [west, south, east, north] = AREA_OF_USE;
    let inset = 0.01;
    let mut corners = Vec::new();
    for lat in [
        south - AREA_MARGIN_DEG + inset,
        north + AREA_MARGIN_DEG - inset,
    ] {
        corners.push(LonLat {
            lon: edge_lon(lat, west - 5.0) + inset,
            lat,
        });
        corners.push(LonLat {
            lon: edge_lon(lat, east + 5.0) - inset,
            lat,
        });
    }
    corners.push(LonLat {
        lon: 127.5,
        lat: 38.0,
    });

    for centre in corners {
        let ring: Vec<LonLat> = [
            (-100.0, -100.0),
            (100.0, -100.0),
            (100.0, 100.0),
            (-100.0, 100.0),
        ]
        .iter()
        .map(|&(u, v)| offset(centre, u, v))
        .collect();
        let fence = Fence::new(
            FenceName::new("square").unwrap(),
            FenceKind::KeepIn,
            ValidPolygon::from_ring(ring.clone()).expect("the corner fence is in the area"),
            AppliesTo::All,
            1,
            "test".to_owned(),
            0,
        );
        assert_eq!(fence.margin(Margin::Destination), 5.0);
        let set = FenceSet::new([fence]);
        let ground: Vec<(f64, f64)> = ring.iter().map(|&p| enu(centre, p)).collect();
        for (u, v) in [
            (300.0, 0.0),
            (-300.0, 0.0),
            (0.0, 300.0),
            (0.0, -300.0),
            (300.0, 120.0),
        ] {
            let target = offset(centre, u, v);
            let ClampResult::Clamped { applied, .. } = clamp(
                Sysid::new(1).unwrap(),
                Some(position(centre)),
                position(target),
                &set,
            ) else {
                panic!("{centre:?} toward {u} {v} is clamped");
            };
            let p = enu(
                centre,
                LonLat {
                    lon: applied.lon_deg,
                    lat: applied.lat_deg,
                },
            );
            let margin = (0..4)
                .map(|i| segment_distance(p, ground[i], ground[(i + 1) % 4]))
                .fold(f64::INFINITY, f64::min);
            assert!(
                (margin - 5.0).abs() <= 0.01,
                "{centre:?} toward {u} {v}: {margin} m on the ground"
            );
        }
    }
}
