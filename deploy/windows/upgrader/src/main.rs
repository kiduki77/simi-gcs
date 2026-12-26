//! `simi-upgrader upgrade --release <dir> [--previous <dir>]` and `simi-upgrader resume`.

use std::path::PathBuf;
use std::process::ExitCode;

use simi_upgrader::{Command, Outcome, OutcomeKind};

const USAGE: &str =
    "사용법: simi-upgrader upgrade --release <새 판 폴더> [--previous <지금 판 폴더>]
       simi-upgrader resume

upgrade  설치된 Simi GCS를 새 판으로 올린다. 새 판이 뜨지 않으면 지금 판으로 되돌린다.
resume   재부팅이나 중단으로 끝나지 않은 업그레이드를 마저 끝낸다.

관리자 권한으로 돌린다. 결과는 var\\upgrade\\last.json에 남는다.";

fn parse(args: &[String]) -> Option<Command> {
    match args {
        [command] if command == "resume" => Some(Command::Resume),
        [command, flag, release] if command == "upgrade" && flag == "--release" => {
            Some(Command::Upgrade {
                release: PathBuf::from(release),
                previous: None,
            })
        }
        [command, rest @ ..] if command == "upgrade" && rest.len() == 4 => {
            let mut release = None;
            let mut previous = None;
            for pair in rest.chunks(2) {
                match pair {
                    [flag, value] if flag == "--release" && release.is_none() => {
                        release = Some(PathBuf::from(value));
                    }
                    [flag, value] if flag == "--previous" && previous.is_none() => {
                        previous = Some(PathBuf::from(value));
                    }
                    _ => return None,
                }
            }
            Some(Command::Upgrade {
                release: release?,
                previous,
            })
        }
        _ => None,
    }
}

/// One Korean sentence for the operator. The JSON line after it carries the details.
fn message(outcome: &Outcome) -> &'static str {
    match (outcome.outcome, outcome.code.as_str()) {
        (OutcomeKind::Upgraded, _) if outcome.reboot_required => {
            "새 판으로 올렸다. 파일 몇 개는 다시 시작한 뒤에 바뀐다."
        }
        (OutcomeKind::Upgraded, _) => "새 판으로 올렸다.",
        (OutcomeKind::RolledBack, _) => "새 판이 제대로 뜨지 않아 지금 판과 데이터로 되돌렸다.",
        (OutcomeKind::Stuck, "journal_unreadable") => {
            "var\\upgrade\\journal.json을 읽을 수 없다. 아무것도 바꾸지 않았다. 지원 담당에게 알린다."
        }
        (OutcomeKind::Stuck, _) => {
            "업그레이드를 끝내지 못했다. 모든 파일을 남겨 두었다. 원인을 없앤 뒤 simi-upgrader resume을 돌린다. 그때까지 서비스는 꺼진 채 시작되지 않는다."
        }
        (_, "upgrade_blocked") => {
            "시동이 걸렸거나 상태를 모르는 기체가 있어 멈추지 않았다. 착륙 뒤에 다시 돌린다."
        }
        (_, "gcs_unreachable") => "GCS가 업그레이드 확인에 답하지 않아 멈추지 않았다.",
        (_, "gcs_restarting") => {
            "GCS가 실패 뒤 다시 시작하는 중이라 멈추지 않았다. 잠시 뒤 다시 돌린다."
        }
        (_, "gcs_state_unsettled") => "서비스가 시작이나 정지 중에서 벗어나지 않는다.",
        (_, "gcs_not_installed") => "Simi GCS 서비스가 설치되어 있지 않다.",
        (_, "root_mismatch") => "Simi GCS가 정해진 폴더에 설치되어 있지 않다.",
        (_, "not_elevated") => "관리자 권한으로 돌려야 한다.",
        (_, "config_unreadable") => "var\\gcs-config.json을 읽을 수 없다.",
        (_, "not_newer") => "내놓은 판이 설치된 판보다 새롭지 않다.",
        (_, "previous_release_needed") => {
            "지금 설치된 판의 release 폴더가 남아 있지 않다. --previous로 그 폴더를 준다."
        }
        (_, "previous_release_mismatch") => "--previous 폴더가 설치된 판과 다르다.",
        (_, "release_corrupt") => {
            "release 폴더의 파일이 manifest와 다르다. 아무것도 멈추지 않았다."
        }
        (_, "release_unreadable") => "release 폴더를 읽을 수 없다.",
        (_, "insufficient_disk_space") => "디스크 공간이 모자라다.",
        (_, "upgrade_in_progress") => "다른 업그레이드가 돌고 있다.",
        (_, "upgrade_unfinished") => {
            "끝나지 않은 업그레이드가 있다. simi-upgrader resume을 먼저 돌린다."
        }
        (_, "upgrade_dir_unsafe") => {
            "var\\upgrade 폴더의 소유자나 권한이 SYSTEM과 Administrators만이 아니다. 아무것도 바꾸지 않았다."
        }
        (_, "gcs_lock_held") => "다른 프로그램이 데이터베이스를 잡고 있어 원래대로 되돌렸다.",
        (_, "restore_pending") => "복원이 다음 시작을 기다리고 있어 원래대로 되돌렸다.",
        (_, "msi_busy") => "다른 설치가 돌고 있어 원래대로 되돌렸다.",
        (_, "nothing_to_resume") => "마저 끝낼 업그레이드가 없다.",
        (OutcomeKind::Aborted, _) => "판을 바꾸지 않고 원래대로 되돌렸다.",
        (_, _) => "업그레이드를 하지 않았다.",
    }
}

