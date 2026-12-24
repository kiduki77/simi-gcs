## 부록 B. 시동 상태 차단 (유지보수·쓰기 작업)

- 이 문서가 부록 B의 정본이다. 구조 문서([`../../architecture.md`](../../architecture.md) 부록 B)는 요약이다. 표기와 출처 규칙은 [`appendix-a.md`](appendix-a.md) 머리와 같다. 옛 출처는 `dx-sky_gcs` 고정 커밋 `5bd79025bc`의 `파일:행`이고, 경로가 `backend/`로 시작하지 않는 것은 `backend/` 아래로 읽는다(`deploy/`, `frontend/`, `tests/`는 저장소 뿌리).
- 규칙 시험은 `crates/ops-api/tests/appendix_b.rs`, 위치 시험은 `apps/simi-gcs/tests/appendix_b_sites.rs`(`b_site_<site>`, G5-30)에 둔다. `xtask guard-sites`가 `ArmedGuard::check` 호출의 site 인자를 모아 enum과 맞춘다.

### 규칙

- 대상 기체가 시동 상태이거나 시동 상태를 모르면(stale, 링크 끊김, 신원 충돌 포함) 유지보수·쓰기 작업을 거부한다. 판정은 `ops_api::ArmedGuard` 한 곳에서 하고, 아래 모든 위치가 자기 `GuardSite`를 넘겨 부른다. 위치가 정책을 고른다. 호출부가 더 느슨한 정책을 짝지을 수 없다.
- 정책 셋(Rust, G2-06, `crates/ops-api/src/guard.rs`)
  - `Maintenance`(`:238-259`). 차례대로 본다. armed가 참이면 신선하든 stale이든 `Armed`. 링크가 살아 있지 않으면 `LinkLost`. armed를 관측한 적 없으면 `ArmedUnknown`. disarmed 관측이 3 s 이상 묵었으면 `Stale`. 신선한 disarmed만 통과한다.
  - `AirborneKeys(접두)`(`:199-216`). 바뀌는 설정 경로가 하나 이상이고 모두 접두 아래면 상태를 읽지 않고 통과한다. 시동, 모름, stale, 끊김, 충돌 기체 모두 통과한다. 그 밖의 변경은 `Maintenance`다. 접두는 설정 Push가 `ai.`, `payload.camera.`(`:14`), AI 작업 프로필이 `ai.`(`:17`)다.
  - `GroundRetrieval`(`:263-281`). 옛 비행 로그 받기 규칙이다. 마지막 armed가 arm ACK에서 왔으면 `Armed`. 링크가 끊겼고 armed 관측이 더는 신선하지 않으면 통과. armed 모름이면 `ArmedUnknown`, armed면 `Armed`. disarmed는 120 s까지 믿고(`GROUND_RETRIEVAL_TRUST`, `:21`) 그 뒤는 `Stale`이다.
  - 세 정책 모두 코어가 모르는 기체와 신원 충돌(A-15) 기체는 `ArmedUnknown`으로 막는다(`:221-236`).
