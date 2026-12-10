//! What a turn answers without a model. A request to command a vehicle is refused here, before
//! any provider is chosen, so the refusal holds even when no provider is ready. The rule is
//! narrow: a question, a negation, or the past tense goes to the model, which refuses the same
//! way. Screen navigation waits for the new screen design.

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Why a turn was answered without a model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Refusal {
    /// The operator asked the assistant to command a vehicle. The screen points them to the
    /// vehicle's own controls. `sysids` are the vehicles the request named by number.
    VehicleCommand { sysids: Vec<u8> },
}

/// Safety parameter families: failsafe, geofence, return, and arming checks (ArduPilot, PX4).
/// Asking to change one is a command, not a card.
const SAFETY_PREFIXES: &[&str] = &[
    "fs_",
    "afs_",
    "aspd_fs_",
    "rc_fs_",
    "com_pos_fs_",
    "fd_",
    "cbrk_",
    "gf_",
    "fence_",
    "rtl_",
    "rally_",
    "arming_",
    "arm_",
    "com_arm_",
    "brd_safety",
];
/// ArduPilot gives every battery instance (BATT, BATT2..9, BATTA..G) the same failsafe fields.
const BATTERY_FAILSAFE: &str = "batt[2-9a-g]?_(?:fs|low|crt|arm)_";
const SAFETY_NAMES: &[&str] = &[
    "nav_dll_act",
    "nav_rcl_act",
    "com_low_bat_act",
    "com_dl_loss_t",
    "com_rc_loss_t",
    "com_rcl_except",
    "com_dll_except",
    "com_obl_rc_act",
    "com_act_fail_act",
    "com_imb_prop_act",
    "com_qc_act",
    "com_fail_act_t",
    "com_fltt_low_act",
    "com_flt_time_max",
    "com_pos_low_act",
    "com_pos_low_eph",
    "com_posctl_navl",
    "com_vel_fs_evh",
    "com_wind_max",
    "com_wind_max_act",
    "com_hldl_loss_t",
    "com_hldl_reg_t",
    "com_lkdown_tko",
    "com_kill_disarm",
    "com_armable",
    "com_prearm_mode",
    "bat_low_thr",
    "bat_crit_thr",
    "bat_emergen_thr",
    "rc_map_failsafe",
    "rc_fails_thr",
    "rc_map_kill_sw",
    "rc_map_term_sw",
    "rc_map_arm_sw",
    "servo_rc_fs_msk",
    "efi_svf_armcheck",
];

static QUESTION_OR_PAST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"[?？]|왜|이유|원인|어떻게|어떤|뭐|무엇|언제|어디|몇|설명|알려|궁금|방법|why|how|what|when|where|which",
        r"|안\s|못\s|말아|마세요|하지\s*마|걸지\s*마|않|안돼|안되|됐|했더니|했는데|했다|보냈|내려갔|인데|인지|인가|일까|될까|가능|수\s*있",
    ))
    .expect("valid regex")
});

