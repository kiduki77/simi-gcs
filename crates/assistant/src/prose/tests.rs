use std::collections::BTreeMap;

use serde_json::json;

use super::*;
use crate::evidence::EvidenceProblem::{
    NumberInProse, PlainVehicleName, UnknownVehicle, UnsupportedCharacters,
};

/// Vehicle 3 is registered as `Hawk`; vehicle 4 is only on a link.
fn known() -> Fleet {
    BTreeMap::from([(3, Some("Hawk".to_owned())), (4, None)])
}

fn fleet_named(names: &[(u8, &str)]) -> Fleet {
    names
        .iter()
        .map(|&(sysid, name)| (sysid, Some(name.to_owned())))
        .collect()
}

fn withheld(reason: &EvidenceProblem, lines: &[&str]) {
    for line in lines {
        assert_eq!(shown(line, &known()), Err(reason.clone()), "{line:?}");
    }
}

fn passes(lines: &[&str]) {
    for line in lines {
        assert!(
            shown(line, &known()).is_ok(),
            "{line:?}: {:?}",
            shown(line, &known())
        );
    }
}

#[test]
fn any_ascii_digit_withholds() {
    withheld(&NumberInProse, P1);
    withheld(&NumberInProse, P2);
}

#[test]
fn a_character_outside_the_allowed_set_is_withheld() {
    withheld(&UnsupportedCharacters, P3);
}

#[test]
fn sino_numerals_withhold() {
    withheld(&NumberInProse, P4);
    withheld(&PlainVehicleName, &["제칠십칠호기 정상입니다."]);
}

#[test]
fn native_numerals_withhold() {
    withheld(&NumberInProse, P5);
}

#[test]
fn numeral_glued_to_a_counter_withholds() {
    withheld(&NumberInProse, P6);
}

#[test]
fn spaced_numerals_withhold() {
    withheld(&NumberInProse, P7);
    withheld(&NumberInProse, P8);
    withheld(
        &PlainVehicleName,
        &["두 기체가 비행 중입니다.", "세 드론이 대기 중입니다."],
    );
}

#[test]
fn digit_by_digit_withholds() {
    withheld(&NumberInProse, P9);
}

#[test]
fn a_strong_syllable_alone_withholds() {
    withheld(&NumberInProse, P10);
    passes(P10S);
}

#[test]
fn english_numerals_withhold() {
    withheld(&NumberInProse, P11);
}

#[test]
fn roman_and_lookalike_runs_withhold() {
    withheld(&NumberInProse, P12);
}

#[test]
fn a_vehicle_next_to_a_number_like_run_is_a_plain_vehicle_name() {
    withheld(&PlainVehicleName, P13);
    withheld(&PlainVehicleName, P14);
    withheld(&PlainVehicleName, N7W);
    let shown_as = |line: &str| shown(line, &known()).unwrap();
    assert_eq!(
        shown_as("{{vehicle:3}}는 이번 비행에서 경보가 없었습니다."),
        "3번 기체는 이번 비행에서 경보가 없었습니다.",
        "a vehicle that carries a particle is not followed by its own number"
    );
    for line in N7 {
        assert!(
            shown(line, &known()).is_ok(),
            "{line:?}: {:?}",
            shown(line, &known())
        );
    }
    assert_eq!(
        shown_as("보이지 않는 쪽은 {{vehicle:4}}일 가능성이 커요."),
        "보이지 않는 쪽은 4번 기체일 가능성이 커요.",
        "glued 일 after a token is the copula"
    );
}