- 범위. `GuardScope::Vehicles`는 이름 붙인 기체를 본다. 코어가 모르는 sysid는 막는다. `GuardScope::AllVehicles`는 판정 순간의 플릿 스냅샷에 있는 기체만 본다(`crates/ops-api/src/vehicle.rs` `VehicleStates` 계약).
- 판정은 허가가 아니다. 판정 뒤 쓰기 전에 기체가 시동할 수 있다. 쓰기 바로 전에 다시 판정하고, 긴 작업은 기체에 닿는 단계마다 다시 판정한다(`guard.rs:151-155`).
- 신선도 경계는 부록 A 공통과 같다(`STALE_AFTER = 3 s`, `crates/ops-api/src/time.rs:34`).
- 이유: 비행 중 파라미터·설정을 바꾸거나 재부팅하면 기체가 떨어진다. 옛 GCS에는 같은 판정이 위치마다 따로 있었고 서로 달랐다. 어떤 곳은 모름을 통과시키고(보정 시작·재부팅), 어떤 곳은 검사가 없었다(파라미터 쓰기, RC 보정 적용). 한 벌로 모아 가장 엄격한 쪽에 맞춘다(명세 README 공통 개선 방향).
- 옛 정본: `backend/telemetry/fleet_arming_guard.py:14-27`(`vehicles_blocking_maintenance`). 플릿 전체를 보고, armed=true면 `vehicle_armed`, armed 모름이거나 (stale이고 링크가 끊겼다고 알려지지 않았으면) `telemetry_stale`이다. stale disarmed라도 링크 끊김이 확실하면 통과시켰다. 텔레메트리 상태가 없는 기체는 보지 않아 막지 않았다. 코드는 `:10-11`. `7b31347be9`(2026-09-28)가 정기 DB 백업 연기와 함께 넣었다. 옛 시험 `tests/telemetry/test_fleet_arming_guard.py:22-47`.
- 옛 보조 판정. 옛 정본을 부르는 곳은 셋뿐이었다(첫 실행 초기화·재시작, DB 백업, 저장소 전환). 나머지는 다음을 썼다.
  - `armed_of`(`app.py:977-983`). 상태 없는 기체는 시동 아님으로 통과시켰다. 3.0 s를 넘어야(`>`) 모름이다. 링크 끊김을 보지 않아 끊긴 stale disarmed는 막았다. 설정 Push, 서명, AI 배포, OTA가 썼다.
  - `flight_possible`(`app.py:985-990`, `telemetry/vehicle_flight_status.py:21-32`). ARMED와 UNKNOWN만 비행 가능으로 봐서 armed 모름과 stale disarmed를 통과시켰다.
