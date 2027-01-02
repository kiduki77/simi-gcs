## 부록 C. 임무 업로드 관문

- 이 문서가 부록 C의 정본이다. 구조 문서([`../../architecture.md`](../../architecture.md) 부록 C)는 요약이다. 표기와 출처 규칙은 [`appendix-a.md`](appendix-a.md) 머리와 같다.
- 관문은 운용(링크, 파라미터 읽기), 플릿(장착 이력, 동반 컴퓨터 능력), 카탈로그(카메라 사양)를 함께 읽는다. 그래서 영역 crate가 아니라 조립 코드 `apps/simi-gcs/src/assembly/upload_gate.rs`에 둔다(G5-30). 시험은 `apps/simi-gcs/tests/appendix_c.rs`다.
- 옛 출처는 `backend/api/routers/vehicle_missions.py`(`PUT /api/v1/vehicles/{id}/missions/upload`, `:174-244`)다.

### 순서

1. 측량 의도가 임무와 맞지 않으면 의도만 버리고 계속한다(`:180-184`).
2. 펌웨어 프로필을 찾고 임무를 직렬화한다. 검증 실패는 400이다.
3. 관문. `survey_camera_refusal(...) or capture_refusal(...)`(`:200`). 첫 거부가 409 `api_error(409, code, **facts)`(`:203`)로 나간다. 사실 값은 `detail.params`에 실린다.
4. 코덱 인코딩(A-24). 그 뒤 송신(A-17 임무 단일 비행).

- 새 판은 3과 4 사이에 C-6~C-9를 더한다. 순서는 지형 추종 펼치기(C-7), 공역 판정(C-6), 고도 상한(C-9), 안전 설정 올리기와 대조(C-8), 임무 송신이다. C-6~C-9는 옛 관문에 없던 규칙이라 옛 출처가 없다. 사용자 결정(2026-12-09)으로 업로드를 내보내기 전에 넣는다.
- 관문에는 비행 상태 검사가 없다. 옛 서버는 업로드(`:174-244`)에서 armed와 고도를 읽지 않고, 지우기(`DELETE`, `:306-312`)도 바로 지운다. 비행 중 업로드는 화면만 막았다(`frontend/src/plan/use_plan_upload.ts:110-112`, 비행·복귀 중). 서버가 막을지는 명세 README 결정 2이고, `mis.md`는 `vehicle_airborne` 거부를 안으로 적었다. 이 부록은 그 결정을 다시 정하지 않는다.

### C-1 측량 카메라 불일치(`survey_camera_mismatch`)

