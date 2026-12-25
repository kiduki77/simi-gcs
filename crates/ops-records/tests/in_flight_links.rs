//! A vehicle heard on two links: the second link's copies of the position and attitude frames
//! arrive late, interleaved with newer ones from the first. Every shutter still has its pose.

mod in_flight_support;

use in_flight_support::*;
use ops_records::in_flight::InFlightState;

#[tokio::test(start_paused = true)]
async fn late_copies_from_a_second_link_keep_every_pose() {
    let rig = Rig::new().await;
    let flight = Flight::standard();
    let mut events = Vec::new();
    let (mut position, mut attitude): (Option<Event>, Option<Event>) = (None, None);
    for event in &flight.events {
        events.push(event.clone());
        let late = if event.is_position() {
            &mut position
        } else if event.is_attitude() {
            &mut attitude
        } else {
            continue;
        };
        // The other link's copy of the previous tick's sample lands after this tick's.
        let copy = Event {
            link: OTHER_LINK,
            ..event.clone()
        };
        events.extend(late.replace(copy));
    }
    rig.plans.set(flight.config.sysid, flight.plan());
    rig.play(&events).await;
    let analysis = rig.ended(flight.config.sysid).await;

    assert_eq!(analysis.shutters.received as usize, flight.shots.len());
    assert_eq!(
        analysis.shutters.counted as usize,
        flight.shots.len(),
        "{analysis:?}"
    );
    assert!(analysis.notes.is_empty(), "{:?}", analysis.notes);
    assert_eq!(analysis.state, InFlightState::Proposed, "{analysis:?}");
}