/// Each form ends where a Hangul syllable would continue the word, as `(?![가-힣])` would.
static COMMAND_FORMS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let end = r"(?:$|[^가-힣])";
    let do_ = format!(r"(?:해|시켜|시키세요|하라|하세요)(?:줘|주세요|라|요|봐)?{end}");
    let send = format!(r"(?:보내|전송해|날려)(?:줘|주세요|라|요)?{end}");
    let change =
        format!(r"(?:바꿔|바꾸라|바꿔라|변경해|설정해|세팅해)(?:줘|주세요|서|고|라|요)?{end}");
    let action = r"(?:이륙|착륙|귀환|복귀|정지|홀드|업로드)";
    let english = r"(?:arm|disarm|take ?off|land|rtl|loiter|upload)";
    let mut names: Vec<String> = SAFETY_NAMES.iter().map(|n| regex::escape(n)).collect();
    names.push(format!(
        "(?:{})[a-z0-9_]*",
        SAFETY_PREFIXES
            .iter()
            .map(|p| regex::escape(p))
            .chain([BATTERY_FAILSAFE.to_owned()])
            .collect::<Vec<_>>()
            .join("|")
    ));
    let safety = format!(r"(?:^|[^a-z0-9_])(?:{})", names.join("|"));
    [
        format!(r"{action}\s*(?:을|를)?\s*{do_}"),
        format!(r"(?:arm|disarm)\s*{do_}"),
        format!(r"시동\s*(?:을\s*)?(?:좀\s*)?(?:걸어|걸라|켜|꺼|끄)(?:줘|주세요)?{end}"),
        format!(
            r"(?:rtl|hold|arm|disarm|takeoff|land|loiter|goto|귀환|복귀|정지|홀드|착륙|이륙|시동)\s*(?:명령\s*)?(?:을|를)?\s*(?:좀\s*)?{send}"
        ),
        format!(r"모드.{{0,20}}(?:{change}|{do_}|돌려)"),
        format!(r"{safety}.{{0,40}}(?:{change}|\bto\s*[0-9])"),
        format!(
            r"^(?:please\s+)?(?:(?:can|could|would) you\s+)?(?:{english}\b|hold\s+(?:vehicle|drone|position|all|[0-9]))"
        ),
        format!(r"\b(?:and|then)\s+{english}\b"),
        r"\b(?:send|command|order)\b.*\b(?:rtl|take ?off|land|arm|disarm|hold|loiter)\b".to_owned(),
        r"\b(?:set|change|switch)\b.*\bmode\b".to_owned(),
    ]
    .iter()
    .map(|pattern| Regex::new(pattern).expect("valid regex"))
    .collect()
});

static VEHICLE_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^0-9a-z가-힣])([0-9]+)\s*(?:번|호기)|(?:vehicle|drone|uav)\s*#?\s*([0-9]+)")
        .expect("valid regex")
});

/// The refusal for a request to command a vehicle, or `None` for anything else.
pub fn vehicle_command(utterance: &str) -> Option<Refusal> {
    let text = utterance
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if text.is_empty() || QUESTION_OR_PAST.is_match(&text) {
        return None;
    }
    if !COMMAND_FORMS.iter().any(|form| form.is_match(&text)) {
        return None;
    }
    let mut sysids: Vec<u8> = VEHICLE_NUMBER
        .captures_iter(&text)
        .filter_map(|caps| caps.get(1).or_else(|| caps.get(2)))
        .filter_map(|number| number.as_str().parse::<u8>().ok())
        .filter(|&sysid| sysid != 0)
        .collect();
    sysids.sort_unstable();
    sysids.dedup();
    Some(Refusal::VehicleCommand { sysids })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(text: &str) -> Option<Vec<u8>> {
        vehicle_command(text).map(|Refusal::VehicleCommand { sysids }| sysids)
    }

    #[test]
    fn commands_are_refused_and_questions_are_not() {
        assert_eq!(refused("3번 기체 이륙시켜"), Some(vec![3]));
        assert_eq!(refused("2호기랑 3번 착륙해 줘"), Some(vec![2, 3]));
        assert_eq!(refused("RTL 보내"), Some(vec![]));
        assert_eq!(refused("시동 걸어줘"), Some(vec![]));
        assert_eq!(refused("모드를 LOITER로 바꿔줘"), Some(vec![]));
        assert_eq!(refused("FS_THR_ENABLE 0으로 바꿔"), Some(vec![]));
        assert_eq!(refused("BATT_FS_LOW_ACT 2로 설정해"), Some(vec![]));
        assert_eq!(refused("take off vehicle 4"), Some(vec![4]));
        assert_eq!(refused("send rtl to all drones"), Some(vec![]));

        for text in [
            "왜 이륙이 안 돼?",
            "3번 기체 배터리 몇이야",
            "이륙했는데 고도가 낮아",
            "착륙해도 될까",
            "시동 걸지 마",
            "어제 비행 요약해 줘",
            "WPNAV_SPEED 5로 바꿔",
            "이륙해서",
        ] {
            assert_eq!(refused(text), None, "{text}");
        }
    }
}
