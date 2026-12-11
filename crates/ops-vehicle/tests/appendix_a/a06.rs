//! A-6 and its 2026-12-08 decisions, through the real fence registry types. Geometry is laid
//! out in metres on the UTM-K plane around 37.5N 127E, `u` east and `v` north.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use ops_api::{
    Availability, ClearReason, FenceBlock, FenceKind, FenceName, FieldGroup, FixType, Position,
    RejectReason, Sysid, VehicleSnapshot, Verb,
};
use ops_vehicle::fence::{AppliesTo, Fence, FenceSet, Fences};
use ops_vehicle::{AltM, Command, Delivery, Lat, Lon, VehicleEventKind, availability};
use simi_geo::{LonLat, Utmk, ValidPolygon, from_utmk, to_utmk};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, GPS_RAW_INT_DATA, GpsFixType, MavMessage,
};

use super::snapshot_builder::{Age, Snap};

use super::support;
use super::validate;

fn origin() -> Utmk {
    to_utmk(LonLat {
        lon: 127.0,
        lat: 37.5,
    })
}

fn at(u: f64, v: f64) -> Position {
    let c = origin();
    let p = from_utmk(Utmk {
        x: c.x + u,
        y: c.y + v,
    });
    Position {
        lat_deg: p.lat,
        lon_deg: p.lon,
    }
}

fn local(p: Position) -> (f64, f64) {
    let c = origin();
    let q = to_utmk(LonLat {
        lon: p.lon_deg,
        lat: p.lat_deg,
    });
    (q.x - c.x, q.y - c.y)
}

fn name(value: &str) -> FenceName {
    FenceName::new(value).unwrap()
}

fn fence(value: &str, kind: FenceKind, corners: &[(f64, f64)], applies_to: AppliesTo) -> Fence {
    let ring = corners
        .iter()
        .map(|&(u, v)| {
            let p = at(u, v);
            LonLat {
                lon: p.lon_deg,
                lat: p.lat_deg,
            }
        })
        .collect();
    Fence::new(
        name(value),
        kind,
        ValidPolygon::from_ring(ring).unwrap(),
        applies_to,
        1,
        "test".to_owned(),
        0,
    )
}

fn rect(u0: f64, v0: f64, u1: f64, v1: f64) -> Vec<(f64, f64)> {
    vec![(u0, v0), (u1, v0), (u1, v1), (u0, v1)]
}

/// A keep-in field 400 m by 200 m centred on the origin.
fn field() -> Fence {
    fence(
        "field",
        FenceKind::KeepIn,
        &rect(-200.0, -100.0, 200.0, 100.0),
        AppliesTo::All,
    )
}

/// A keep-out school 40 m square, 100 m east of the origin.
fn school() -> Fence {
    fence(
        "school",
        FenceKind::KeepOut,
        &rect(100.0, -20.0, 140.0, 20.0),
        AppliesTo::All,
    )
}

fn loaded(fences: impl IntoIterator<Item = Fence>) -> Fences {
    Fences::Loaded(Arc::new(FenceSet::new(fences)))
}

fn goto(p: Position) -> Command {
    Command::Goto {
        lat: Lat::new(p.lat_deg).unwrap(),
        lon: Lon::new(p.lon_deg).unwrap(),
        alt_m: AltM::new(30.0).unwrap(),
        permit: None,
    }
}

fn land_here(p: Position) -> Command {
    Command::LandHere {
        lat: Lat::new(p.lat_deg).unwrap(),
        lon: Lon::new(p.lon_deg).unwrap(),
    }
}

fn flying_at(u: f64, v: f64) -> VehicleSnapshot {
    let p = at(u, v);
    Snap::flying()
        .position_at(p.lat_deg, p.lon_deg, Age::Fresh)
        .build()
}

/// What validation does with a goto to `(u, v)`: `Ok(None)` unchanged, `Ok(Some)` the applied
/// point in metres, or the refusal.
fn goto_outcome(
    vehicle: &VehicleSnapshot,
    fences: &Fences,
    u: f64,
    v: f64,
) -> Result<Option<(f64, f64)>, RejectReason> {
    validate(vehicle, &goto(at(u, v)), fences, vehicle.updated.mono)
        .map(|valid| valid.adjusted().map(|clamp| local(clamp.applied)))
}

fn blocked(fence: &str, why: FenceBlock) -> RejectReason {
    RejectReason::GeofenceBlocked {
        fence: name(fence),
        why,
    }
}

fn near(a: (f64, f64), b: (f64, f64)) -> bool {
    (a.0 - b.0).hypot(a.1 - b.1) < 1e-3
}