#[cfg(windows)]
fn upgrade(command: &Command) -> Outcome {
    use simi_upgrader::Host as _;
    use simi_upgrader::windows::WindowsHost;

    let mut host = WindowsHost::new();
    let refused = |code: &str| Outcome {
        outcome: OutcomeKind::Refused,
        code: code.to_owned(),
        params: serde_json::json!({}),
        reboot_required: false,
        stops_sent: 0,
    };
    if !host.elevated() {
        return refused("not_elevated");
    }
    let image = match host.service() {
        Ok(Some(info)) => info.image,
        Ok(None) => return refused("gcs_not_installed"),
        Err(_) => return refused("host_failed"),
    };
    let expected = std::env::var_os("ProgramFiles")
        .map(|program_files| PathBuf::from(program_files).join("Simi GCS"));
    let root = match (image.parent(), expected) {
        (Some(root), Some(expected))
            if root.as_os_str().eq_ignore_ascii_case(expected.as_os_str()) =>
        {
            root.to_path_buf()
        }
        _ => return refused("root_mismatch"),
    };
    simi_upgrader::run(&mut host, &root, command, &mut |_| {})
}

#[cfg(not(windows))]
fn upgrade(_: &Command) -> Outcome {
    Outcome {
        outcome: OutcomeKind::Refused,
        code: "windows_only".to_owned(),
        params: serde_json::json!({}),
        reboot_required: false,
        stops_sent: 0,
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = parse(&args) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let outcome = upgrade(&command);
    println!("{}", message(&outcome));
    println!(
        "{}",
        serde_json::to_string(&outcome).unwrap_or_else(|_| outcome.code.clone())
    );
    ExitCode::from(outcome.exit_code())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_names_one_release_and_maybe_the_previous() {
        let args = |text: &str| -> Vec<String> { text.split(' ').map(str::to_owned).collect() };
        assert_eq!(parse(&args("resume")), Some(Command::Resume));
        assert_eq!(
            parse(&args("upgrade --previous n --release n1")),
            Some(Command::Upgrade {
                release: PathBuf::from("n1"),
                previous: Some(PathBuf::from("n")),
            })
        );
        assert_eq!(
            parse(&args("upgrade --release n1")),
            Some(Command::Upgrade {
                release: PathBuf::from("n1"),
                previous: None,
            })
        );
        for bad in [
            "",
            "upgrade",
            "upgrade --previous n",
            "upgrade --release a --release b",
            "resume now",
        ] {
            assert_eq!(parse(&args(bad)), None, "{bad}");
        }
    }
}