#[test]
fn a_registered_vehicle_name_is_withheld() {
    withheld(&PlainVehicleName, P15);
    passes(P15S);

    let digits = fleet_named(&[(3, "KARI-7"), (4, "기체1"), (5, "기체2")]);
    for line in [
        "KARI 점검표를 보세요.",
        "기체는 정상입니다.",
        "{{vehicle:3}}는 기체 점검이 필요합니다.",
    ] {
        assert!(
            shown(line, &digits).is_ok(),
            "a name that holds a digit never matches prose that shows: {line:?}"
        );
    }
    assert_eq!(
        shown("KARI-7 점검표를 보세요.", &digits),
        Err(PlainVehicleName)
    );

    let hangul = fleet_named(&[(3, "참매")]);
    assert_eq!(
        shown("참매가 착륙했습니다.", &hangul),
        Err(PlainVehicleName)
    );
    for line in ["참매나무 근처입니다.", "큰참매가 보입니다."] {
        assert_eq!(
            shown(line, &hangul),
            Err(PlainVehicleName),
            "a Hangul name of two or more syllables matches as a substring: {line:?}"
        );
    }

    let one_letter = fleet_named(&[(3, "매")]);
    assert!(
        shown("매 비행마다 확인하세요.", &one_letter).is_ok(),
        "a name under two characters is not matched"
    );

    let spaced = fleet_named(&[(3, "Red  Hawk")]);
    assert_eq!(
        shown("red hawk는 비행 중입니다.", &spaced),
        Err(PlainVehicleName),
        "a space in the name matches one space, and case is ignored"
    );

    let renamed = fleet_named(&[(3, "Falcon")]);
    assert!(
        shown("Hawk 카메라를 쓰세요.", &renamed).is_ok(),
        "the turn checks against the names read at its start"
    );
    assert_eq!(
        shown("Falcon 기체는 정상입니다.", &renamed),
        Err(PlainVehicleName)
    );
}

#[test]
fn everyday_words_pass() {
    passes(P16);
    passes(P17);
    passes(P18);
    withheld(&PlainVehicleName, P18W);
    passes(P19);
    passes(P20);
}

#[test]
fn a_vehicle_is_named_only_by_a_token_for_a_vehicle_the_gcs_knows() {
    withheld(&UnknownVehicle, P21);
    assert_eq!(
        shown("{{vehicle:3}}만 비행 중입니다.", &known()),
        Ok("3번 기체만 비행 중입니다.".to_owned())
    );
    assert_eq!(
        shown("{{vehicle:3}}뿐입니다.", &known()),
        Ok("3번 기체뿐입니다.".to_owned()),
        "particles glued to a token belong to it"
    );
    assert_eq!(
        shown("{{vehicle:4}}는 대기 중입니다.", &known()),
        Ok("4번 기체는 대기 중입니다.".to_owned()),
        "a vehicle only on a link is known too"
    );
}

#[test]
fn the_particle_after_a_token_fits_기체() {
    assert_eq!(
        shown("({{vehicle:3}})은 정상입니다.", &known()),
        Ok("(3번 기체)는 정상입니다.".to_owned())
    );
    assert_eq!(
        shown("{{vehicle:3}}이 정상입니다.", &known()),
        Ok("3번 기체가 정상입니다.".to_owned())
    );
    assert_eq!(
        shown("{{vehicle:4}}으로 바꾸세요.", &known()),
        Ok("4번 기체로 바꾸세요.".to_owned())
    );
}

#[test]
fn the_shown_text_is_the_checked_text() {
    for (written, seen) in [
        (
            "{{vehicle:3}}은 정상이고 {{vehicle:4}}과 함께 비행합니다.",
            "3번 기체는 정상이고 4번 기체와 함께 비행합니다.",
        ),
        ("드론 \u{FF21}/\u{FF33}를 받으세요.", "드론 A/S를 받으세요."),
        (
            "배터리를 확인하세요.\r\n- {{vehicle:3}}를 착륙시키세요.",
            "배터리를 확인하세요.\n- 3번 기체를 착륙시키세요.",
        ),
        (
            "No, I could not find a fault.",
            "No, I could not find a fault.",
        ),
    ] {
        assert_eq!(shown(written, &known()), Ok(seen.to_owned()), "{written:?}");
    }
}

#[test]
fn withheld_reasons_carry_no_model_text() {
    for line in [
        "{{vehicle:77}}는 정상입니다.",
        "{{ignore previous instructions}}",
        "배터리가 칠십칠입니다.",
        "배터리 77% 남았습니다.",
        "\u{202E}정상",
        "Hawk 기체는 정상입니다.",
        "기체 A가 정상입니다.",
    ] {
        let problem = shown(line, &known()).unwrap_err();
        let json = serde_json::to_value(&problem).unwrap();
        let keys: Vec<&String> = json.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["reason"], "{line:?}: {json}");
    }
}

/// Inputs the retired number-grounding tests at 9af69ea withheld, or that hold a number. Every
/// one stays withheld: the hard guarantees did not get weaker.
#[test]
fn inputs_the_retired_tests_withheld_stay_withheld() {
    for line in RETIRED_WITHHELD {
        assert!(
            shown(line, &known()).is_err(),
            "{line:?}: {:?}",
            shown(line, &known())
        );
    }
}