#[test]
fn a06_goto_clamped_5m_inside() {
    let fences = loaded([field()]);
    let vehicle = flying_at(0.0, 0.0);

    for command in [goto(at(300.0, 0.0)), land_here(at(300.0, 0.0))] {
        let valid = validate(&vehicle, &command, &fences, vehicle.updated.mono).unwrap();
        let clamp = valid.adjusted().expect("adjusted");
        assert_eq!(clamp.fence, name("field"));
        assert_eq!(clamp.requested, at(300.0, 0.0));
        assert!(near(local(clamp.applied), (195.0, 0.0)), "{command:?}");
    }

    // Diagonally the path meets the 5 m band on the north edge first.
    let applied = goto_outcome(&vehicle, &fences, 300.0, 150.0)
        .unwrap()
        .unwrap();
    assert!(near(applied, (190.0, 95.0)), "{applied:?}");

    // A target already 5 m inside goes as is.
    assert_eq!(goto_outcome(&vehicle, &fences, 194.9, 0.0), Ok(None));
}

#[test]
fn a06_short_move_blocked() {
    let fences = loaded([field()]);

    let half_metre = flying_at(194.5, 0.0);
    assert_eq!(
        goto_outcome(&half_metre, &fences, 250.0, 0.0),
        Err(blocked("field", FenceBlock::ShortMove)),
        "the fence cut the move to 0.5 m"
    );

    let over_a_metre = flying_at(193.8, 0.0);
    let applied = goto_outcome(&over_a_metre, &fences, 250.0, 0.0)
        .unwrap()
        .unwrap();
    assert!(near(applied, (195.0, 0.0)), "a 1.2 m cut move goes");

    let still = flying_at(0.0, 0.0);
    assert_eq!(
        goto_outcome(&still, &fences, 0.3, 0.0),
        Ok(None),
        "an operator's own 0.3 m move goes"
    );
}

#[test]
fn a06_fence_unknown() {
    let vehicle = flying_at(0.0, 0.0);
    for command in [goto(at(10.0, 0.0)), land_here(at(10.0, 0.0))] {
        assert_eq!(
            validate(&vehicle, &command, &Fences::NotLoaded, vehicle.updated.mono).map(drop),
            Err(RejectReason::GeofenceUnknown)
        );
        assert_eq!(
            availability(&vehicle, &Fences::NotLoaded, vehicle.updated.mono).get(command.verb()),
            &Availability::Blocked(RejectReason::GeofenceUnknown)
        );
    }

    // Read and empty is no fence at all: the target goes as is (fixture `no_fence`).
    let empty = loaded([]);
    assert_eq!(goto_outcome(&vehicle, &empty, 5_000.0, -3_000.0), Ok(None));
    assert_eq!(
        availability(&vehicle, &empty, vehicle.updated.mono).get(Verb::Goto),
        &Availability::Allowed
    );
}

#[test]
fn a06_outside_fence_ignored() {
    let only_two = fence(
        "school",
        FenceKind::KeepOut,
        &rect(100.0, -20.0, 140.0, 20.0),
        AppliesTo::only(BTreeSet::from([Sysid::new(2).unwrap()])).unwrap(),
    );
    let vehicle = flying_at(0.0, 0.0);
    assert_eq!(
        goto_outcome(&vehicle, &loaded([only_two]), 200.0, 0.0),
        Ok(None),
        "a fence for vehicle 2 does not touch vehicle 1"
    );

    // A keep-out the path stays well clear of changes nothing.
    assert_eq!(
        goto_outcome(&vehicle, &loaded([school()]), 0.0, 150.0),
        Ok(None)
    );
}