- 규칙: 임무의 측량 계획에 카메라가 있고, 기체 장착 이력에서 `primary` 자리의 첫 카메라 사양을 찾았을 때 둘이 다르면 거부한다. 다름은 센서 폭·높이나 초점 거리가 0.01 mm보다 차이 나거나, 이미지 폭·높이 픽셀이 하나라도 다른 것이다. 사실 값은 `{planned, mounted}`(계획 카메라 이름, 장착 카메라 "제조사 모델")이다.
- 이유: 계획한 카메라와 달린 카메라가 다르면 GSD와 촬영 간격이 틀어진다(`:132` 주석). `c95d9170`(2026-11-18, #504).
- 출처: `vehicle_missions.py:35`(`_CAMERA_MM_TOLERANCE = 0.01`), `:133-155`. 장착 이력은 `payload_registry.list_mounted`(지워지지 않은 장착 행에 부품을 붙여 읽음).
- 옛 시험: `tests/missions/test_survey_intent.py:311`, `:321`, `:326`, `:341`, `:346`, `:353`.
- 시험: `c1_survey_camera_mismatch`
- PR: G5-30

### C-2 촬영 미지원(`capture_unsupported`)

- 규칙: 임무에 거리 촬영(`camera_trigger_distance`, 거리 > 0 m)이 있으면 `mission_photo` 능력이, 영상 시작·정지가 있으면 `mission_video` 능력이 필요하다. 동반 컴퓨터의 AI 관측을 5.0 s 기한으로 다시 받아, 관측이 없거나 필요한 능력이 참이 아니면 거부한다. 모르는 능력 이름도 참이 아니므로 거부한다. 사실 값은 `{vehicle_id, missing}`이다.
- 이유: 촬영 임무는 실제로 찍을 수 있는 기체에만 올린다. 확인하지 못하면 거부한다(`:106` 주석). `a6d90855`(2026-10-25).
- 출처: `vehicle_missions.py:107-119`. 능력 이름 `backend/contracts/companion_provisioning.py:29-30`. 관측 `backend/fleet/vehicle_ai_observation.py:40-41`.
- 옛 시험: `tests/missions/test_mission_api.py:450`, `:485`, `:497`.
- 시험: `c2_capture_unsupported`
- PR: G5-30
- **결정(2026-12-08)**: 동반 컴퓨터를 다시 묻지 못하면(5.0 s 기한 초과, 닿지 않음) 관문은 `capture_capability_unknown { vehicle_id, reason }`으로 거부한다. 메모리의 묵은 관측으로 통과시키지 않는다. `c2_capture_unsupported`가 이 경우도 본다.
  - 옛 동작: 다시 받기가 시간을 넘기거나 동반 컴퓨터에 닿지 않으면 옛 서비스는 메모리의 마지막 관측을 `stale=True`로 돌려준다(`backend/fleet/vehicle_ai_observation_service.py:195-197`). 관문은 `stale`을 보지 않아서 예전 능력으로 통과한다. 주석의 "확인하지 못하면 거부"와 어긋난다.
  - 구조 문서: "AI 관측 갱신으로 실시간 확인". 결정은 이 문장을 묵은 관측에도 적용한다.

### C-3 촬영 트리거를 읽지 못함(`capture_trigger_unreadable`)

- 규칙: `mission_photo`가 필요하고 펌웨어가 PX4일 때만 본다. `TRIG_MODE`, `TRIG_INTERFACE`를 차례로 기체에서 실시간으로 읽는다. 읽기가 실패하면 거부한다. 사실 값은 `{param}`이다. ArduPilot과 영상만 있는 임무는 파라미터를 보지 않는다.
- 이유: 촬영 설정을 확인하지 못한 기체에는 촬영 임무를 올리지 않는다. 못 읽은 것도 거부다(`:126` 주석). `a6d90855`(2026-10-25).
- 출처: `vehicle_missions.py:120-126`.
- 옛 시험: 없다. 새 시험이 처음 고정한다.
- 시험: `c3_capture_trigger_unreadable`
- PR: G5-30

### C-4 촬영 트리거 미설정(`capture_trigger_unconfigured`)

- 규칙: C-3과 같은 조건에서 읽은 값을 INT32 bytewise로 풀어, `TRIG_MODE`가 4가 아니거나 `TRIG_INTERFACE`가 3이 아니면 거부한다. 사실 값은 `{param, wanted, current}`다.
- 이유: PX4는 `TRIG_MODE`를 기동 때만 읽어 셔터 모듈을 띄운다. 바꿨으면 재부팅해야 한다(`:121` 주석). 두 파라미터는 INT32라 PX4가 bytewise로 싣는다(4가 5.6e-45로 보인다). `a6d90855`(2026-10-25).
- 출처: `vehicle_missions.py:120-129`.
- 옛 시험: `tests/missions/test_mission_api.py:461`, `:473`.
- 시험: `c4_capture_trigger_unconfigured`
- PR: G5-30

### C-5 카메라를 모르면 막지 않는다

- 규칙: C-1은 다음일 때 통과한다. 측량 계획이나 계획 카메라가 없다. 장착 이력 저장소가 없다. 장착 이력 읽기가 실패했다(경고만 남긴다). `primary` 자리에 카메라 사양을 가진 장착이 없다. C-2~C-4는 이 규칙과 상관없이 돈다.
- 이유: 옛 코드는 장착 카메라를 알 수 없으면 판단 근거가 없다고 보고 막지 않는다(`:132` 주석 "달린 것을 알 수 없으면 막지 않는다"). 그 밖의 이유를 적은 커밋은 찾지 못했다. `c95d9170`(2026-11-18, #504).
- 출처: `vehicle_missions.py:133-155`.
- 옛 시험: `tests/missions/test_survey_intent.py`(C-1과 같은 묶음).
- 시험: `c5_camera_unknown_does_not_block`
- PR: G5-30

### C-6 공역(`airspace_prohibited`, `airspace_unverified`)

- 규칙: 업로드 때 서버가 펼친 경로를 받아 둔 V-World 공역 자료(MIS-36)로 다시 판정한다. 막는 층(비행금지구역 `LT_C_AISPRHC`, 비행제한구역 `LT_C_AISRESC`, 관제권 `LT_C_AISCTRC`, 위험구역 `LT_C_AISDNGC`) 도형 안의 점이나 그 도형을 지나는 구간이 있으면 409 `airspace_prohibited { zones }`로 거부한다. 요청에 운용자가 적은 비행 승인 번호가 있으면 올리고, 번호를 감사와 업로드 기록에 남긴다. 승인 번호는 운용자 누구나 넣는다. 관리자 권한을 요구하지 않는다(사용자 결정 2026-12-09). 감사 행에 행위자, 번호, 걸린 구역, 기체 sysid가 남는다.
- 계획 영역을 덮는 자료가 없거나, 막는 층 하나라도 받지 않았거나, 받은 지 정한 날수(기본 28일)가 지났으면 409 `airspace_unverified { reason, fetched_at }`로 거부한다. 요청이 확인 못 함을 명시하면 올리고, 그 사실을 감사와 업로드 기록에 남긴다. 조용히 통과하는 길은 없다.
- 알리는 층에 걸리면 막지 않고 걸린 구역을 업로드 기록에 남긴다.
- 귀환 항목의 직선은 home, 올린 뒤의 모든 집결점, PX4 `RTL_TYPE` 1·3의 임무 착륙까지 판정한다. 목적지를 읽지 못했으면 `return_unknown`으로 확인 못 함이다. 귀환 직선에 걸린 구역은 `return_to`로 그 목적지를 보인다(issue-109).
- 이유: 공역 판정이 없으면 금지 공역 임무가 그대로 올라간다. 자료가 없을 때 통과시키면 오프라인 현장에서 판정이 조용히 사라진다. 실제 운용에는 승인받은 관제권 비행이 있어 승인 번호로 넘길 길을 둔다(사용자 결정 2026-12-09, 조정자 기본값).
- 시험: `c6_airspace_prohibited_refused`, `c6_airspace_permit_recorded`(관리자가 아닌 운용자), `c6_airspace_unverified_needs_ack`, `c6_airspace_advisory_recorded`
- PR: G4-09(판정과 정책 함수는 G4-21)

### C-7 지형 모름(`terrain_unknown`, `home_unknown`)

- 규칙: 지형 기준이나 AMSL 고도가 있는 임무는 업로드 때 home 상대 고도로 펼친다(MIS-35). 경로 표본 하나라도 지형이 모르면 409 `terrain_unknown { reason, point }`, 기체의 신선한 HOME_POSITION이 없으면 409 `home_unknown`으로 거부한다. 우회는 없다. 모르는 표고를 0 m로 채우지 않는다.
- 펼친 구간이 지형 ceiling 위 여유를 지키지 못하면 `terrain_clearance { point, clearance_m }`로 거부한다.
- 이유: 지형을 모른 채 지형 추종 임무를 올리면 기체가 언덕에 닿는다.
- 시험: `c7_terrain_unknown_refuses_never_zero`, `c7_home_unknown_refuses`, `c7_clearance_below_ceiling_refuses`
- PR: G4-09(펼치기 함수는 G4-19)

### C-8 안전 설정 대조(`safety_not_verified`)

- 규칙: 임무 안전 설정(MIS-38)이 있는 업로드는 안전 파라미터, 집결점, 온보드 펜스를 임무보다 먼저 올리고, 끝난 뒤 모두 다시 읽어 대조한다. 하나라도 다르면 업로드는 실패 `safety_not_verified { item, wanted, read }`다. 안전 설정을 다 올리지 못하면 임무를 보내지 않는다.
- 링크 손실 값도 대조한다(사용자 결정 2026-12-09). GCS 링크만 끊기면 임무를 계속하고, RC가 끊기면 혼자든 GCS 링크와 함께든 RTL이다. ArduPilot `FS_OPTIONS` bit1 켬·bit0 끔, `FS_THR_ENABLE`=RTL, `FS_GCS_ENABLE` 켬. PX4 `COM_DLL_EXCEPT`에 mission 포함, `NAV_RCL_ACT`=RTL, `COM_RCL_EXCEPT`에 mission 제외. 비트 마스크는 정한 비트만 대조한다.
- 재개 위치 전제도 대조한다(#136). ArduCopter `MIS_RESTART`는 0만 받는다. 1이면 preview와 업로드가 409 `safety_param_unsupported { param, value }`, 목록에 없으면 409 `safety_param_missing { field: mission_restart }`다. 업로드 뒤 바뀌면 임무에 들어가는 명령의 대조가 409 `safety_unverified { cause: differs, name: MIS_RESTART }`로 막는다. PX4는 읽지 않는다.
- 쓰기는 `ArmedGuard(MissionSafetyPush)`를 지난다(부록 B). 시동 중이거나 시동 상태를 모르면 409 `maintenance_blocked`다.
- 이유: 쓴 값을 읽어 보지 않으면 기체가 어떤 복귀 고도와 페일세이프로 나는지 알 수 없다.
- 시험: `c8_safety_readback_mismatch_fails_upload`, `c8_safety_push_skips_equal_values`, `c8_mission_not_sent_after_safety_failure`, `c8_link_loss_values_read_back`, `safety_mis_restart.rs`의 `mis_restart_one_refuses_push`, `mis_restart_missing_refuses_push`, `mis_restart_change_fails_the_start_check`
- PR: G4-09(올리기 함수는 G4-22)

### C-9 고도 상한(`altitude_above_limit`)

- 규칙: 업로드 때 서버가 펼친 경로의 점과 구간 표본마다 지면 위 고도를 지형(MIS-35)으로 계산한다. 하나라도 설정한 상한(기본 지면 위 150 m)을 넘으면 409 `altitude_above_limit { point, agl_m, limit_m }`로 거부한다. home 상대 임무라도 표본 하나의 지형을 모르면 지면 위 고도를 알 수 없으니 409 `terrain_unknown { reason, point }`로 거부한다. 모르는 표고를 0 m로 채우지 않는다(C-7과 같은 규칙). 요청에 비행 승인 번호가 있으면 올리고, 번호, 최고 고도, 그때의 상한을 감사와 업로드 기록에 남긴다.
- 상한은 설정 값(`map.altitude.default_max_agl_m`, G3-04 지도 절)이고 코드에 고정한 값이 없다. 기본값은 관리자만 바꾸고 그 변경도 감사에 남는다. 승인 번호는 운용자 누구나 넣는다(사용자 결정 2026-12-09).
- 이유: 고객 항우연은 국가기관이라 고고도 비행 승인을 받을 수 있다. 고정 상한은 승인받은 비행을 막는다. 승인 없는 고고도 비행은 번호 없이 지나지 못한다. 공역 차단 풀기(C-6)와 같은 규칙이다.
- 시험: `c9_altitude_above_limit_refused`, `c9_altitude_permit_recorded`, `c9_terrain_unknown_refuses_never_zero`
- PR: G4-09(검사와 정책 함수는 G4-22)