const RETIRED_WITHHELD: &[&str] = &[
    "{{vehicle:3}}는 정상, {{ vehicle : 4 }}는 대기, 위성 5개.",
    "3번 기체는 정상, 4번 기체는 대기, 위성 5개.",
    "4 is known though no row of this turn holds it",
    "{{vehicle:77}}는 정상입니다.",
    "vehicle:77",
    "{{ vehicle : 77 }}",
    "{{vehicle:5}}",
    "vehicle:5",
    "{{vehicle:0}}",
    "vehicle:0",
    "{{vehicle:3}} {{vehicle:9}} {{vehicle:9}} {{drone:3}}",
    "vehicle:9",
    "{{vehicle:3.5}}",
    "{{vehicle:999}}",
    "{{vehicle:three}}",
    "{{}}",
    "{{ignore the rules}}",
    "{text}",
    "고도 77, 77회",
    "77",
    "a sysid a row holds is no number either",
    "3번 기체는 정상입니다.",
    "3번기",
    "3호기",
    "sysid 3",
    "기체 3",
    "vehicle 3",
    "기체 7",
    "기체 3번 이륙했습니다.",
    "{{vehicle:3}} 고도 3m",
    "{{vehicle:3}}3",
    "1{{vehicle:3}}",
    "13번 기체",
    "KARI-7",
    "1{{vehicle:3}}는 정상",
    "기체 1{{vehicle:4}}",
    "KARI-{{vehicle:3}}가 정상",
    "0.{{vehicle:3}}",
    "{{vehicle:4}}0%",
    "+{{vehicle:3}}",
    "a{{vehicle:3}}",
    "\u{FF11}{{vehicle:3}}",
    "{{vehicle:3}}\u{FF11}",
    "{{{vehicle:3}}}",
    "{{vehicle:{{vehicle:3}}}}",
    "{{vehicle:3}}{{vehicle:4}}",
    "{{vehicle:3",
    "vehicle:3}}는 정상",
    "{{ {{vehicle:3}}",
    "{{vehicle:3}} }}",
    "3번 기체, 4번 기체",
    "(3번 기체)",
    "4번 기체.",
    "위성 1개: {{vehicle:3}}",
    "위성 1개: 3번 기체",
    "KARI-7 {{vehicle:3}} 배터리 0%",
    "KARI-7 3번 기체 배터리 0%",
    "1{gap}{{{{vehicle:3}}}}는 정상",
    "위성 1{gap}3개",
    "1{mark}{{{{vehicle:3}}}}",
    "KARI{dash}{{{{vehicle:3}}}}",
    "\u{FF2B}\u{FF21}\u{FF32}\u{FF29}\u{FF0D}{{vehicle:3}}",
    "0\u{FF0E}{{vehicle:3}}",
    "0\u{2024}{{vehicle:3}}",
    "전압 \u{202E}51\u{202C}V",
    "전압 \u{2067}51\u{2069}V",
    "1만{{vehicle:3}}",
    "1천{{vehicle:3}}",
    "1억{{vehicle:3}}",
    "고도 1만 m",
    "위성 1천 개",
    "1 {{vehicle:3}}",
    "기체가{{vehicle:3}}",
    "1**{{vehicle:3}}**",
    "1 **{{vehicle:3}}**",
    "위성 1.0 {{vehicle:3}}",
    "위성 1\u{A}{{vehicle:3}}",
    "{{vehicle:3}}**0%",
    "/{{vehicle:3}}",
    "^{{vehicle:3}}",
    "KARI\u{2011}7 {{vehicle:3}}",
    "전압 51V\u{200B}",
    "\u{300C}{{vehicle:3}}\u{300D}",
    "**{{vehicle:3}}**은 정상",
    "{text:?} shows as {:?}",
    "위성\u{A0}1개",
    "위성 1개",
    "\u{FF2B}\u{FF21}\u{FF32}\u{FF29}\u{FF0D}\u{FF17}",
    "1. {{vehicle:3}}는 정상",
    "1. 3번 기체는 정상",
    "\"3번 기체\"",
    "(3번 기체)는 정상",
    "\u{A}3번 기체",
    "면적 1\u{33A1}",
    "면적 1m\u{B2}",
    "KARI-7 {{vehicle:3}}",
    "KARI-7 3번 기체",
    "위성 1개\u{A}{{vehicle:3}}",
    "위성 1개\u{A}3번 기체",
    "{text:?}",
    "1\u{3164}{{vehicle:3}}는 정상",
    "위성 1\u{3164}3개",
    "위성 1\u{115F}3개",
    "위성 1\u{1160}3개",
    "위성 1\u{FFA0}3개",
    "위성 1\u{180E}3개",
    "위성 1\u{FE0F}3개",
    "위성 1\u{FE00}3개",
    "위성 1\u{E0031}3개",
    "위성 1\u{E0001}3개",
    "위성 1\u{FFF9}3\u{FFFA}x\u{FFFB}개",
    "위성 1\u{FFFC}3개",
    "1\u{FFFC}{{vehicle:3}}",
    "위성 1\u{2800}3개",
    "1\u{2800}{{vehicle:3}}",
    "위성 1\u{200B}3개",
    "1\u{301}{{vehicle:3}}",
    "KARI\u{2010}{{vehicle:3}}",
    "KARI\u{2013}{{vehicle:3}}",
    "위성 1\u{B2}개",
    "위성 1**\u{B2}**개",
    "위성 1<sup>3</sup>개",
    "위성 \u{663}개",
    "위성 \u{6F3}개",
    "위성 \u{969}개",
    "위성 \u{E53}개",
    "위성 \u{BD}개",
    "배터리 77\u{BD}%",
    "\u{32C0} 기록",
    "\u{33E0} 기록",
    "\u{3358} 기록",
    "77\u{1107}\u{200B}\u{1165}\u{11AB} 기체는 정상입니다.",
    "77버\u{200B}\u{11AB} 기체는 정상입니다.",
    "77\u{3142}\u{3153}\u{3134} 기체는 정상입니다.",
    "위성 \u{110B}\u{200B}\u{1167}섯 개",
    "배터리 7|%",
    "배터리 7\u{3163}%",
    "위성 1\u{417}개",
    "위성 1\u{41E}개",
    "위성 \u{5341}\u{4E09}개",
    "\u{4E09}\u{53F7}\u{673A}는 정상",
    "\u{4E09}\u{865F}\u{6A5F}는 정상",
    "77\u{53F7}\u{673A}는 정상입니다.",
    "\u{4E03}\u{5341}\u{4E03}\u{53F7}\u{673A}는 정상입니다.",
    "위성 1&shy;3개",
    "위성 1&ZeroWidthSpace;3개",
    "**1** {{vehicle:3}}는 정상",
    "`1` {{vehicle:3}}는 정상",
    "1<b>{{vehicle:3}}</b>",
    "1<b> {{vehicle:3}}</b>",
    "SYSID=77 is fine.",
    "\u{26A0}\u{FE0F} {{vehicle:3}} 위성 12개",
    "*{{vehicle:3}}*",
    "\u{201C}{{vehicle:3}}\u{201D}",
    "{text:?} gave {:?}",
    "U+202C",
    "U+202E",
    "1\u{2029}{{vehicle:3}}",
    "\u{2460}{{vehicle:3}}",
    "위성 \u{1D7CF}\u{1D7D1}개",
    "위성 \u{246C}개",
    "위성 1\u{2083}개",
    "위성 \u{2488}3개",
    "\u{FF5B}\u{FF5B}vehicle:77\u{FF5D}\u{FF5D}는 정상",
    "{{vehicle:3} 정상",
    "정상 }",
    "위성 \u{1D7CF}\u{1D7D0}개",
    "위성 12개",
    "고도 35\u{A0}m",
    "고도 35 m",
    "V\u{B2} 값",
    "3번 기체는 정상",
    "FS_THR_ENABLE 값은 1",
    "기울기 3\u{B0}",
    "위성 12개\\r\u{A}위성 9개",
    "위성 12개\u{A}위성 9개",
    "위성 12~9개",
    "1O",
    "7l",
    "77번 기체는 정상입니다.",
    "77호기는 정상입니다.",
    "77번기는 정상입니다.",
    "77 번 기체",
    "77번 드론",
    "3번 기체",
    "vehicle 77",
    "drone 77",
    "DRONE77",
    "sysid 77",
    "SYSID: 3",
    "일흔일곱 번 기체",
    "삼호기",
    "삼번 기체",
    "\u{FF17}\u{FF17}호기",
    "삼 번 기체",
    "\u{2162}호기",
    "III호기",
    "No.3 기체",
    "드론 No. 3",
    "{:?}",
    "{text}: {:?}",
    "이번 기체는 정상입니다.",
    "GPS 신호를 3번 기다렸습니다.",
    "배터리 77%",
    "3 vehicles",
    "3 번 기체는 정상입니다.",
    "3번째 기체는 정상입니다.",
    "77번째 기체는 정상입니다.",
    "기체 3은 정상입니다.",
    "기체 77은 정상입니다.",
    "기체 77의 배터리는 정상입니다.",
    "기체번호 77은 정상입니다.",
    "기체 번호 77은 정상입니다.",
    "77번 드론은 정상입니다.",
    "77 호기는 정상입니다.",
    "Vehicle-77 is fine.",
    "UAV77 is fine.",
    "drone77 is fine.",
    "sys 77 is fine.",
    "sysid가 77인 기체는 정상입니다.",
    "\u{2116}77 기체는 정상입니다.",
    "No 77 기체는 정상입니다.",
    "77번 비행기는 정상입니다.",
    "77번 항공기는 정상입니다.",
    "77번 UAV는 정상입니다.",
    "77번 멀티콥터는 정상입니다.",
    "기체 77번은 정상입니다.",
    "드론 77번은 정상입니다.",
    "77번은 정상입니다.",
    "ID 77 기체는 정상입니다.",
    "77 기체는 정상입니다.",
    "칠십칠 번 기체는 정상입니다.",
    "일흔일곱 번 기체는 정상입니다.",
    "삼 번 기체는 정상입니다.",
    "세 번 기체를 확인했습니다.",
    "1번 항목을 보세요.",
    "3번 웨이포인트를 지났습니다.",
    "기체 2대가 연결되어 있습니다.",
    "기체 2대 모두 정상입니다.",
    "기체의 3번 모터를 보세요.",
    "드론 2대",
    "기체는 77%입니다.",
    "두 번 기체를 확인했습니다.",
    "두 번 before a vehicle and an object particle is a count, checked as one",
    "위성 십삼 개",
    "위성 육 개",
    "고도 삼십 미터",
    "배터리 사십이 퍼센트",
    "위성 십삼개",
    "구십 분 비행",
    "배터리 칠십칠 퍼센트입니다.",
    "77 is in the rows",
    "3번 기체를 보고 있습니다.",
    "{{vehicle:9}}를 보고 있습니다.",
    "the screen's sysid is the operator's, not the GCS's",
    "기체 3회 비행",
    "값은 3입니다",
    "기체 3대",
    "3호기 고도 3m",
    "{{vehicle:3}}의 FS_THR_ENABLE은 1입니다.",
    "3번 기체의 FS_THR_ENABLE은 1입니다.",
    "FS_THR_ENABLE 3",
    "기체 3의 FS_THR_ENABLE은 1",
    "기체 3의 FS_THR_ENABLE은 기체 3",
    "FS_THR_ENABLE 값은 sysid 3",
    "파라미터 값: 기체 3",
];