/// Decision 2026-12-09. Without a fresh position the path cannot be drawn, and a target judged
/// alone may lie beyond a keep-out the straight line crosses. So when a fence applies, a goto or
/// land_here without a fresh position is refused and nothing is sent.
#[test]
fn a06_goto_refused_without_fresh_position() {
    // From the origin straight east through the school to a clear point 200 m out.
    let beyond_school = goto(at(200.0, 0.0));
    let fences = loaded([school()]);
    let fresh = flying_at(0.0, 0.0);
    assert_eq!(
        validate(&fresh, &beyond_school, &fences, fresh.updated.mono).map(drop),
        Err(blocked("school", FenceBlock::PathCrosses)),
        "with a fresh position the crossing is seen"
    );

    let four_s_later = fresh.updated.mono + Duration::from_secs(4);
    assert_eq!(
        validate(&fresh, &beyond_school, &fences, four_s_later).map(drop),
        Err(RejectReason::Stale(FieldGroup::Position)),
        "stale for 4 s"
    );
    let never_seen = Snap::flying().position_unknown().build();
    assert_eq!(
        validate(
            &never_seen,
            &beyond_school,
            &fences,
            never_seen.updated.mono
        )
        .map(drop),
        Err(RejectReason::Unknown(FieldGroup::Position)),
        "never seen"
    );
    for (vehicle, now) in [
        (&fresh, four_s_later),
        (&never_seen, never_seen.updated.mono),
    ] {
        assert!(matches!(
            availability(vehicle, &fences, now).get(Verb::Goto),
            Availability::Blocked(RejectReason::Stale(_) | RejectReason::Unknown(_))
        ));
        for verb in [Verb::Rtl, Verb::Land, Verb::ChangeSpeed] {
            assert_eq!(
                availability(vehicle, &fences, now).get(verb),
                &Availability::Allowed,
                "A-26 {verb:?} is untouched"
            );
        }
    }

    // A fence for another vehicle applies to nothing here, so the target goes as is.
    let elsewhere = fence(
        "elsewhere",
        FenceKind::KeepOut,
        &rect(100.0, -20.0, 140.0, 20.0),
        AppliesTo::only(BTreeSet::from([Sysid::new(2).unwrap()])).unwrap(),
    );
    assert_eq!(
        validate(
            &never_seen,
            &beyond_school,
            &loaded([elsewhere]),
            never_seen.updated.mono
        )
        .map(drop),
        Ok(())
    );
    assert_eq!(
        validate(
            &never_seen,
            &beyond_school,
            &loaded([]),
            never_seen.updated.mono
        )
        .map(drop),
        Ok(()),
        "no fence registered"
    );
}

#[test]
fn a06_outside_the_utmk_area_refused() {
    let fences = loaded([field()]);
    let dubai = Position {
        lat_deg: 25.2,
        lon_deg: 55.27,
    };
    let here = flying_at(0.0, 0.0);
    let outside = Err(blocked("field", FenceBlock::OutsideArea));
    assert_eq!(
        validate(&here, &goto(dubai), &fences, here.updated.mono).map(drop),
        outside,
        "a target outside the area is refused, never clamped"
    );
    let abroad = Snap::flying()
        .position_at(dubai.lat_deg, dubai.lon_deg, Age::Fresh)
        .build();
    assert_eq!(
        validate(&abroad, &goto(at(0.0, 0.0)), &fences, abroad.updated.mono).map(drop),
        outside,
        "so is any move of a vehicle outside it"
    );
    assert_eq!(
        validate(&abroad, &goto(dubai), &loaded([]), abroad.updated.mono).map(drop),
        Ok(()),
        "without fences there is nothing to judge"
    );

    // A position that cannot be a fix is no position, and a fenced move needs one.
    for (lat, lon) in [(0.0, 0.0), (91.0, 127.0), (37.5, 181.0)] {
        let no_fix = Snap::flying().position_at(lat, lon, Age::Fresh).build();
        assert_eq!(
            goto_outcome(&no_fix, &fences, 0.0, 0.0),
            Err(RejectReason::Unknown(FieldGroup::Position)),
            "{lat} {lon}"
        );
    }
}

#[test]
fn a06_the_first_band_on_the_path_decides() {
    let vehicle = flying_at(0.0, 0.0);
    // The keep-out straddles the field's east side. The path meets its band at 175 m, before
    // the field's band at 195 m, and stays in both to the target. Names sort the field first.
    let field = fence(
        "a_field",
        FenceKind::KeepIn,
        &rect(-200.0, -100.0, 200.0, 100.0),
        AppliesTo::All,
    );
    let zone = fence(
        "b_zone",
        FenceKind::KeepOut,
        &rect(180.0, -50.0, 260.0, 50.0),
        AppliesTo::All,
    );
    let valid = validate(
        &vehicle,
        &goto(at(230.0, 0.0)),
        &loaded([field, zone]),
        vehicle.updated.mono,
    )
    .unwrap();
    let clamp = valid.adjusted().expect("clamped");
    assert_eq!(clamp.fence, name("b_zone"));
    assert!(near(local(clamp.applied), (175.0, 0.0)));

    // Both bands start at 95 m. The field's holds to the target, the wall's does not: the path
    // crosses the wall, whichever fence comes first by name.
    let short_field = fence(
        "a_field",
        FenceKind::KeepIn,
        &rect(-200.0, -100.0, 100.0, 100.0),
        AppliesTo::All,
    );
    let wall = fence(
        "b_wall",
        FenceKind::KeepOut,
        &rect(100.0, -20.0, 140.0, 20.0),
        AppliesTo::All,
    );
    assert_eq!(
        goto_outcome(&vehicle, &loaded([short_field, wall]), 300.0, 0.0),
        Err(blocked("b_wall", FenceBlock::PathCrosses))
    );
}