- 옛 정본과 새 규칙의 차이. 새 `Maintenance`는 링크 끊긴 stale disarmed도 `LinkLost`로 막는다. 이름 붙인 기체가 코어에 없으면 막는다. 옛 코드 둘(`vehicle_armed`, `telemetry_stale`)은 사유 넷(`Armed`, `ArmedUnknown`, `Stale`, `LinkLost`)으로 나뉜다.
- 시험(규칙): `b_armed_blocks`, `b_unknown_blocks`, `b_stale_blocks`, `b_link_lost_blocks`, `b_airborne_keys_exception`, `b_ground_retrieval_policy_table`(`crates/ops-api/tests/appendix_b.rs:157-304`, 합쳐짐)
- PR: G2-06(합쳐짐, #17)

### 적용 위치

- 지금 `guard.rs`(`:56-93`)에 `GuardSite` 30개가 있다. 결정(2026-12-08)으로 6개가 늘고(`AiActivate`, `ListenerLostHold`, `BackgroundDefer`, `SigningRelax`, `SigningRotate`, `SigningRotateResume`), `AiRollout`과 `SetupWizardReset`이 빠져 34개가 된다. `OnboardFenceUpload`는 결정(2026-12-09)으로 G2-17이 더했다. `MissionSafetyPush`는 결정(2026-12-09 셋째)으로 G4-22가 더한다. `FieldAnalysis`는 월드 엔진 계획(사용자 승인 2026-12-09)으로 G6-20이 더한다. `SortieRelease`는 결정(2026-12-10)으로 G6-03이 더했다. `FieldAnalysis`까지 들어와 지금은 37개다. 새 위치는 그 위치를 부르는 PR이 `guard.rs`의 `guard_sites!`에 더한다. 아래 표의 PR 칸이 그 PR이다. 정책은 enum이 정한다. 호출부 동작(거부, 보류, 미룸, 재확인)은 그 판정을 받아 호출부가 하는 일이다.
- 옛 위치 칸은 그 작업의 옛 코드와 옛 판정이다. "검사 없음"이면 새 판이 처음 막는다.

| `GuardSite` | 작업 | 정책 | 호출부 동작 | 옛 위치와 옛 판정 | 시험 | PR |
| --- | --- | --- | --- | --- | --- | --- |
| `FirstRunRestart` | 첫 실행 저장 뒤 자기 재시작 | `Maintenance` | 거부 | `api/routers/setup_wizard.py:457-468`, `:531-537`. 옛 정본. 저장은 하고 재시작만 보류(`restart_blocked`), 다시 시도하지 않는다. 2차 검사 `__main__.py:161-169`, `:250-255`는 `flight_possible`이라 더 느슨하다. `6603b187`(#563) | `b_site_first_run_restart` | G3-06 |
| `FirstRunReset` | 첫 실행 초기화 | `Maintenance` | 거부 | `setup_wizard.py:479-484`. 옛 정본, 409 `vehicle_armed`·`telemetry_stale` | `b_site_first_run_reset` | G3-06 |
| `FixedEndpointRemove` | 고정 끝점 제거 | `Maintenance` | 거부 | 검사 없음 | `b_site_fixed_endpoint_remove` | G3-06 |
| `LinkRemoveSoleRoute` | 시동 기체의 유일한 경로인 링크 지우기 | `Maintenance` | 판정을 읽기만 한다. 막히면 409 `confirm_required { vehicle_name }`, 기체 이름으로 재확인하면 지우고 감사 | 검사 없음 | `b_site_link_remove_sole_route` | G2-09 |
| `OnboardFenceUpload` | 온보드 펜스 올리기 | `Maintenance` | 막히면 먼저 신선한 위치를 본다. 올릴 펜스 중 하나라도 바깥(keep-in) 또는 안(keep-out)이거나 경계에서 3 m 안이면 409 `vehicle_would_breach { fences, reason: wrong_side }`, 위치를 모르거나 stale이면 `reason: position_unknown`. 재확인으로도 풀리지 않고 기체에 아무것도 쓰지 않는다. 위치가 괜찮으면 409 `confirm_required { vehicle_name, reason }`, 기체 이름으로 재확인하면 올리고 감사. 쓰기마다 바로 전에 다시 판정 | `api/routers/vehicle_fences.py` 올리기 검사 없음 | `b_site_onboard_fence_upload` | G2-17 |
| `OnboardFenceClear` | 온보드 펜스 지우기 | `Maintenance` | 판정을 읽기만 한다. 막히면 409 `confirm_required`, 재확인하면 지우고 감사 | `api/routers/vehicle_fences.py:164` 검사 없음 | `b_site_onboard_fence_clear` | G2-17 |
| `MissionSafetyPush` | 임무 업로드의 안전 파라미터·집결점 쓰기 | `Maintenance` | 거부. 안전 설정이 있는 업로드 전체가 실패하고 임무를 보내지 않는다. 쓰기마다 바로 전에 다시 판정 | 옛 업로드는 안전 설정을 기체에 쓰지 않았다. 결정(2026-12-09 셋째)으로 새로 둔다 | `b_site_mission_safety_push` | G4-22 |
| `Unpair` | 페어링 해제 | `Maintenance` | 시동(신선하든 stale이든)과 stale disarmed는 거부. 막은 사유가 모두 `LinkLost`나 `ArmedUnknown`이면 409 `confirm_required { vehicle_name, reason }`, 기체 이름으로 재확인하면 해제하고 재확인 사유와 함께 감사. 재확인도 트랜잭션 안 첫 쓰기 바로 전에 다시 판정(결정(2026-12-09 둘째) 1) | `api/routers/vehicle_enrollment.py:369` 검사 없음 | `b_site_unpair` | G5-07 |
| `RegistryDelete` | 등록부에서 지우기 | `Maintenance` | `Unpair`와 같다. 막은 사유가 모두 `LinkLost`나 `ArmedUnknown`이면 409 `confirm_required`, 기체 이름으로 재확인하면 지우고 감사(결정(2026-12-09 둘째) 1) | `api/routers/vehicle_registry.py:200` 검사 없음 | `b_site_registry_delete` | G5-07 |
| `ConfigPush` | 설정 Push | `AirborneKeys(ai., payload.camera.)` | 거부, 접두 예외 | `fleet/vehicle_config_push.py:275-291`(`_refuse_if_armed`), `:399-401`, `:439`, `:533`, `:563`. armed·모름 모두 `vehicle_armed`. 접두만 바뀌고 비밀이 맞으면 상태 무관 통과(`:186-188`, `fleet/vehicle_desired_config.py:420-422`, `contracts/vehicle_config.py:540`). 상태 없는 기체 통과(`armed_of`). `7fe09a7edd`, 접두 `600e2987` | `b_site_config_push` | G5-12 |
| `ProfileFanOut` | 설정 일괄 적용 | `Maintenance` | 거부 | `fleet/vehicle_config_fanout.py:605-607`. `is_armed`(`vehicle_config_push.py:270-273`)가 모름을 시동 아님으로 읽어 모름 기체가 다음 단계로 간다 | `b_site_profile_fan_out` | G5-13 |
| `SigningStage` | 서명 키 단계 적용 | `Maintenance` | 거부 | `fleet/mavlink_signing_stage.py:253-284`(`_grounded`), `fleet/mavlink_signing_operations.py:282-297`. armed·모름 모두 `vehicle_armed`, 상태 없는 기체 통과. `82b5fb7abe` | `b_site_signing_stage` | G5-13 |
| `SigningEnforce` | 서명 강제 | `Maintenance` | 거부 | 같은 곳. 사이트 전체 강제 미리보기 `mavlink_signing_operations.py:261-267` | `b_site_signing_enforce` | G5-13 |
| `SigningRelax` | 서명 강제 풀기 | `Maintenance` | 거부 | `mavlink_signing_operations.py:72-80`, `:267`, `:291`(`relax_control`). `armed_of`라 상태 없는 기체 통과. 결정 4로 새로 둔다 | `b_site_signing_relax` | G5-13 |
| `SigningRotate` | 서명 키 교체 | `Maintenance` | 거부 | `mavlink_signing_operations.py:104-116`, `:292`(`rotate_control`). `armed_of`. 결정 4로 새로 둔다 | `b_site_signing_rotate` | G5-13 |
| `SigningRotateResume` | 서명 키 교체 자동 재개 | `Maintenance` | 미룸, 통과하면 이어 감 | `mavlink_signing_operations.py:157-172`, `fleet/vehicle_signed_links.py:352-360`. armed=false가 될 때까지 미루는 내부 트리거. 결정 3으로 새로 둔다 | `b_site_signing_rotate_resume` | G5-13 |
| `CompanionProvisioning` | 동반 컴퓨터 프로비저닝 | `Maintenance` | 거부 | `api/routers/companion_provisioning.py:48-53`, `:75`, `:88`. 상태 없음·모름·stale은 `telemetry_stale`, 시동은 `vehicle_armed`. 링크 끊긴 disarmed도 막아 옛 정본보다 엄격. 드론 쪽도 `vehicle_armed`로 거부할 수 있다(`fleet/adapters/http_companion_provisioning.py:205`) | `b_site_companion_provisioning` | G5-14 |
| `ParamWrite` | 파라미터 하나 쓰기 | `Maintenance` | 거부 | `api/routers/vehicle_parameters.py:105-112`, `fleet/vehicle_parameter_service.py:165` 검사 없음. 옛 계약은 "막음은 화면에서만"(`docs/core/contracts.md:177`) | `b_site_param_write` | G5-16 |
| `EscCalibration` | ESC 보정 | `Maintenance` | 거부 | 화면의 파라미터 쓰기만 있고 서버 검사 없음 | `b_site_esc_calibration` | G5-16 |
| `CalibrationStart` | 센서 보정 시작 | `Maintenance` | 거부 | `fleet/vehicle_calibration/vehicle_calibration_service.py:145-151`. armed=true만 `vehicle_armed`. 모름·stale 통과 | `b_site_calibration_start` | G5-17 |
| `CalibrationRcApply` | RC 보정 적용(파라미터 쓰기) | `Maintenance` | 거부 | 같은 파일 `:237` 검사 없음 | `b_site_calibration_rc_apply` | G5-17 |
| `AutopilotReboot` | 오토파일럿 재부팅 | `Maintenance` | 거부 | 같은 파일 `:290-293`. armed=true만, 모름·stale 통과 | `b_site_autopilot_reboot` | G5-17 |
| `SetupWizardApply` | 기체 설정 마법사 적용 | `Maintenance` | 거부 | `fleet/vehicle_setup_wizard/vehicle_setup_wizard_service.py:179-189`. 상태·armed 모름은 `vehicle_state_unknown`, 시동은 `vehicle_armed`. 그리고 줄마다 `vehicle_setup_plan_writer.py:55-89`가 armed 관측 3.0 s 미만, 링크 연결, 신원 충돌 없음을 본다. 중간 거부는 `wizard_apply_partial`. 옛 판정 중 가장 엄격. `706fe7f9` | `b_site_setup_wizard_apply` | G5-18 |
| `SetupWizardReset` | 기체 설정 마법사 초기화 | `Maintenance` | 거부 | 옛 끝점을 찾지 못했다. 결정 2로 지울 예정 | `b_site_setup_wizard_reset`(위치와 함께 지운다) | G3-07이 지운다 |
| `BaselineApply` | 기준 설정 적용 | `Maintenance` | 거부 | `vehicle_setup_wizard_service.py:248-257`. 줄마다 같은 writer 검사 | `b_site_baseline_apply` | G5-18 |
| `AiProfileApply` | AI 작업 프로필 적용 | `AirborneKeys(ai.)` | 거부, `ai.` 예외 | `fleet/ai_task_profiles/ai_task_profile_applier.py:236-238`. 설정 Push를 지나므로 `ai.`만 바뀌면 시동 중에도 적용. `fleet/vehicle_desired_config.py:55` | `b_site_ai_profile_apply` | G5-25 |
| `AiActivate` | AI 모델 활성화·교체·되돌리기 | `Maintenance` | 보류(`armed_state_unknown` 포함), 착륙 뒤 활성화. 내려받기와 준비는 이 위치를 지나지 않는다 | 결정 1로 `AiRollout`을 대신한다. 옛 판정은 미리보기 `fleet/ai_deployment/ai_deployment_service.py:687-691`, `:725-726`, `ai_rollout_plan.py:184-186`, `:237`. 송신 관문 `ai_rollout_waves.py:180-197`, `:222`. 모델 배포는 armed 모름이거나 (시동이고 `allow_armed_download`가 아니면) `waiting_landing`으로 보류. 롤백은 armed=false일 때만. 시기 없는 롤백과 프로필 job은 검사 없음. 상태 없는 기체 통과. `a7852b52` | `b_site_ai_activate` | G5-26 |
| `Ota` | 드론 SW 업데이트 | `Maintenance` | 거부, 기체에 닿는 단계마다 다시 판정 | `fleet/software_deployment/software_update_service.py:321`, `:342`, `:431-439`, `:585-590`. 시동 `vehicle_armed`, 모름 `telemetry_stale`, 상태 없는 기체 통과. `82b5fb7abe` | `b_site_ota` | G5-29 |
| `FieldAnalysis` | 착륙 뒤 현장 품질 분석을 운용자가 직접 시작 | `Maintenance`, `AllVehicles` | 거부하지 않는다. 플릿에 시동이거나 시동 상태를 모르는 기체가 하나라도 있으면 판정은 막힘이고, 호출부는 거부 대신 낮은 우선순위, 코어 절반, GPU 미사용으로 돌고 그 결정을 감사에 남긴다. 정책 칸은 판정 규칙(`Maintenance`)과 범위(`AllVehicles`, 분석 대상이 아닌 다른 기체도 본다)이고, 호출부 동작은 거부가 아니라 자원 줄이기다. 자동 실행은 `BackgroundDefer`가 미룬다. 비행 중 품질 분석은 결정(2026-12-24, G4-35)을 따른다 | 옛 제품에 없다. 월드 엔진 계획으로 새로 둔다 | `b_site_field_analysis` | G6-20 |
| `BackgroundDefer` | 배경 작업 미룸(파생 데이터 채우기, 판정 미리 계산, 보관본 전체 점검의 해시) | `Maintenance`, `AllVehicles` | 미룸, 통과하면 이어 감. 전체 점검은 파일마다, 그리고 한 파일 안에서 1 GiB마다 다시 판정하고, 막히면 그 파일을 처음부터 다시 해시한다. 캐시에서 지운 소티의 행을 잊는 일은 미루지 않는다 | `api/startup_loads.py:256`(파생 데이터 채우기), `api/judgment_prefetch.py:53`(판정 미리 받기). `flight_possible`이라 armed 모름과 stale disarmed는 미루지 않았다. 결정 3으로 새로 둔다 | `b_site_background_defer` | G6-01(G6-09, G6-10도 부른다) |
| `FlightLogRetrieval` | 비행 로그 받기 | `GroundRetrieval` | 시작 전 거부, 받는 중 막히면 일시정지, 재개는 사람이 | `flight_records/companion_retrieval.py:263-282`(`arm_block`), 120 s(`:120`, `config.py:93`, `app.py:1321`). 라우터 409(`api/routers/companion_retrieval.py:153-156`), 넣기 거부(`:308`), 시작 `paused_armed`(`:388-390`), 조각마다 일시정지(`:432-445`), 재개 거부(`:777`), 착륙 뒤 감시는 읽기만(`after_landing_retrieval.py:158-163`). `8fc11477` | `b_site_flight_log_retrieval` | G6-02 |
| `SortieRelease` | 소티 원본 해제 | `Maintenance` | 거부. 해시 전, 해시 뒤, DELETE 바로 전에 다시 판정 | 옛 `flight_records/companion_retrieval.py` 해제는 시동 검사 없음 | `b_site_sortie_release` | G6-03 |
| `AssistantCardExecute` | 도우미 카드 실행 | `Maintenance` | 카드 안 요청마다 그 요청의 위치를 그대로 지난다 | 화면 비활성화만(`docs/core/contracts.md:177`) | `b_site_assistant_card_execute` | G7-03 |
| `BackupRun` | DB 백업 | `Maintenance` | 정기 백업은 미룸, 지금 실행·내보내기는 거부 | `platform/storage/database_backup_service.py:217-239`(미룸), `:250`, `:271`, `:370-394`. 옛 정본. 판정이 예외를 내면 `telemetry_stale`. 409 매핑 `api/routers/database_backups.py:36-37`. `7b31347be9` | `b_site_backup_run` | G8-01 |
| `RestoreRestart` | 복원 확인 뒤 재시작 | `Maintenance` | 거부 | `api/routers/setup_restore.py` 시동 검사 없음(명세 README 결정 8) | `b_site_restore_restart` | G8-03 |
| `ListenerLostHold` | 주 API 리스너를 잃었을 때 종료 보류 | `Maintenance`, `AllVehicles` | 막히면 종료를 보류하고 상태에 보류를 싣는다. 통과하면 종료해 서비스가 다시 띄운다 | `__main__.py:128-158`(`_stop_when_listener_closes`). `flight_possible`이라 armed 모름과 stale disarmed는 보류하지 않았다. 결정 3으로 새로 둔다 | `b_site_listener_lost_hold` | G3-07 |
| `ShellQuit` | 데스크톱 셸 종료 | `Maintenance` | 확인 받기 | `frontend/src/app/shell_quit_probe.ts:43-45`, `deploy/windows/desktop_app/shell/src/quit_probe.rs:81-108`, `quit_decision.rs:48-54`. armed=true, 비행·복귀 중, armed 모름이면서 링크 연결이면 확인. 스트림이 stale이거나 답이 없으면 "확인 못 함" 확인. armed 모름이면서 링크 끊김, stale disarmed는 조용히 종료. `44370efd` | `b_site_shell_quit` | G8-05 |
| `Upgrade` | 설치기 업그레이드 | `Maintenance` | 거부 | `deploy/windows/gcs_installer/upgrade_checks.py:67-125`, `__main__.py:223-240`, `deploy/windows/scripts/upgrade_gcs.ps1:43`. `GET /api/v1/vehicles`의 armed 값을 신선도 없이 읽어 stale disarmed가 통과하고, 텔레메트리 없는 기체는 목록에 없다. GCS가 안 돌면 허용(`gcs_not_running`). 옛 시험 `tests/deploy/test_windows_upgrade_checks.py:23-94`. `7b31347be9` | `b_site_upgrade` | G8-06 |

### GuardSite가 없는 옛 위치

- 저장소 전환(`platform/storage/storage_switch.py:316-325`, 옛 정본, `vehicles_armed`). 새 판은 SQLite 하나라 저장소 전환이 없다. 위치도 없다.
- 임무 재개(`missions/mission_resume/resume_plan.py:46-51`, `api/routers/mission_resume.py:124-126`). armed 관측이 신선하지 않거나 모르면 `resume_state_unknown`, 시동이면 `resume_vehicle_armed`. 임무 영역의 자체 판정이다(MIS-26). 재개는 비행 명령이라 부록 A의 A-11과 A-22가 덮는다. 부록 B 위치가 아니다(결정 3).
- 옛 서명 키 교체 자동 재개, 리스너 상실 시 종료 보류, 배경 작업 미룸은 결정 3으로 위치가 생겼다(`SigningRotateResume`, `ListenerLostHold`, `BackgroundDefer`).

### 결정(2026-12-08)

- 사용자가 맡겨 조정자가 안전을 먼저 두고 정했다. 바꾸면 이 문서와 계획을 같은 PR에서 고친다.

1. AI 배포. 시동 기체도 모델을 내려받고 준비해 둘 수 있다(`dep.md`의 "다운로드만 허용" 예외를 그대로 둔다). 내려받기와 준비는 비행 컨트롤러에 닿지 않아 위치를 지나지 않는다. 돌고 있는 모델의 활성화, 교체, 되돌리기는 시동 중이거나 모르면 막는다. 위치는 `AiActivate`(`Maintenance`)이고 `AiRollout`을 대신한다. G5-26이 `guard.rs`에서 `AiRollout`을 `AiActivate`로 바꾸고 `b_site_ai_activate`를 둔다.
   - 옛 동작: `allow_armed_download`(`api/routers/ai_deploy.py:108`)인 job만 시동 기체에 모델을 받게 했다. 롤백은 armed=false일 때만이었다.
   - `guard.rs`의 `AiRollout`은 예외 없는 `Maintenance`였다.
2. `SetupWizardReset`. 이 위치에 맞는 명세 기능이 없다. `guard.rs`를 다음에 고치는 PR(G3-07, `ListenerLostHold`를 더한다)이 이 위치와 `b_site_setup_wizard_reset`을 지운다. 그 PR이 맞는 명세 기능을 찾으면 지우지 않고 이 표에 그 기능을 적는다. 그때는 G5-18이 끝점을 만든다.
   - 옛 기체 설정 마법사에는 미리보기, 적용, 기준 목록, 기준 적용만 있고 초기화 끝점이 없다. 구조 문서의 "설정 마법사 초기화"는 첫 실행 초기화(`FirstRunReset`)를 뜻했을 수 있다. 계획 G5-18은 새 `/setup-wizard/reset`을 만들기로 했었다.
3. 위치 없는 옛 판정. 리스너 상실 시 종료 보류(`ListenerLostHold`, G3-07), 배경 작업 미룸(`BackgroundDefer`, G6-01), 서명 키 교체 자동 재개(`SigningRotateResume`, G5-13)를 위치로 올린다. 셋 다 `Maintenance`라 옛 `flight_possible`보다 엄격하다. armed 모름과 stale disarmed도 보류하거나 미룬다. 임무 재개는 비행 명령이라 A-11과 A-22가 덮고 위치를 두지 않는다.
4. 서명 relax·rotate. `SigningRelax`, `SigningRotate`를 두고 둘 다 시동 중이거나 모르면 거부한다(`Maintenance`). G5-13이 더하고 `b_site_signing_relax`, `b_site_signing_rotate`를 둔다.
   - 옛 서명 조작은 enforce, relax, rotate 셋이었다. 계획은 `SigningStage`, `SigningEnforce` 둘만 두었다.
5. 이미 열린 결정. 명세 README 결정 1(파라미터 쓰기 차단), 3(기록 받기의 120 s 신뢰와 링크 끊김 예외), 8(복원 뒤 재시작), 그리고 `AllVehicles`에서 오프라인 기체가 백업·업그레이드·복원 재시작을 계속 막는 문제(G8 계획 결정)는 여기서 다시 정하지 않는다. 새 `AllVehicles` 위치 둘(`ListenerLostHold`, `BackgroundDefer`)도 그 G8 결정을 따른다. 기록 받기의 시동 근거는 옛 코드가 "arm 명령 수락"이고 새 정책은 `ArmedBasis::CommandAck`다. 보냈지만 ACK를 못 받은 arm의 처리는 G6-02가 확인한다.

### 결정(2026-12-09)

- 조정자가 G2-17 리뷰에서 정했다. ArduCopter SITL이 GUIDED로 15 m에 떠 있을 때, 기체가 바깥에 있는 keep-in을 `action=land`로 올리자 0.6 s 만에 200이 왔고 기체가 LAND로 바뀌어 내려왔다. 올리기에 시동 검사도 위치 검사도 없었기 때문이다.

1. `GuardSite::OnboardFenceUpload`(`Maintenance`)를 둔다.
2. 신선한 disarmed면 그대로 올린다.
3. 막히면(시동, 모름, stale, 링크 끊김) 409 `confirm_required { vehicle_name, reason }`이다. `?confirm=<기체 이름>`으로 다시 보내면 올리고, 지우기와 같이 감사에 남긴다.
4. 막힌 기체의 신선한 위치가 올릴 keep-in 밖이거나 keep-out 안이면 409 `vehicle_would_breach { fences: [이름] }`로 거부한다. 경계에서 3 m(침범 해제 여유) 안도 같다. 재확인으로도 풀리지 않고 기체에 아무것도 쓰지 않는다. 운용자가 기체를 먼저 옮긴다. 위치를 모르거나 stale이거나 신원을 믿지 못하면 `reason: position_unknown`으로 같이 거부한다.
5. 항목을 보내기 바로 전, 동작·켜기 파라미터를 쓰기 바로 전마다 3과 4를 다시 판정한다. 지우기의 재판정과 같다.
6. 쓰기 순서. ArduPilot은 `FENCE_ACTION`, 항목, `FENCE_TYPE`, `FENCE_ENABLE=1` 순이다. 켜져 있는 펜스에 다시 올려도 새 폴리곤을 옛 동작으로 집행하는 순간이 없다. PX4는 `GF_ACTION`을 항목보다 먼저 쓴다.
7. 첫 쓰기 뒤의 실패는 모두 `onboard: unknown`으로 답하고 결과와 함께 감사한다. 지우기도 미리 감사하지 않고 결과(`done`, `blocked`, `failed`)를 감사한다.

### 결정(2026-12-09 둘째)

- 조정자가 G5-07 뒤에 정했다. `Unpair`와 `RegistryDelete`를 그냥 거부하면 링크 끊김(`LinkLost`)과 코어가 본 적 없는 sysid(`ArmedUnknown`)도 막힌다. 팔았거나 폐기했거나 한 번도 켜지 않은 기체를 영영 지울 수 없다.

1. 이 두 위치만 판정의 막은 사유가 모두 `LinkLost`나 `ArmedUnknown`이면 409 `confirm_required { vehicle_name, reason }`로 답한다. `reason`은 `link_lost` 또는 `armed_unknown`이다.
2. `?confirm=<기체 이름>`으로 다시 보내면 진행하고, 감사에 `confirmed`, `guard_site`, `vehicle_name`, `reason`을 남긴다. 응답 모양과 감사 키는 `LinkRemoveSoleRoute`, `OnboardFenceClear`와 같다(`ops_api::Confirmation`).
3. `Armed`(신선하든 stale이든, 시동을 먼저 본다)와 `Stale`(링크는 살아 있고 disarmed 관측이 3 s를 넘었다)은 그대로 `maintenance_blocked`로 거부한다. 재확인으로 풀리지 않는다.
4. 재확인 요청도 트랜잭션 안 첫 쓰기 바로 전에 다시 판정한다. 409와 재확인 사이에 시동한 기체는 거부된다.
5. 해제 뒤 드론 에이전트 알림은 그대로다. 꺼진 기체는 `unreachable`로 답한다.

### 결정(2026-12-09 셋째)

- 사용자가 임무 안전 설정을 업로드와 함께 기체에 올리라고 정했다(2026-12-09). 조정자가 시동 판정을 이렇게 정했다.

1. `GuardSite::MissionSafetyPush`(`Maintenance`)를 둔다. 안전 파라미터와 집결점 쓰기가 지난다.
2. 비행 중 업로드는 원래대로 `vehicle_airborne`으로 거부한다(명세 README 결정 2). 이 위치는 시동만 걸린 지상 기체도 막는다. 페일세이프 값을 시동 중에 바꾸지 않기 때문이다.
3. 안전 설정이 비어 있는 업로드는 이 위치를 지나지 않는다. 그 업로드는 시동만 걸린 지상 기체에도 지금처럼 올라간다.

### 결정(2026-12-24, G4-35)

- 조정자가 G4-35 설계 리뷰에서 정했다. 비행 중 품질 분석은 분석하는 기체가 시동 중일 때만 돈다. `BackgroundDefer`로 미루면 영영 돌지 않는다.

1. 비행 중 품질 분석은 `BackgroundDefer`로 미루지 않는다. 그 기체가 시동 중일 때만 돌고 기체에 아무것도 쓰지 않는다. 위치를 두지 않는다.
2. 언제나 `FieldAnalysis`의 자원 줄이기로 돈다. 낮은 우선순위 스레드, GCS 전체 `min(2, max(1, 코어/2))`개, CPU만, Geometry만.
3. 비행마다 감사 한 줄(`records.in_flight_analysis_throttle`)에 sysid와 업로드 id를 남긴다.