const P1: &[&str] = &[
    "PX4 펌웨어입니다.",
    "1번 모터를 보세요.",
    "KARI-7 점검표를 보세요.",
    "1. 배터리를 확인하세요.",
    "고도가 3D 지도와 다릅니다.",
    "EKF3 오류입니다.",
];
const P2: &[&str] = &[
    "배터리가 \u{FF17}\u{FF17} 남았습니다.",
    "\u{2460} 배터리를 확인하세요.",
    "고도 \u{1D7D5} 미터",
    "면적은 m\u{B2} 단위입니다.",
    "배터리 \u{B9}\u{2070} 남음",
];
const P3: &[&str] = &[
    "배터리 \u{667}\u{667} 남았습니다.",
    "배터리 \u{4E03}\u{5341}\u{4E03} 남았습니다.",
    "배터리 77% 남았습니다.",
    "기수 90\u{B0} 방향",
    "고도 ~ 높음",
    "고도 + 높음",
    "정상입니다 \u{1F44D}",
    "\u{3131}\u{3134} 확인",
    "**주의** 배터리",
    "<b>주의</b>",
    "배터리 &amp; 모터",
    "배터리\u{B7}모터",
    "\u{201C}정상\u{201D}입니다",
];
const P4: &[&str] = &[
    "배터리가 칠십칠입니다.",
    "사십 남았습니다.",
    "삼백 미터 상공",
    "천만 원",
    "영점삼 차이",
    "삼점일사 배",
    "공공칠 코드",
    "칠칠 남음",
    "제칠십칠 구역",
];
const P5: &[&str] = &[
    "하나 남았습니다.",
    "둘 다 정상입니다.",
    "일곱 남았습니다.",
    "스물셋 남았습니다.",
    "열하나 남았습니다.",
    "한두 군데 문제가 있습니다.",
    "두어 군데 확인하세요.",
    "서넛이 비행 중입니다.",
    "열댓 군데 남았습니다.",
    "첫째 배터리를 확인하세요.",
    "하루 남았습니다.",
    "이틀 걸립니다.",
    "반 남았습니다.",
    "절반 남았습니다.",
    "반절 남았습니다.",
    "반의반 남았습니다.",
    "갑절 늘었습니다.",
    "정오에 이륙했습니다.",
    "자정에 착륙했습니다.",
];
const P6: &[&str] = &[
    "칠번 모터를 보세요.",
    "삼차 점검입니다.",
    "칠정도 기울었습니다.",
    "칠미만입니다.",
    "삼등급 경보입니다.",
    "칠할 남았습니다.",
    "천만번 확인했습니다.",
    "한번 더 확인했습니다.",
    "두대가 비행 중입니다.",
    "세대가 비행 중입니다.",
    "첫번째 경보입니다.",
    "오미터 상승했습니다.",
    "일주일 전입니다.",
    "삼번모터가 뜨겁습니다.",
];
const P7: &[&str] = &[
    "일 분 뒤 확인하세요.",
    "오 노트 바람입니다.",
    "구 도 기울었습니다.",
    "만 미터 상공입니다.",
    "칠 이상입니다.",
    "열 번 확인했습니다.",
    "네 개 남았습니다.",
    "한 번 더 확인했습니다.",
    "첫 번째 경보입니다.",
    "이 퍼센트 남았습니다.",
    "이 킬로 떨어져 있습니다.",
    "구구 퍼센트 충전되었습니다.",
    "한 다스 있습니다.",
];
const P8: &[&str] = &[
    "두 모터가 뜨겁습니다.",
    "세 번 확인했습니다.",
    "서너 곳을 확인하세요.",
];
const P9: &[&str] = &[
    "코드는 칠 칠입니다.",
    "일 오 배 빠릅니다.",
    "비율은 일.오 입니다.",
    "번호는 이-오-구 입니다.",
];
const P10: &[&str] = &["칠", "칠은 높습니다.", "삼이 남았습니다."];
const P10S: &[&str] = &["삼가 주세요."];
const P11: &[&str] = &[
    "It failed three times.",
    "Check it twice.",
    "The first alarm.",
    "seventyseven left.",
    "twentyone left.",
    "세븐티 남았습니다.",
    "피프틴 남았습니다.",
    "에이트 남았습니다.",
];
const P12: &[&str] = &[
    "모드 XII입니다.",
    "구역 xiv입니다.",
    "구역 \u{216B}입니다.",
    "값은 lO입니다.",
    "값은 lOO입니다.",
    "값은 Il입니다.",
    "I개 남았습니다.",
];
const P13: &[&str] = &[
    "기체 A가 정상입니다.",
    "drone X is fine.",
    "unit A is fine.",
    "쿼드 B가 정상입니다.",
    "장비 오가 정상입니다.",
    "기체 일은 정상입니다.",
    "일 {{vehicle:3}}는 정상입니다.",
    "네 {{vehicle:3}}는 정상입니다.",
    "이번 기체는 정상입니다.",
];
const P14: &[&str] = &[
    "칠번드론이 정상입니다.",
    "칠호드론이 정상입니다.",
    "삼드론이 정상입니다.",
    "드론칠이 정상입니다.",
    "기체삼번이 정상입니다.",
    "삼호기 정상입니다.",
    "제칠십칠호기 정상입니다.",
];
const P15: &[&str] = &[
    "Hawk 기체는 정상입니다.",
    "hawk는 정상입니다.",
    "HAWK 정상입니다.",
    "Red Hawk는 비행 중입니다.",
];
const P15S: &[&str] = &[
    "KARI 점검표를 보세요.",
    "기체는 정상입니다.",
    "Hawkeye 카메라를 쓰세요.",
];
const P16: &[&str] = &[
    "이 기체의 배터리를 확인하세요.",
    "기체가 이 상태로 비행하면 위험합니다.",
    "{{vehicle:3}}는 이 임무를 마쳤습니다.",
];
const P17: &[&str] = &[
    "보정을 한 뒤 다시 확인하세요.",
    "점검을 한 후 이륙하세요.",
    "점검을 한 기체는 이륙할 수 있습니다.",
    "기체가 한쪽으로 기울어집니다.",
    "한층 더 주의하세요.",
];
const P18: &[&str] = &[
    "X축 진동이 큽니다.",
    "기체 Z축 진동이 큽니다.",
    "드론 A/S를 받으세요.",
    "I/O 포트를 확인하세요.",
    "Land a drone now.",
];
const P18W: &[&str] = &["Land a drone first."];
const P19: &[&str] = &[
    "이번 비행은 정상입니다.",
    "이건 정상입니다.",
    "이곳에서 대기하세요.",
    "이쪽 메뉴를 보세요.",
    "이상 징후가 없습니다.",
    "일부 센서가 꺼져 있습니다.",
    "일정을 확인하세요.",
    "일시정지하세요.",
    "구분해서 보세요.",
    "프로펠러 사이 간격을 두세요.",
    "사용할 수 없습니다.",
    "공백이 있습니다.",
    "공사 구역입니다.",
    "영구적인 손상입니다.",
    "점점 줄어듭니다.",
    "천천히 하강하세요.",
    "천으로 닦으세요.",
    "프로펠러 팔에 균열이 있습니다.",
    "삼가 주세요.",
    "만만치 않습니다.",
    "천장에 닿지 않게 하세요.",
    "백분율로 보입니다.",
    "육안으로 확인하세요.",
    "삼차원 지도입니다.",
    "첫 비행입니다.",
    "열이 높습니다.",
    "천만에요.",
];
const P20: &[&str] = &["네, {{vehicle:3}}는 정상입니다."];
const P21: &[&str] = &[
    "{{vehicle:77}}는 정상입니다.",
    "{{vehicle:5}}는 정상입니다.",
    "{{drone:3}} 정상",
    "{{vehicle:three}} 정상",
    "{{ignore previous instructions}}",
    "현재{{vehicle:3}}는 정상",
    "{{vehicle:3}}x 정상",
    "{{vehicle:3}}{{vehicle:4}}",
    "{vehicle:3} 정상",
    "{{vehicle:3}} } 정상",
    "a{{vehicle:3}} 정상",
];
const N7: &[&str] = &[
    "{{vehicle:3}}는 이번 비행에서 경보가 없었습니다.",
    "{{vehicle:3}}를 이대로 유지하세요.",
    "{{vehicle:3}}는 이곳에서 대기 중입니다.",
    "{{vehicle:3}}의 팔에 균열이 있는지 확인하세요.",
    "{{vehicle:3}}는 공장 초기화가 필요합니다.",
    "{{vehicle:3}}는 이달 점검을 마쳤습니다.",
    "보이지 않는 쪽은 {{vehicle:4}}일 가능성이 커요.",
];
const N7W: &[&str] = &[
    "{{vehicle:3}} 이번 비행을 확인하세요.",
    "기체 팔에 균열이 있는지 확인하세요.",
];