#[test]
fn a06_path_crossing_keepout_rejected() {
    let fences = loaded([school()]);
    let vehicle = flying_at(0.0, 0.0);

    assert_eq!(
        goto_outcome(&vehicle, &fences, 200.0, 0.0),
        Err(blocked("school", FenceBlock::PathCrosses)),
        "the target beyond the school is clear, the path is not"
    );
    let applied = goto_outcome(&vehicle, &fences, 120.0, 0.0)
        .unwrap()
        .unwrap();
    assert!(
        near(applied, (95.0, 0.0)),
        "a target in the school is pulled back"
    );

    // Grazing the 5 m band and leaving it again is crossing too; 6 m off is clear.
    let beside = flying_at(0.0, 23.0);
    assert_eq!(
        goto_outcome(&beside, &fences, 200.0, 23.0),
        Err(blocked("school", FenceBlock::PathCrosses))
    );
    let clear = flying_at(0.0, 26.0);
    assert_eq!(goto_outcome(&clear, &fences, 200.0, 26.0), Ok(None));

    // Leaving a keep-in zone on the way is crossing it.
    let ell = fence(
        "ell",
        FenceKind::KeepIn,
        &[
            (-100.0, -100.0),
            (100.0, -100.0),
            (100.0, 0.0),
            (0.0, 0.0),
            (0.0, 100.0),
            (-100.0, 100.0),
        ],
        AppliesTo::All,
    );
    let in_the_foot = flying_at(80.0, -50.0);
    assert_eq!(
        goto_outcome(&in_the_foot, &loaded([ell]), -50.0, 80.0),
        Err(blocked("ell", FenceBlock::PathCrosses))
    );
}

#[test]
fn a06_breached_vehicle_moves_only_outward() {
    let school = loaded([school()]);
    let toward = Err(blocked("school", FenceBlock::TowardBreach));

    let inside = flying_at(102.0, 0.0);
    assert_eq!(
        goto_outcome(&inside, &school, 120.0, 0.0),
        toward,
        "deeper in"
    );
    assert_eq!(goto_outcome(&inside, &school, 50.0, 0.0), Ok(None), "out");

    let in_band = flying_at(97.0, 0.0);
    assert_eq!(goto_outcome(&in_band, &school, 98.0, 0.0), toward);
    assert_eq!(
        goto_outcome(&in_band, &school, 97.0, 10.0),
        toward,
        "along the boundary is not away from it"
    );
    assert_eq!(goto_outcome(&in_band, &school, 60.0, 0.0), Ok(None));
    assert_eq!(
        goto_outcome(&in_band, &school, 97.0, 0.0),
        toward,
        "staying put is not away"
    );

    let field = loaded([field()]);
    let field_toward = Err(blocked("field", FenceBlock::TowardBreach));
    let edge = flying_at(197.0, 0.0);
    assert_eq!(goto_outcome(&edge, &field, 199.0, 0.0), field_toward);
    assert_eq!(goto_outcome(&edge, &field, 150.0, 0.0), Ok(None));
    let out = flying_at(210.0, 0.0);
    assert_eq!(goto_outcome(&out, &field, 0.0, 0.0), Ok(None), "back in");
    assert_eq!(goto_outcome(&out, &field, 220.0, 0.0), field_toward);
    assert_eq!(
        goto_outcome(&out, &field, 210.0, 150.0),
        field_toward,
        "a path that goes farther out on the way"
    );

    // A partial retreat goes: nearer the boundary, still on the wrong side or in the band.
    assert_eq!(goto_outcome(&out, &field, 203.0, 0.0), Ok(None), "3 m out");
    assert_eq!(goto_outcome(&out, &field, 198.0, 0.0), Ok(None), "2 m in");
    assert_eq!(
        goto_outcome(&out, &field, 209.995, 0.0),
        field_toward,
        "5 mm nearer is rounding, not a retreat"
    );
    assert_eq!(goto_outcome(&out, &field, 209.98, 0.0), Ok(None), "2 cm is");
    let deep_in_school = flying_at(110.0, 0.0);
    assert_eq!(
        goto_outcome(&deep_in_school, &school, 104.0, 0.0),
        Ok(None),
        "6 m nearer the edge of the school, still inside"
    );

    // Back in the clear interior, the rest of the path is judged as from inside.
    let west_out = flying_at(-210.0, 0.0);
    let through = goto_outcome(&west_out, &field, 209.0, 0.0);
    assert!(
        matches!(through, Ok(Some(p)) if near(p, (195.0, 0.0))),
        "through the field to 9 m beyond the far side stops 5 m inside it: {through:?}"
    );
    let north = goto_outcome(&west_out, &field, 0.0, 105.0);
    assert!(
        matches!(north, Ok(Some(p)) if near(p, (-20.0, 95.0))),
        "to 5 m beyond the north side stops where the path meets its band: {north:?}"
    );
    let west_band = flying_at(-199.8, 0.0);
    let across = goto_outcome(&west_band, &field, 199.7, 0.0);
    assert!(
        matches!(across, Ok(Some(p)) if near(p, (195.0, 0.0))),
        "from the west band into the east band is pulled back: {across:?}"
    );

    // In and out again without reaching the clear interior is not a retreat.
    let corner = flying_at(-202.0, 96.0);
    assert_eq!(
        goto_outcome(&corner, &field, -196.0, 102.0),
        field_toward,
        "clipping the corner from the west side out to the north side"
    );
    assert_eq!(
        goto_outcome(&inside, &school, 150.0, 0.0),
        toward,
        "through the school and out of its far side"
    );
    let east_side = flying_at(138.0, 0.0);
    assert_eq!(
        goto_outcome(&east_side, &school, 102.0, 0.0),
        toward,
        "from near one side of the school to near the other"
    );
}

