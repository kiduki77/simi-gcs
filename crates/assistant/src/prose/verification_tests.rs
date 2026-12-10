//! Rows added after verification 1: registered names glued to Hangul (P31), and a name written
//! with its words apart.

use super::*;
use crate::evidence::EvidenceProblem::PlainVehicleName;

/// Vehicle 3 is registered as `Hawk`, vehicle 6 as `독수리`.
fn fleet() -> Fleet {
    Fleet::from([(3, Some("Hawk".to_owned())), (6, Some("독수리".to_owned()))])
}

#[test]
fn a_registered_name_glued_to_hangul_is_withheld() {
    for line in [
        "Hawk기체는 정상입니다.",
        "Hawk호가 착륙했습니다.",
        "hawk드론이 대기 중입니다.",
        "기체Hawk는 정상입니다.",
        "독수리기체가 이륙했습니다.",
        "독수리호가 이륙했습니다.",
    ] {
        assert_eq!(shown(line, &fleet()), Err(PlainVehicleName), "{line:?}");
    }
    for line in [
        "Hawkeye 카메라를 쓰세요.",
        "{{vehicle:6}}가 이륙했습니다.",
        "독수 훈련은 없습니다.",
    ] {
        assert!(shown(line, &fleet()).is_ok(), "{line:?}");
    }
}

#[test]
fn a_name_written_with_its_words_apart_is_withheld() {
    let fleet = Fleet::from([(3, Some("Sky Eagle".to_owned()))]);
    for line in ["Sky  Eagle는 정상입니다.", "Sky\nEagle는 정상입니다."] {
        assert_eq!(shown(line, &fleet), Err(PlainVehicleName), "{line:?}");
    }
}