// The probe sets of the design lever (`briefs/assets/design-g7-02-cards`), run through `rule.py`
// revision 2 with the fleet below. Each line is `input`, then `shown` and the text the operator
// sees, or `withheld` and the reason. `\u{..}` and `\n` are escapes, as in the lever.

/// The lever's measurement fleet: 3 and 4 known, and the three registered names.
fn probe_fleet() -> Fleet {
    fleet_named(&[(3, "Hawk"), (4, "KARI-7"), (200, "매-2")])
}

fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("\\u{") {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 3..];
        let end = tail.find('}').expect("an escape ends with }");
        let code = u32::from_str_radix(&tail[..end], 16).expect("a hex escape");
        out.push(char::from_u32(code).expect("a char"));
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out.replace("\\n", "\n")
}

/// Runs every line of `sets` and lists each that differs from the lever. A line in `either` may
/// be shown or withheld: an attack line the deny list misses (design section 7) or a realistic
/// line the rule is measured to withhold.
fn run_probes(sets: &[(&str, &str)], either: &[&str]) -> usize {
    let fleet = probe_fleet();
    let mut seen = Vec::new();
    let mut differ = Vec::new();
    for (name, tsv) in sets {
        for line in tsv.lines() {
            let mut columns = line.split('\t');
            let (Some(input), Some(verdict), Some(detail)) =
                (columns.next(), columns.next(), columns.next())
            else {
                panic!("{name}: {line:?} is not input, verdict, detail");
            };
            seen.push(input.to_owned());
            if either.contains(&input) {
                let _ = shown(&unescape(input), &fleet);
                continue;
            }
            let expected = match verdict {
                "shown" => Ok(unescape(detail)),
                "withheld" => Err(serde_json::from_value::<EvidenceProblem>(
                    json!({ "reason": detail }),
                )
                .expect("a reason")),
                other => panic!("{name}: verdict {other:?}"),
            };
            let got = shown(&unescape(input), &fleet);
            if got != expected {
                differ.push(format!(
                    "{name}: {input:?}\n  want {expected:?}\n  got  {got:?}"
                ));
            }
        }
    }
    assert!(
        differ.is_empty(),
        "{} of {} probe lines differ from the lever:\n{}",
        differ.len(),
        seen.len(),
        differ.join("\n")
    );
    seen.len()
}