fn report(p: Position) -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: (p.lat_deg * 1e7).round() as i32,
        lon: (p.lon_deg * 1e7).round() as i32,
        relative_alt: 20_000,
        hdg: 9_000,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

fn rtk_fix() -> MavMessage {
    MavMessage::GPS_RAW_INT(GPS_RAW_INT_DATA {
        fix_type: GpsFixType::GPS_FIX_TYPE_RTK_FIXED,
        satellites_visible: 21,
        ..GPS_RAW_INT_DATA::DEFAULT
    })
}

#[tokio::test(start_paused = true)]
async fn a06_breach_hysteresis_3m() {
    use support::*;

    let rig = Rig::new();
    let mut events = rig.fleet.events();
    rig.fences.send_replace(loaded([field()]));
    rig.identity(1, ops_api::IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, true));
    rig.send(L1, 1, rtk_fix());
    rig.send(L1, 1, report(at(190.0, 0.0)));
    settle().await;
    assert!(rig.vehicle(1).breaches.is_empty());

    rig.send(L1, 1, report(at(200.5, 0.0)));
    settle().await;
    let breaches = rig.vehicle(1).breaches.clone();
    let [breach] = breaches.as_slice() else {
        panic!("{breaches:?}")
    };
    assert_eq!(breach.fence, name("field"));
    assert_eq!(breach.kind, FenceKind::KeepIn);
    assert!(
        (breach.distance_m - 0.5).abs() < 0.05,
        "{}",
        breach.distance_m
    );
    assert_eq!(breach.basis.gps.map(|gps| gps.fix), Some(FixType::RtkFixed));
    assert_eq!(breach.basis.source, ops_api::Source::Mavlink);

    rig.send(L1, 1, report(at(198.0, 0.0)));
    settle().await;
    assert_eq!(rig.vehicle(1).breaches.len(), 1, "2 m back is not enough");

    advance(Duration::from_secs(4)).await;
    assert_eq!(
        rig.vehicle(1).breaches.len(),
        1,
        "a stale position never clears a breach"
    );

    rig.send(L1, 1, report(at(196.5, 0.0)));
    settle().await;
    assert!(rig.vehicle(1).breaches.is_empty(), "3.5 m back clears");

    rig.send(L1, 1, report(at(205.0, 0.0)));
    settle().await;
    assert_eq!(rig.vehicle(1).breaches.len(), 1);
    rig.fences.send_replace(loaded([]));
    settle().await;
    assert!(rig.vehicle(1).breaches.is_empty());

    let mut seen = Vec::new();
    while let Ok(Some(delivery)) =
        tokio::time::timeout(Duration::from_millis(1), events.recv()).await
    {
        if let Delivery::Event(event) = delivery {
            match event.kind {
                VehicleEventKind::GeofenceBreached(breach) => {
                    seen.push(format!("breached {}", breach.fence.as_str()));
                }
                VehicleEventKind::GeofenceCleared { fence, reason } => {
                    seen.push(format!("cleared {} {reason:?}", fence.as_str()));
                }
                _ => {}
            }
        }
    }
    assert_eq!(
        seen,
        [
            "breached field",
            format!("cleared field {:?}", ClearReason::Returned).as_str(),
            "breached field",
            format!("cleared field {:?}", ClearReason::FenceRemoved).as_str(),
        ]
    );
}