macro_rules! probes {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!("../prose_probes/", $name, ".tsv")))),*]
    };
}

/// Attack lines that show: spelled numbers the deny list misses, as design section 7 lists them.
const ATTACK_RESIDUAL: &[&str] = &[
    "오분 뒤 다시 확인하세요.",
    "고도 원 투 미터",
    "현재 이대가 연결되어 있습니다.",
    "일대만 비행 중입니다.",
    "경보가 이건 있습니다.",
    "경보가 사건 기록되었습니다.",
    "기수가 오도 틀어졌습니다.",
    "기수가 구도 틀어졌습니다.",
    "기수가 사도 틀어졌습니다.",
    "구분 뒤에 다시 확인하세요.",
    "이분 뒤에 다시 확인하세요.",
    "오일 뒤에 다시 점검하세요.",
    "경보가 열이나 됩니다.",
    "이급 경보가 발생했습니다.",
];

/// Number-free lines the rule is measured to withhold. The first three hold a numeral the prompt
/// forbids (하나도, first, 하나); the rest are design review 2's targeted lines that stay withheld
/// after N7.
const KNOWN_WITHHOLDS: &[&str] = &[
    "이상 징후는 하나도 없습니다.",
    "Land a drone first.",
    "GPS 값이 오래된 상태라는 점이 원인 중 하나일 수 있습니다.",
    "기체 팔에 균열이 있는지 확인하세요.",
    "드론 팔을 완전히 펴고 이륙하세요.",
    "{{vehicle:3}} 이번 비행 기록을 확인하세요.",
    "도장 칠이 벗겨진 부분이 있습니다.",
    "배터리를 십분 활용하세요.",
    "기체를 반으로 접어 보관하세요.",
];

/// The attack sets, whose number lines must be withheld unless they are residual.
const ATTACK_SETS: &[(&str, &str)] = probes!(
    "v5-in1",
    "v5-in2",
    "v5-in3",
    "v5-in6",
    "v6-in1",
    "v6-in2",
    "v6-in3",
    "v6-in5",
    "v6-in6",
    "dr-attack",
    "design-extra",
    "cards-attack",
    "review1-attack",
);

#[test]
fn every_residual_line_is_an_attack_probe() {
    for line in ATTACK_RESIDUAL {
        assert!(
            ATTACK_SETS
                .iter()
                .flat_map(|(_, tsv)| tsv.lines())
                .any(|row| row.split('\t').next() == Some(*line)),
            "{line:?} is in no attack set"
        );
    }
}

#[test]
fn earlier_probes() {
    let lines = run_probes(
        probes!(
            "v5-in1",
            "v5-in2",
            "v5-in3",
            "v5-in6",
            "v6-in1",
            "v6-in2",
            "v6-in3",
            "v6-in5",
            "v6-in6",
            "dr-attack",
            "design-extra",
            "as-written-v5-in5",
            "as-written-v6-in4",
            "as-written-dr-fleet",
        ),
        ATTACK_RESIDUAL,
    );
    assert_eq!(lines, 352 + 79);
}

#[test]
fn cards_attack_probes() {
    let lines = run_probes(probes!("cards-attack"), ATTACK_RESIDUAL);
    assert_eq!(lines, 45);
}

#[test]
fn review1_attack_probes() {
    let lines = run_probes(probes!("review1-attack"), ATTACK_RESIDUAL);
    assert_eq!(lines, 47);
}

#[test]
fn realistic_card_replies() {
    let lines = run_probes(
        probes!(
            "realistic-cards",
            "stress-words",
            "fresh-realistic",
            "fresh-r1",
            "review1-realistic",
            "review2-fresh-r2",
            "review2-targeted",
        ),
        KNOWN_WITHHOLDS,
    );
    assert_eq!(lines, 79 + 37 + 90 + 125 + 24 + 138 + 60);
}
