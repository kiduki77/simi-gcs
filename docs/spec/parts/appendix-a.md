## 부록 A. 명령 안전 불변식

- 이 문서가 부록 A의 정본이다. 구조 문서([`../../architecture.md`](../../architecture.md) 부록 A)는 한 줄 요약이다. 부록 B는 [`appendix-b.md`](appendix-b.md), 부록 C는 [`appendix-c.md`](appendix-c.md).
- 규칙 문장은 옛 코드가 실제로 하는 일이다. 구조 문서나 계획([`../../plan/simi-gcs.md`](../../plan/simi-gcs.md))과 다른 곳은 **결정(2026-12-08)**에 새 규칙을 적었다. 옛 동작과 계획 문장은 맥락으로 남겼다. 결정이 규칙 문장과 다르면 결정을 따르고, 시험은 결정을 고정한다. 결정은 사용자가 맡겨 조정자가 안전을 먼저 두고 정했다. 결정을 바꾸면 이 문서와 계획을 같은 PR에서 고친다.
- 옛 출처는 `dx-sky_gcs`의 고정 커밋 `5bd79025bc`(`parity/pins.toml`의 `old_gcs_commit`)에서 `파일:행`이다. 경로는 저장소 뿌리 기준이고, 같은 칸에서 반복되는 파일은 파일 이름만 쓴다.
- 커밋은 옛 저장소 커밋 앞 10자리다. 옛 GitHub 이슈는 열 수 없어서 커밋 메시지와 옛 이슈 보드(`docs/core/issue_resolved.md`, `a117b34219`에서 지움)에 적힌 번호만 적었다. ISS-번호는 그 보드의 번호다.
- 시험 이름과 PR은 계획의 안전 불변식 시험 표와 같다. 시험은 `crates/ops-vehicle/tests/appendix_a.rs`와 `crates/ops-link/tests/appendix_a.rs`에 둔다. Rust 칸은 이미 합쳐진 코드의 위치다.

### 공통

- 판정 순서(옛 `backend/commands/dispatch.py:887-956` `_process`)
  1. 추적 verb는 따로 간다(A-13).
  2. 인코딩. 펌웨어·매개변수 검사가 여기서 먼저 거부한다.
  3. `_validate`. 비행 상태 검사(A-1~A-11).
  4. goto·land_here 지오펜스(A-6).
  5. 패드 순서(A-22).
  6. PX4 set_current 확인.
  7. ArduPilot arm 로그 양보(A-23).
  8. 송신. 링크 단계 검사(A-15~A-17)가 여기서 돈다.
- 신선도. 전체 상태는 마지막 갱신 뒤 3.0 s 이상이면 stale이다(`dispatch.py:705`). 정확히 3.0 s도 stale이다. 관측별 신선도는 3.0 s 미만이면 신선하다(`backend/contracts/telemetry_freshness.py:7`, `:10-12`). Rust는 `STALE_AFTER = 3 s`이고 `Fresh::as_of`가 3 s 미만만 신선으로 읽는다(`crates/ops-api/src/time.rs:34`). 경계가 같다.
- 비행 중은 armed이고 홈 기준 고도가 1.0 m보다 높은 것이다(`backend/contracts/airborne_threshold.py:10` `AIRBORNE_ALT_M`). Rust는 `ops_api::Airborne`(`crates/ops-api/src/vehicle.rs:42`)이다.
- 거부 코드. `_validate`의 거부는 모두 `precondition_failed`(409)와 한국어 문장이다. 인코딩 거부(`profile_unresolved`, `unsupported_firmware`, `home_unknown`, `position_unknown`, `heading_unknown`, `invalid_param`)는 `_validate`보다 먼저 나온다(`dispatch.py:892-897`, `backend/api/errors.py:15-45`). 새 API는 이것을 `RejectReason` 닫힌 enum으로 나눈다. 이름은 바뀌어도 되고 상황은 오류 의미 표가 모두 덮는다.
- 옛 시험의 `test_commands.py`는 `tests/commands/test_commands.py`다.

### A-1 비행 중 disarm 차단

- 규칙: armed가 참이고 홈 기준 고도가 알려져 있고 1.0 m보다 높으면 disarm을 거부한다. 신선도는 보지 않는다. stale한 비행 중 상태도 막는다. 고도 모름, armed 모름, 상태 없음은 막지 않고 기체의 착지 판정에 맡긴다. 신선한 armed=false면 "이미 시동이 꺼져 있다"로 따로 거부한다.
- 이유: 비행 중 disarm은 추락이다. 고도를 모를 때 막으면 지상 기체의 disarm까지 막는다. `423b236456`(2026-07-15)이 SITL에서 409를 확인하고 넣었다. 임계값은 표시와 명령이 같은 값을 쓰도록 `55f581ced2`(2026-08-11, W-029)가 계약으로 옮겼다.
- 출처: `backend/commands/dispatch.py:714-720`(`_validate`), `backend/contracts/airborne_threshold.py:10`.
- 옛 시험: `test_commands.py`의 `test_inflight_disarm_blocked_but_grounded_disarm_passes`, `test_disarm_allows_boundary_but_blocks_above_it`, `test_disarm_with_unknown_altitude_uses_vehicle_landed_gate`, `test_disarm_keeps_unknown_arming_state_pass_through`.
- Rust: `crates/ops-vehicle/src/command/validate.rs`의 `disarm`. armed와 고도는 `Seen::last`로 신선도와 상관없이 본다. 1.0 m는 `crates/ops-vehicle/src/status.rs`의 `AIRBORNE_ALT_M`이다.
- 시험: `a01_disarm_blocked_when_airborne`, `a01_disarm_allowed_when_altitude_unknown`
- PR: G2-14
- 참고: 강제 disarm(param2=21196)은 이 규칙을 우회하므로 넣지 않는다(OPS-06).

### A-2 stale은 모름

- 규칙: 마지막 갱신 뒤 3.0 s 이상 지난 상태는 모름으로 본다. 효과는 일곱 가지다.
  - arm. armed=true가 신선할 때만 "이미 시동"으로 거부한다. stale이면 보낸다.
  - disarm. armed=false가 신선할 때만 "이미 꺼짐"으로 거부한다. 비행 중 차단(A-1)은 stale이어도 남는다.
  - takeoff, ArduPilot mission_start. disarmed 거부와 ArduPilot GUIDED 검사(A-8, A-11)는 신선할 때만 한다.
  - mission_start의 모드 검사. 거꾸로 모드가 신선해야 한다. stale이나 모름은 거부한다(A-11 결정 2026-12-11, #125).
  - PX4 mission_start의 armed 검사. 거꾸로 MAVLink가 이끄는 armed=true가 신선해야 한다(A-11 결정 2026-12-23, #126).
  - 비행 중 전용 verb. 지상·disarmed·GUIDED 검사(A-3, A-9)는 신선할 때만 한다.
  - motor_test. 거꾸로 stale이면 거부한다(A-10).
- 이유: stale 텔레메트리는 모름과 같다. 다만 마지막 관측이 공중이면 disarm은 계속 막는다. 다기체 운용에서 오래된 상태를 현재처럼 쓰던 것을 `671fdb7708`(2026-08-20, W-039, PR #144)이 고쳤다. 화면의 `STALE_AFTER_MS = 3000`과 같은 값이다.
- 출처: `dispatch.py:705`, `:712-722`, `:733`, `:750-751`, `:756`. `backend/contracts/telemetry_freshness.py:7`(`TELEMETRY_STALE_AFTER_S = 3.0`).
- 옛 시험: `test_commands.py`의 `test_stale_armed_is_not_treated_as_current_for_arm`, `test_stale_airborne_still_blocks_disarm`.
- Rust: `crates/ops-api/src/time.rs:34`(`STALE_AFTER`), `Fresh::as_of`. 검증은 호출자가 주는 `now`로 신선도를 잰다(`crates/ops-vehicle/src/command/validate.rs`의 `validate`, `Reading::of`). 기체 actor는 게시할 때 자기 시계로 미리보기를 만들고 관측이 3 s를 넘는 순간에 깨어난다(`crates/ops-vehicle/src/actor.rs`의 `next_wake`). 송신자는 송신 시각으로 다시 검증한다. 그래서 actor가 멈춰 스냅샷이 묵어도 신선도가 필요한 verb는 거부된다(`an_hour_old_snapshot_refuses_every_freshness_verb`).
- 시험: `a02_stale_armed_does_not_block_arm_disarm`, `a02_stale_airborne_still_blocks_disarm`
- PR: G2-14
- 참고: 구조 문서 요약은 arm·disarm만 적었다. 나머지 네 효과도 이 규칙이다.

### A-3 비행 중 전용 verb

- 규칙: goto, land_here, change_altitude, set_yaw, hold_yaw가 대상이다. 상태가 신선할 때 armed=false면 거부한다. armed=true이고 고도가 알려져 있고 1.0 m 이하면 거부한다. stale, armed 모름, 고도 모름은 통과한다. A-4는 그래도 적용된다.
- 이유: 지상 기체는 DO_REPOSITION과 CONDITION_YAW에 ACCEPTED만 주고 움직이지 않는다. 보냈다고 답하는 조용한 무동작이 가장 나쁜 거짓말이다. goto는 `ab4512cae4`(2026-08-21), change_altitude·set_yaw·hold_yaw는 `6f474501be`(2026-08-21), land_here는 `d5dd8c4a6d`(2026-09-07)가 넣었다.
- 출처: `dispatch.py:144`(`_AIRBORNE_ONLY_VERBS`), `:727-738`.
- 옛 시험: `test_commands.py`의 `test_goto_blocked_when_certainly_disarmed`, `test_goto_blocked_on_the_ground_instead_of_silently_doing_nothing`, `test_goto_passes_when_altitude_unknown`, `test_change_altitude_blocked_on_the_ground`, `test_yaw_commands_blocked_on_the_ground`.
- Rust: `crates/ops-vehicle/src/command/validate.rs`의 `airborne_only`.
- 시험: `a03_airborne_only_verbs_rejected_on_ground`
- PR: G2-14
- **결정(2026-12-08)**: armed를 모르면(관측한 적 없음) 이 다섯 verb를 고도와 상관없이 거부한다. 구조 문서가 옛 1 m 예외를 이긴다. 신선한 armed=false와 armed=true에 고도 1.0 m 이하는 그대로 거부한다. stale(A-2)과 armed=true에 고도 모름은 통과한다. `a03_airborne_only_verbs_rejected_on_ground`가 armed 모름 거부와 통과하는 두 경우를 함께 고정한다.
  - 옛 동작: 고도 검사를 armed=true일 때만 한다. armed 모름에 고도 0.3 m면 통과한다.
  - 결정 전 구조 문서: "disarmed이거나 alt ≤ 1 m면 거부". Rust `Airborne`은 armed와 고도를 한 값으로 접는다.

### A-4 관측을 싣는 verb

- 규칙: change_altitude는 관측 위치를, hold_yaw는 관측 기수를 명령에 그대로 싣는다.
  - 한 번도 관측하지 못했으면 인코딩에서 `position_unknown`, `heading_unknown`으로 거부한다. 기수가 NaN이거나 0~360° 밖이어도 `heading_unknown`이다.
  - 관측이 3.0 s 이상 묵었으면 `precondition_failed`로 거부한다. 전체 상태가 신선한지와 상관없이 돈다.
  - 관측 시각은 그 값을 담은 표본만 갱신한다. HEARTBEAT와 재연결은 갱신하지 않는다.
- 이유: 10 s 묵은 위치를 DO_REPOSITION에 실으면 기체가 지나온 길로 되돌아간다(`dispatch.py:176` 주석). 상수는 `6f474501be`(2026-08-21), 관측별 시각은 `d8fcd474c8`(2026-09-14)가 넣었다.
- 출처: `dispatch.py:177`(`_OBSERVATION_CARRYING_VERBS`), `:729-732`, `:348-354`, `:425-432`.
- 옛 시험: `test_commands.py`의 `test_change_altitude_refuses_stale_position`, `test_hold_yaw_refuses_stale_heading`, `test_change_altitude_refuses_when_position_unobserved`. `tests/commands/test_observation_freshness.py::test_heartbeat_cannot_refresh_observation_carried_by_command`.
- Rust: `crates/ops-vehicle/src/command/validate.rs`의 `current`(신선해야 한다)와 `observed`(관측한 적이 있어야 한다). 유한하지 않은 위치와 0~360° 밖 기수는 `Reading::position`, `Reading::heading`이 관측 없음으로 읽는다.
- 시험: `a04_observation_verbs_rejected_when_basis_stale`
- PR: G2-14

### A-5 지정 착륙(land_here)

- 규칙
  - 위치가 없거나 3.0 s 이상 묵었으면 `precondition_failed`로 거부한다. 그 뒤 goto와 같은 인코딩(DO_REPOSITION), A-3, 지오펜스(A-6)를 지난다.
  - 송신이 성공하면 실제로 보낸 점을 기다린다. 펜스에 잘렸으면 잘린 점이다.
  - 도착은 0.5 s마다 본다. 위치가 신선하고, 보낸 점과의 수평 거리가 3.0 m 이하이고, 지면 속도가 모름이거나 신선한 1.0 m/s 이하이면 도착이다. 거리는 111,320 m/도 등장방형 근사로 잰다.
  - 기한은 60 s + 이동 거리 / 2 m/s다. 거리는 시작 때 상태로 잰다. 그때 위치가 없으면 60 s다. 기한을 넘기면 LAND를 보내지 않고 기체는 그 자리에 머문다.
  - 신선한 armed=false가 오면 LAND 없이 끝낸다.
  - 도착하면 LAND를 일반 명령 경로로 보낸다(`source=land_here`).
  - 그 기체로 오는 다음 운용자 요청 하나가 대기를 취소한다. 인코딩·검증보다 먼저 취소하므로 거부되거나 형식이 틀린 요청도 취소한다. 새 land_here는 대기를 다시 건다.
  - 서버가 스스로 보내는 명령(패드 순서 단계, land_here 착륙)은 대기를 취소하지 않는다. 옛 코드는 내부 명령도 취소했다. 패드 순서 등록은 순서에 든 기체마다 대기를 끝낸다. 그래서 기체는 패드 순서와 land_here 대기에 함께 들지 않는다.
  - 아직 나가지 않은 착륙은 대기를 시작한 뒤 운용자 입력이 하나라도 있었으면 보내지 않는다(`Overtaken`). 도착을 판정한 뒤 착륙을 링크에 넣기 전에 온 입력도 그렇다.
- 이유: NAV_LAND에 좌표를 실으면 ArduCopter가 ACCEPTED를 주고 제자리에 착륙했다(SITL 수평 이동 0.0 m). 그래서 GCS가 이동과 착륙을 잇는다. 속도 조건이 없으면 목표를 지나가는 중에 착륙한다. 기한은 포기선이라 순항보다 느린 2 m/s로 나눠 맞바람에 느려진 기체를 자르지 않는다. `d5dd8c4a6d`(2026-09-07).
- 출처: `backend/commands/land_here_sequencer.py:21`(3.0 m), `:24`(1.0 m/s), `:26`(0.5 s), `:30-31`(60 s, 2 m/s), `:36-39`, `:89-142`. `dispatch.py:707-711`, `:844-848`, `:952-955`.
- 옛 시험: `tests/commands/test_land_here_sequencer.py` 12개(`test_반경_안이면_닿은_것으로_본다`, `test_목표를_지나가는_중이면_아직_도착이_아니다`, `test_속도_미상은_도착을_막지_않는다`, `test_시한을_넘기면_착륙을_잇지_않는다` 등). `test_commands.py`의 `test_다음_명령_하나가_착륙_대기를_푼다`, `test_land_here가_펜스에_잘리면_잘린_지점을_기다린다`.
- Rust: 위치 신선도 거부는 `crates/ops-vehicle/src/command/validate.rs`의 `Verb::LandHere` 분기다(G2-14). 도착 대기는 `crates/ops-vehicle/src/sequencer/land_here.rs`의 `LandHere`다. 0.5 s마다 보지 않고 기체 스냅샷 `watch`가 바뀔 때마다 본다. 취소는 운용자 요청이 기체의 차례 안에서 도착할 때 한다. `Commander::issue`와 `Commander::interrupt`가 차선 도착(`crates/ops-vehicle/src/command/lane.rs`의 `Turn::arrive`) 바로 뒤에 `LandHere::cancel`을 부른다. HTTP 경로는 body를 읽지 못해도 `Commander::interrupt`로 취소한다. `Commander::cancel_land_here`는 없앴다. 패드 순서 등록(`Commander::register_pad_order`)은 순서에 든 기체마다 `LandHere::cancel`을 부른다. 취소는 기체마다 입력 번호를 하나 올린다. land_here는 자기 취소 직후의 번호를 들고 ACK를 기다리고, 그동안 번호가 바뀌었으면 대기를 시작하지 않는다. 그래서 ACK를 기다리는 사이에 온 다음 명령(거부된 것, 읽지 못한 것 포함)이 이긴다. 운용자 land_here는 펜스 클램프를 마치고 차례를 다시 잡을 때도 번호를 본다. 클램프 사이에 번호가 바뀌었으면(패드 순서 등록, 사진·짐벌 요청 따위) 409 `overtaken`으로 끝나고 아무것도 보내지 않으며 패드 순서 기체도 풀지 않는다. 도착과 기한을 한 번에 보면 기한이 이긴다. 64 KiB를 넘는 body는 `simi-http` 관문이 처리기 전에 413으로 돌려보내므로 취소하지 않는다. 차선 입구에서 503 `vehicle_busy`로 거부된 요청(A-19)도 취소하지 않는다. 대기는 스냅샷 `pending.land_here`(목표점, 기한)에 실린다. 착륙은 출처 `CommandSource::Internal(Internal(InternalKind::LandHere { wait }))`로 보낸다. `wait`는 대기를 시작한 때의 입력 번호다. 착륙은 차선 도착을 거치지 않는다. 기체의 차례 안에서 링크에 넣기 직전에 `LandHere::generation`이 `wait`와 같은지 보고, 다르면 보내지 않고 `Overtaken`으로 끝난다. 링크에는 `QueuedBy::LandHere`와 `EarlierCopies::Keep`으로 넣는다. 그래서 착륙은 다른 명령의 사본을 멈추지 않고, 같은 LAND를 운용자가 보내면 409 `request_in_flight`(`source: land_here`)다(A-17). 이동 고도는 기체가 지금 나는 고도다(계획의 `LandHere`에 고도 칸이 없다).
- 시험: `a05_land_here_rejects_stale_position`, `a05_land_here_arrival_3m_deadline`, `a05_land_here_cancelled_by_next_command`, `a05_land_here_input_during_the_ack_cancels`, `a05_land_here_no_landing_past_the_deadline`, `a05_unparsed_request_during_the_ack_cancels_land_here`(`crates/ops-vehicle/tests/command_http.rs`), `a05_a_payload_request_cancels_land_here`, `a05_an_operator_request_after_the_landing_stops_its_copies`, `a22_registering_a_pad_order_ends_a_land_here_wait`(`crates/ops-vehicle/tests/order.rs`), `a05_an_operator_request_at_arrival_drops_the_landing`(`crates/ops-vehicle/src/command/order_tests.rs`)
- PR: G2-18
- 참고: 구조 문서의 "상태가 없으면 거부"는 옛 코드에서 인코딩의 `profile_unresolved`로 나온다. 거부라는 결과는 같다. 옛 시험은 기한 식과 3.0 m 바깥 경계를 고정하지 않았다. `a05_land_here_arrival_3m_deadline`이 처음 고정한다. `a05_land_here_cancelled_by_next_command`는 거부된 다음 명령도 취소하는지 본다.

### A-6 지오펜스 클램프

- 규칙
  - goto와 land_here에만 적용한다. change_altitude와 takeoff는 펜스를 보지 않는다.
  - 펜스 저장소를 아직 읽지 못했거나 읽기에 실패했으면 `geofence_unknown`이다. 등록된 펜스가 없으면 목표를 그대로 보낸다.
  - 다른 기체에만 적용되는 펜스는 건너뛴다.
  - 현재 위치는 3.0 s 미만의 관측만 쓴다. 위치가 없거나 묵었으면 경로를 긋지 않고 목표점만 본다. 목표가 금지 구역 +5 m 안이거나 허용 구역 −5 m 밖이면 `geofence_blocked`다.
  - 위치가 있으면 펜스마다 5 m 여유를 둔 안전 이동 비율을 구하고 가장 짧은 것을 쓴다.
  - 기체가 이미 그 펜스의 판정선(5 m 여유 띠 포함) 너머에 있으면 그 펜스는 건너뛴다. 밖으로 밀려난 기체가 돌아올 수 있게 하려는 것이다.
  - 잘린 이동이 1.0 m 미만이면 `geofence_blocked`다. 잘리지 않은 이동은 짧아도 보낸다.
  - 잘린 목표는 1e7 정수로 반올림해 다시 인코딩한다. 수락 응답에 `geofence_clamp` 조정(요청점, 적용점, 펜스 이름)을 싣는다.
  - 허용 구역이 작아 안쪽 5 m 버퍼가 비면 실제 경계로 판정한다.
  - 침범 판정은 명령 관문과 별개인 감시다. 실제 경계(0 m)에서 올리고, 합법 영역으로 3.0 m 들어와야 내린다.
- 이유: 5 m는 기체 `FENCE_MARGIN` 기본값 2 m보다 크게 잡아 명령한 목표가 온보드 페일세이프 띠에 들어가 RTL을 일으키지 않게 한다. 1 m는 30 cm 이동을 보냈다고 답하면 운용자가 움직인 줄 알기 때문이다. 3 m 히스테리시스는 경계에서 GPS가 흔들릴 때 침범과 해제가 표본마다 뒤집히지 않게 한다. 빈 캐시는 "펜스가 없다"가 아니라 "모른다"다. 클램프·5 m·1 m는 `9893ca9491`(2026-08-24), 3 m와 작은 허용 구역은 `8a076cb955`(2026-08-27), `geofence_unknown`은 `83459751e2`(2026-10-23)가 넣었다.
- 출처: `backend/spatial/geofence.py:44`(5.0 m), `:49`(3.0 m), `:52`(1.0 m), `:242-287`(`clamp_destination`), `:318-327`. `backend/spatial/query.py:89-108`. `dispatch.py:1096-1126`(`_gate_goto`, `_position_of`). 운용 조립은 `backend/app.py:644-648`, `:676`.
- 옛 시험: `test_commands.py`의 `test_goto는_지오펜스_경계_앞에서_잘려_나간다`, `test_펜스를_모르면_이동_명령을_보내지_않는다`, `test_묵은_위치로는_경로를_긋지_않고_목표만_본다`. `tests/spatial/test_spatial.py`의 `test_이미_금지_구역_안에_있으면_그_펜스는_제한하지_않는다`, `test_판정선에_붙어_있으면_그_방향으로는_못_간다`, `test_keep_in_clear_requires_safe_margin_after_breach`.
- Rust: 판정은 `crates/ops-vehicle/src/fence/clamp.rs`의 `clamp`다. 5 m와 3 m는 `crates/ops-vehicle/src/fence/mod.rs`의 `Margin`, 작은 허용 구역은 `Fence::margin`이 본다. 검증은 `crates/ops-vehicle/src/command/validate.rs`의 `MoveCheck`로 묻고 거절 이유를 `GeofenceBlocked`의 `why`(`target`, `path_crosses`, `short_move`, `toward_breach`, `outside_area`)에 싣는다. 등록부는 `crates/ops-vehicle/src/fence/registry.rs`다. 표를 읽기 전이나 저장된 행 하나라도 읽을 수 없으면 `Fences::NotLoaded`이고 goto와 land_here는 `GeofenceUnknown`이다. 침범 감시는 `crates/ops-vehicle/src/fence/breach.rs`의 `BreachWatch`다. 기하는 `crates/simi-geo/src/polygon.rs`가 평면(UTM-K)에서 정확히 푼다. 후퇴 판정은 `Fence::retreats`이고, 경계까지 거리가 줄지 않는지를 `ValidPolygon::distance_monotone`이 정확히 본다. UTM-K 판정 영역은 `crates/simi-geo/src/tm.rs`의 `in_area`다. fixture 대조는 `crates/ops-vehicle/tests/clamp_fixture.rs`이고 뺀 건과 이유를 `EXCLUDED`에 적는다.
- 시험: `a06_goto_clamped_5m_inside`, `a06_short_move_blocked`, `a06_fence_unknown`, `a06_outside_fence_ignored`, `a06_goto_refused_without_fresh_position`, `a06_breach_hysteresis_3m`, `a06_path_crossing_keepout_rejected`, `a06_breached_vehicle_moves_only_outward`, `a06_outside_the_utmk_area_refused`, `a06_the_first_band_on_the_path_decides`. 독립 오라클(감김수와 촘촘한 표본) 대조는 `crates/ops-vehicle/tests/fence_property.rs`, 땅 위 5 m 확인은 `crates/ops-vehicle/tests/fence_area.rs`다.
- PR: G2-16
- **결정(2026-12-08)**
  1. 짧은 이동. 펜스 클램프가 1.0 m 미만으로 자른 이동만 `geofence_blocked`다(옛 동작). 운용자가 일부러 보낸 짧은 이동은 보낸다. `a06_short_move_blocked`는 이 뜻으로 고정한다.
     - 결정 전 구조 문서와 계획 G2-16: "1 m 미만 이동은 `geofence_blocked`".
     - 옛 동작: 펜스에 잘린 이동만 1 m로 본다. 펜스와 상관없는 0.3 m goto는 보낸다.
  2. 여유 띠 안이나 경계 너머의 기체. 펜스를 건너뛰지 않는다. 목표는 늘 클램프한다. 현재 위치에서 목표까지의 직선이 금지 구역을 가로지르거나 허용 구역 밖으로 나가면 `geofence_blocked`로 거부한다. 이미 여유 띠 안이거나 경계를 넘은 기체는 넘은 경계에서 멀어지는 목표로만 움직일 수 있다. 그 밖의 목표는 `geofence_blocked`다. 시험은 `a06_path_crossing_keepout_rejected`, `a06_breached_vehicle_moves_only_outward`다. 위치를 모르거나 묵었으면 경로를 긋지 않고 목표점만 보는 규칙은 그대로였다. 2026-12-09 결정 4가 이것을 거부로 바꿨다.
     - 결정 전 계획 G2-16: "이미 밖에 있는 펜스는 무시".
     - 옛 동작: 경계 안쪽 5 m 여유 띠에 있는 기체도 그 펜스를 통째로 무시한다. 그래서 금지 구역 경계에서 3 m 떨어진 기체가 금지 구역 안쪽을 목표로 한 goto는 잘리지 않고 나간다.
     - `clamp_matches_python` fixture 중 옛 코드가 펜스를 건너뛰었거나 가로지르는 경로를 잘라 보낸 건은 대조에서 빼고 위 두 시험이 맡는다.
- **결정(2026-12-09)**
  1. 후퇴. 결정 2의 "멀어지는 목표"를 이렇게 정한다. 기체가 펜스의 여유 띠 안이나 경계 너머에서 출발하면, 경로가 여유 띠를 벗어나 합법 쪽 안쪽(경계에서 5 m 넘게 들어간 곳)에 닿을 때까지 합법 깊이가 줄지 않아야 한다. 경계 너머에서는 경계에 가까워지기만 하고, 경계를 넘은 뒤에는 멀어지기만 하며 다시 넘어가지 않는다. 그렇지 않으면 `toward_breach`다.
     - 일부만 후퇴해도 보낸다. 끝점이 아직 금지 구역 안이거나 허용 구역 밖이어도, 출발점보다 깊으면 침범을 줄이는 이동이다. 운용자가 조금씩 빠져나올 수 있어야 한다.
     - 끝점이 출발점보다 깊지 않으면 거부한다. 경계를 따라가거나 제자리인 이동이 그렇다.
     - 경로가 합법 쪽 안쪽에 닿으면 그 지점부터는 띠 밖에서 출발한 기체와 같은 규칙이다. 띠에 한 번 들어가 끝까지 머물면 들어간 곳으로 자르고, 들어갔다 나오면 `path_crosses`다. 그래서 경계 너머에서 구역을 가로질러 반대편 경계 너머로 가는 목표는 그대로 나가지 않는다. 반대편 띠의 진입점으로 잘린다. 서쪽 띠 안에서 동쪽 띠 안으로 가는 목표도 동쪽 띠 진입점으로 잘린다.
     - 띠 안에서 합법 쪽 안쪽에 닿지 않고 경계를 넘었다가 되돌아 나가는 경로, 금지 구역 안에서 반대편 경계로 빠져나가는 경로는 깊이가 줄어서 `toward_breach`다.
     - fixture 중 결정 1로 바뀐 건 가운데 6건은 이제 잘린다(`clamped`). 기체가 띠 밖으로 돌아온 뒤 목표가 다른 쪽 띠 안에 있는 건이다. `already_outside-006`도 그런 건이라 대조에서 뺐다. 옛 코드는 띠 안의 목표를 그대로 보냈다.
  2. UTM-K 판정 영역. 펜스와 목표, 현재 위치는 EPSG:5179 사용 영역(동경 122.71°~134.28°, 북위 28.6°~40.27°)에 0.5° 여유를 더한 상자 안이어야 하고, 그 점의 축척이 1에서 0.19 % 안이어야 한다. 축척 조건 때문에 동서는 중앙 자오선 127.5°E에서 호로 약 4° 안이다. 이 안에서는 5 m 여유가 땅 위에서 1 cm 안으로 맞는다.
     - 정점이 영역 밖이면 펜스를 `invalid_fence`로 거부한다. 투영한 좌표가 비유한이거나 있을 수 없는 값이어도 같다.
     - 펜스가 있을 때 목표나 현재 위치가 영역 밖이면 자르지 않고 `outside_area`로 거부한다.
     - 침범 감시는 영역 밖 표본을 표본이 없는 것으로 본다. 모든 펜스가 영역 안에 있으므로 영역을 벗어난 기체는 그 전 표본에서 허용 구역 경계를 넘었다.
     - 세계 어디서나 쓰려면 펜스마다 국지 TM을 두는 일이 남았다.
  3. 펜스 모양 한도. 가로세로 중 긴 변이 100 km를 넘거나, 긴 변이 최소 간격의 10,000배를 넘는 가는 조각, 지도(경위도)에서 그린 면적이 UTM-K 면적과 10 % 넘게 다른 고리(같은 위도 위의 세 점 같은)는 `invalid_fence`다. 검증은 저장 전에 async 스레드 밖에서 돈다. 허용 구역 깊이 탐색은 칸 하나에서 시작해 칸 수 한도 안에서 끝난다. 그래서 저장된 나쁜 행도 등록부를 정해진 시간 안에 "읽지 않음"으로 두고 오류를 남긴다.

  4. 신선한 위치 없는 이동. 기체에 적용되는 펜스가 하나라도 있으면 goto와 land_here는 신선한 위치(3.0 s 미만, A-5와 같은 기준)가 있어야 한다. 위치를 본 적이 없으면 `observation_unknown`, 묵었으면 `observation_stale`로 409 거부하고 아무것도 보내지 않는다. 판정은 미리보기(`availability`)와 발행이 같다. 적용되는 펜스가 없으면 전처럼 목표를 그대로 보낸다. rtl, land, change_speed는 그대로다(A-26). 시험은 `a06_goto_refused_without_fresh_position`이다.
     - 결정 전 규칙: "위치가 없거나 묵었으면 경로를 긋지 않고 목표점만 본다." 독립 검토(G2-16)에서 묵은 위치로는 금지 구역을 가로지르는 직선 goto가 기체로 나가고, 같은 goto가 신선한 위치로는 `path_crosses`로 거부되는 것을 찾았다.
     - 그래서 `FenceBlock::Target`(목표만 본 거부)은 없앴다. 클램프 미리보기는 이 경우 `no_fresh_position`을 답한다.
     - `clamp_matches_python` fixture의 `no_position-001`~`030`은 대조에서 빼고 이 결정이 맡는다.
  5. 후퇴 깊이의 최소. 결정 1의 "출발점보다 깊다"는 1 cm 이상 깊은 것이다. 반올림만으로 경계를 따라가는 이동이 후퇴로 보이지 않게 한다.
  6. 클램프는 정점이 많으면 수십 ms가 걸려 async 스레드 밖에서 돈다. 펜스 이동 명령의 검증과 클램프 미리보기가 그렇다. 다른 명령은 그 자리에서 검증해 비상 명령이 blocking 스레드를 기다리지 않는다.
### A-7 펌웨어 모름

- 규칙
  - 모드 verb(set_mode, pause, continue)는 autopilot을 모르면 `profile_unresolved`, 알지만 지원하지 않으면 `unsupported_firmware`다.
  - 고도 프레임이 필요한 verb(takeoff, goto, land_here, change_altitude). ArduPilot은 `GLOBAL_RELATIVE_ALT_INT`에 요청 고도를 싣는다. PX4는 `GLOBAL_INT`에 홈 AMSL + 요청 고도를 싣는다. PX4에서 홈 AMSL이 없거나 유한하지 않으면 `home_unknown`이다. 그 밖의 펌웨어나 모름은 `profile_unresolved`다.
  - 기수 verb는 A-9, 모터 verb는 A-10이 정한다.
  - 비상 verb(land, rtl, change_speed)와 disarm만 펌웨어와 기체 종류를 보지 않는다. 나머지 verb는 멀티로터이고 펌웨어를 알아야 한다(아래 2026-12-09 결정).
- 이유: ArduPilot 모드 번호를 PX4에 보내면 ACK는 성공인데 다른 모드로 바뀐다(`44a3f26cc4`, 2026-07-29, W-018, PR #46). PX4가 takeoff를 ACK하고 0.13 m만 올랐다(`ad03f0722b`, 2026-08-19, W-032, PR #141). PX4 v1.17은 상대 고도 프레임을 무시해서 상대 고도 goto가 기체를 땅으로 보낸 관측이 있다(ISS-131, `dispatch.py:298` 주석).
- 출처: `dispatch.py:111-114`(`_UNRESOLVED_FIRMWARE`), `:285-305`(`_home_relative_frame`), `:629-652`, `:690-695`.
- 옛 시험: `test_commands.py`의 `test_set_mode_without_heartbeat_is_rejected_not_guessed`, `test_takeoff_with_unknown_firmware_refuses_to_guess_altitude_datum`, `test_px4_takeoff_without_home_altitude_refuses_to_guess`, `test_px4_goto_refuses_without_home_altitude`, `test_px4_goto_sends_amsl_because_px4_ignores_the_relative_frame`.
- Rust: `crates/ops-vehicle/src/command/validate.rs`의 `known_multirotor`, `mode_change`, `altitude_frame`.
- 시험: `a07_profile_unresolved_rejects_all_mode_verbs`, `a07_only_emergency_verbs_reach_a_vehicle_that_is_not_a_known_multirotor`, `a07_px4_goto_requires_home_amsl`
- PR: G2-14, G4-18
- 참고: 구조 문서는 `home_unknown`을 PX4 goto·takeoff만 적었다. 옛 코드는 PX4 land_here와 change_altitude에도 적용한다. `a07_*`은 모드 verb 셋과 고도 프레임 verb 넷을 모두 덮는다.
- **결정(2026-12-09, G4-18 멀티로터만)**: GCS는 멀티로터만 받는다. 고정익, VTOL, 헬리콥터는 `Profile::Unsupported`다. 지도와 목록에는 보이지만 명령과 올리기는 거부한다.
  - `Unsupported`와 `Unresolved`인 기체에 가는 verb는 land, rtl, change_speed, disarm뿐이다. 운용자가 뜻밖의 기체를 늘 내릴 수 있어야 해서다. 네 verb는 펌웨어와 상관없는 명령 번호로 나간다.
  - 나머지 verb(arm, takeoff, set_mode, pause, continue, mission_start, set_current, goto, land_here, change_altitude, set_yaw, hold_yaw, capture, gimbal, 추적 verb 셋, motor_test, motor_stop)는 거부한다. `Unsupported`는 `vehicle_unsupported { mav_type }`다. `Unresolved`는 `profile_unresolved`이고, 모터 verb만 A-10대로 `unsupported_firmware`다. 모름은 통과가 아니다.
  - 이 판정은 verb의 다른 검사보다 먼저 돈다. 미리보기(`availability`)와 발행이 같은 `verdict`를 쓴다.
  - 임무와 펜스의 올리기, 받기, 지우기는 링크 관리자에서 `MissionCodec::for_vehicle`이 막는다(`crates/ops-link/src/mission_tx.rs`). 파라미터 읽기와 쓰기는 `ParamError::VehicleUnsupported`다.
  - 첫 하트비트 뒤에 기체 종류가 바뀌면 다음 하트비트부터 새 종류로 판정한다.
  - 준비 상태의 온보드 펜스 검사는 `Unsupported`에 `onboard_fence_unsupported`, `Unresolved`에 `profile_unresolved`로 모름을 보인다. 전에 검증한 기록이 있어도 통과로 보이지 않는다.

### A-8 이륙(takeoff)

- 규칙: 신선한 armed=false면 거부한다. ArduPilot은 상태가 신선하고 모드를 알며(`None`도 `UNKNOWN`도 아님) GUIDED가 아니면 거부한다. PX4에는 모드 검사가 없다. 비행 중 takeoff는 막지 않는다.
- 이유: ArduPilot NAV_TAKEOFF는 GUIDED에서만 동작한다. PX4 NAV_TAKEOFF는 스스로 AUTO.TAKEOFF로 바꾼다(`dispatch.py:724` 주석). GUIDED 전제는 `736ff4007d`(2026-07-13)가 넣었다. armed 모름을 거짓 거부하던 것은 `423b236456`(2026-07-15)이 3값 판정으로 고쳤다. ArduPilot 한정은 `ad03f0722b`(PR #141)다.
- 출처: `dispatch.py:99`(`_GUIDED_MODE`), `:721-726`, `:441-457`.
- 옛 시험: `test_commands.py`의 `test_px4_takeoff_when_disarmed_fails_precondition`, `test_ardupilot_takeoff_in_non_guided_mode_fails_precondition`, `test_px4_takeoff_in_posctl_passes_without_guided_precondition`, `test_takeoff_passes_when_armed_unknown_and_mode_guided`.
- Rust: `crates/ops-vehicle/src/command/validate.rs`의 `Verb::Takeoff` 분기(`not_disarmed`, `guided_if_ardupilot`).
- 시험: `a08_ardupilot_takeoff_guided_only`, `a08_takeoff_rejected_when_disarmed`
- PR: G2-14

### A-9 기수 verb

- 규칙: set_yaw, hold_yaw는 ArduPilot 전용이다. 인코딩에서 PX4는 `unsupported_firmware`, 모름은 `profile_unresolved`로 거부한다. 상태가 신선하고 ArduPilot 모드를 알며 GUIDED가 아니면 거부한다. A-3과 A-4도 함께 적용된다. set_yaw 각도는 ±360° 안, 절대 기수는 0 이상, `relative`는 bool이다. CONDITION_YAW param2=0(기본 회전 속도)으로 보낸다.
- 이유: CONDITION_YAW를 명령으로 처리하는 펌웨어는 ArduPilot뿐이다. GUIDED가 아니면 ACCEPTED만 주고 기수는 그대로다(`dispatch.py:739` 주석). `6f474501be`(2026-08-21).
- 출처: `dispatch.py:376-388`(`_condition_yaw_firmware_gate`), `:739-746`.
- 옛 시험: `test_commands.py`의 `test_yaw_commands_refused_on_px4_and_unknown_firmware`, `test_yaw_commands_blocked_outside_guided_on_ardupilot`.
- Rust: `crates/ops-vehicle/src/command/validate.rs`의 `yaw_firmware`, `guided_if_ardupilot`.
- 시험: `a09_yaw_verbs_ardupilot_guided_only`
- PR: G2-14

### A-10 모터 시험

- 규칙
  - motor_test는 ArduPilot·PX4만 받는다. 그 밖은 `unsupported_firmware`다. 모터 번호는 1 이상 정수, 스로틀은 0 % 초과 30 % 이하, 시간은 0 s 초과 3 s 이하다. 벗어나면 `invalid_param`이다.
  - 상태가 stale이거나 armed=true이거나 armed 모름이면 거부한다. 신선한 armed=false일 때만 보낸다.
  - ArduPilot은 `DO_MOTOR_TEST(motor, 0, throttle, timeout)`, PX4는 명령 310 `ACTUATOR_TEST(throttle/100, timeout, 0, 0, motor)`로 보낸다.
  - motor_stop은 시동 조건이 없다. 펌웨어는 ArduPilot·PX4여야 하고, PX4는 모터 번호가 있어야 한다.
- 이유: 링크가 끊기면 모터가 그 시간만큼 돈다(3 s 상한). 프롭을 단 채 30 %를 넘으면 기체가 뒤집힌다. 화면만이 아니라 서버도 검사한다. `d137e57941`(2026-08-24, DD-014)이 넣었고, PX4 지원과 신선한 disarmed 요구는 `2f0bc46ed1`(2026-08-26)에서 들어온 것으로 보인다(추정, `git log -G` 기준).
- 출처: `dispatch.py:151`(3.0 s), `:154`(30.0 %), `:157`(310), `:538-621`, `:747-755`.
- 옛 시험: `test_commands.py`의 `test_motor_test_is_refused_while_armed`, `test_motor_stop_is_not_gated_on_arming`, `test_motor_test_caps_throttle_and_duration`, `test_px4_motor_test_requires_fresh_explicitly_disarmed_telemetry`, `test_px4_motor_stop_without_a_motor_is_refused_not_silent`.
- Rust: 범위는 `crates/ops-vehicle/src/command/types.rs`의 `MotorNo`, `ThrottlePct`, `TestSecs`가 만들 때 막는다. 판정은 `crates/ops-vehicle/src/command/validate.rs`의 `Verb::MotorTest`, `Verb::MotorStop` 분기와 `motor_firmware`다. PX4 모터 번호는 `parameters`가 본다.
- 시험: `a10_motor_test_limits_and_disarmed`, `a10_motor_stop_unconditional`
- PR: G2-14
- **결정(2026-12-08)**: motor_stop은 기체 상태 조건이 없다. armed, 비행 중, 링크 신선도는 막지 않는다. 입력은 맞아야 한다. 펌웨어를 모르면 인코딩을 몰라서 `unsupported_firmware`로 거부하고, PX4는 모터 번호가 있어야 한다(없으면 `invalid_param`). 그래서 `Command::MotorStop`은 `motor: Option<MotorNo>`를 싣는다. `a10_motor_stop_unconditional`의 "조건 없음"은 상태에 대한 말이다. G2-05 후속(MotorStop의 모터 번호)도 이것으로 닫는다.
  - 결정 전 구조 문서와 시험 이름: "motor_stop은 조건 없음".
  - 옛 동작: 펌웨어를 모르면 `unsupported_firmware`, PX4에서 모터 번호가 없으면 `invalid_param`. 시동 조건은 없다.
  - 참고로 새 `ops.md`의 `duration_s`는 옛 필드 `timeout_s`다.

### A-11 임무 시작(mission_start)

- 규칙: ArduPilot은 신선한 armed=false면 거부하고 armed 모름이나 stale은 통과한다. PX4는 armed=true가 신선해야 한다. 신선한 모드가 그 펌웨어의 임무 모드(ArduCopter AUTO와 AUTO_RTL, PX4 MISSION과 RTL)면 409 `vehicle_in_mission_mode { mode }`다. 모드가 stale이거나 모르면 거부한다. `first_item`은 0 이상 정수다. 번호는 MISSION_CURRENT 번호다. ArduPilot은 1부터 세고 0도 첫 항목이다. PX4는 0부터 센다. ArduPilot은 첫 항목(0, 1)만 받고, 2 이상은 400 `invalid_param { field: first_item }`이다. 패드 순서 대기(A-22)는 따로 적용된다.
- 이유: MISSION_START는 펌웨어가 스스로 AUTO로 바꾼다. "AUTO가 아니면 거부" 초안은 자기모순이라 버렸다. `e17c97fb62`(2026-07-29, W-014, PR #46). stale 완화는 `671fdb7708`(PR #144)이다.
- 출처: `dispatch.py:245-251`, `:756-758`.
- 옛 시험: `test_commands.py`의 `test_mission_start_blocked_only_when_certainly_disarmed`, `test_mission_start_does_not_check_mode`, `test_mission_start_passes_when_armed_unknown`.
- Rust: `crates/ops-vehicle/src/command/validate.rs`의 `not_disarmed`, `armed_now`, `outside_mission`, `parameters`. `crates/ops-vehicle/src/command/issue.rs`의 `frames`, `Frames::ItemThenStart`, `StartStage`, `AfterItem`, `IssueError::PartlySent`. `crates/simi-mavlink/src/modes.rs`의 `ModeTable::flies_mission`.
- 시험: `a11_mission_start_rejected_when_disarmed`, `a11_ardupilot_start_sets_the_first_item_then_starts`, `a11_mission_start_refused_in_the_mission_mode`, `a11_px4_mission_start_needs_fresh_armed`, `a11_px4_start_sets_the_item_then_the_mission_mode`. 나머지는 아래 #125, #126 결정에 적는다.
- PR: G2-14
- **결정(2026-12-11, G4-22 시작 전 대조)**: GCS가 임무를 시작하거나 임무로 들어가는 명령(`mission_start`, AUTO/MISSION 계열 `set_mode`, `continue`, 임무 모드의 `arm`)은 보내기 전에 마지막으로 검증한 안전 설정을 기체에서 다시 읽어 대조한다(C-8, 최대 13 s). 다르거나 모르면 409 `safety_unverified { cause }`다. 위 규칙(신선한 armed=false만 거부)은 그대로이고 대조는 그 뒤에 더해진다. 비상 명령과의 관계는 A-26의 같은 날 결정이다.
  - 대조는 판마다 전제 표(G4-22 설계 §4.12)의 모든 전제와 `keep_vehicle` 기록 비트, 펜스·집결점 단계의 봉인 값, 펌웨어 종류·판·빌드(AUTOPILOT_VERSION의 `flight_sw_version`, `flight_custom_version` 날 바이트)를 본다. 빌드가 다르면 영구 거부 `board_changed`다.
  - 남는 위험. 아래는 대조가 보지 못한다.
    - 파라미터는 0인데 실행 중에 켜진 펜스(RC 보조 스위치 `RCx_OPTION = 11`, 다른 GCS의 `MAV_CMD_DO_FENCE_ENABLE`). ArduPilot은 판정보다 낮은 상한으로 복귀를 자른다. Simi는 `DO_FENCE_ENABLE`을 보내지 않는다.
    - 집결점 목록과 펜스 기하. ArduPilot은 `RALLY_TOTAL`, `FENCE_TOTAL` 봉인이 개수 변화만 잡는다. PX4에서 파라미터를 바꾸지 않고 온보드 펜스만 올리는 경우는 잡지 못한다. G4-37이 닫는다.
    - 면제 범위 밖 페일세이프(EKF, GPS, 진동, 충돌, ADS-B, 바람, 비행 시간)와 조종기 스위치(`FLTMODE*`, `RCx_OPTION`).
    - 같은 커밋에서 기능만 다르게 구운 빌드(같은 판, 같은 git 해시). 업로드 때 목록에 없던 이름(예 OA를 넣은 빌드의 `OA_TYPE`)이 생겨도 대조는 그 이름을 읽지 않는다.
    - `RCMAP_THROTTLE`을 바꾸고 재부팅하지 않은 기체. 파라미터 값과 실제 스로틀 채널이 다르다. 업로드 뒤에 바꾸면 `differs`로 막힌다.
    - PX4 `CBRK_FLIGHTTERM`(실패 감지기의 Terminate를 경고로 바꾸는 차단기, 기본 121212), 실패 감지기 `FD_*`(자세 한계, 고도 잃음, 외부 ATS의 비행 종료), `COM_ACT_FAIL_ACT` 4(모터 고장 감지의 Terminate). 셋 다 비정상 상태(뒤집힘, 고장, 외부 신호)에서 시작한다. `CBRK_FLIGHTTERM`의 열쇠를 거부하면 모든 기본 기체가 거부되고 종료가 켜진다(G4-22 결정 20).
  - Rust: `crates/ops-mission/src/safety/verify.rs`의 `verify_safety`, `crates/ops-vehicle/src/command/issue.rs`의 `needs_verify`. 시험: `crates/ops-mission/tests/safety_verify.rs`, `safety_premises.rs`의 `every_premise_change_refuses`, `verify_refuses_other_build`, `crates/ops-vehicle/tests/mission_safety.rs`.
  - PR: G4-22
- **결정(2026-12-11, #125)**: ArduPilot mission_start는 두 프레임이다. `DO_SET_MISSION_CURRENT(0)`이 링크의 깨끗한 답을 받은 뒤에만 `MISSION_START(0, 0)`을 보낸다. 둘째 프레임 앞에서 요청은 차례를 다시 쥐고, 가장 새 운용자 요청인지, 검증(모드 포함), 같은 프레임인지, 패드 순서 관문을 다시 지난다. 첫 프레임이 기체로 나갔을 수 있는 오류는 `stage`(`set_current`, `start`)를 싣는다. 링크가 첫 프레임을 큐에 넣기 전에 거부했을 때(`request_in_flight`, `link_congested`, `vehicle_identity_restricted`, `link_signing_pending`)만 없다. 첫 프레임의 `link_down`, `vehicle_identity_conflict`는 보낸 뒤에도 나므로 `stage`를 싣는다.
- **결정(2026-12-11, #125)**: 두 펌웨어 모두 임무를 나는 기체의 mission_start를 거부한다. 운용자는 먼저 pause(ArduCopter BRAKE, PX4 LOITER)하고 시작한다. 서버 자신의 PX4 임무 재개(G4-12)는 일부러 MISSION 모드에서 시작을 보내므로 이 거부를 받지 않는다. armed 판정(#126)은 받는다. 그 시작은 DO_SET_MODE(MISSION)이다. 그 단계는 기체가 임무 모드일 때만 나간다.
  - 이유: ArduCopter 4.5.7은 MISSION_START의 param1을 읽지 않고, 4.6.3과 4.7.3은 0이 아니면 DENIED다. 어느 판이든 AUTO 진입은 `MIS_RESTART`대로 `start()`나 `resume()`을 부른다(기본 0이면 멈춘 항목에서 이어 간다). 첫 항목에 커서를 둔 뒤 들어가면 두 길이 같은 곳에 닿는다. 2 이상은 받지 않는다. 안전 설정 대조(C-8)가 MIS_RESTART=0을 보아도, 대조와 송신 사이에 1로 바뀌면 기체는 첫 항목으로 간다(#136). 임무가 도는 동안에는 커서를 옮기는 프레임 하나가 곧바로 임무를 처음부터 다시 시작한다(`AP_Mission.cpp:623-629`). 둘째 프레임이 막히면 운용자가 실패로 들은 재시작이 남고, AUTO_RTL이면 failsafe 착륙 순서가 지워진다. 멈춘 기체에서는 첫 프레임이 커서만 옮긴다. 옛 W-014가 버린 "AUTO가 아니면 거부"와 반대 방향이다. 그 초안은 MISSION_START가 스스로 AUTO로 바꾸는데 AUTO를 요구했다.
  - 잔여: 다른 도구가 두 프레임 사이에 커서를 옮기거나 새 임무를 올리면 막지 못한다. 마지막 판정 뒤에 RC나 failsafe가 기체를 AUTO로 바꾸면 항목 프레임이 날고 있는 임무를 첫 항목부터 다시 시작한다. 운용자가 고른 위치와 같고, 둘째 프레임 앞 판정이 그 모드를 보면 `vehicle_in_mission_mode { stage: start }`로 알린다. 마지막 판정 뒤 항목 프레임이 닿기 전에 failsafe가 DO_LAND_START나 복귀 경로 순서(AUTO_RTL)에 들어가면 항목 프레임이 착륙 순서를 지우고 임무를 첫 항목부터 다시 시작한다. failsafe 착륙은 버려지고, 둘째 프레임 앞 판정은 AUTO로 보고 알린다. 경합에서 운용자 시작이 failsafe를 이기는 것으로, 아래 failsafe RTL 경우와 같은 부류다. 둘째 프레임이 막히면 기체는 멈춘 모드에서 커서만 첫 항목에 있고, 뒤의 continue는 첫 항목에서 이어 간다. 두 프레임 사이에 임무 모드가 아닌 모드(failsafe RTL 따위)로 바뀌면 시작 프레임이 AUTO로 바꾼다. 한 프레임 시작과 같은 일이고 창이 왕복 한 번 넓어졌다.
  - 시험: `crates/ops-vehicle/tests/mission_start.rs` 전부, `mission_start_lane.rs`의 `a19_a_start_between_frames_holds_no_waiting_place`, `appendix_a.rs`의 `a11_ardupilot_refuses_a_start_past_the_first_item`, `a11_mission_start_refused_in_the_mission_mode`, `a11_mission_start_needs_a_fresh_mode`, `a11_mission_start_preview_follows_the_mode`, `availability.rs`의 `availability_equals_validate`, `command_http.rs`의 `a11_two_frame_start_answers_once`, `a11_stage_only_when_the_item_frame_may_have_gone_out`, `mission_safety.rs`의 `a11_start_verifies_once_before_its_first_frame`, `appendix_a/sequencers.rs`의 `a22_a_hold_between_start_frames_stops_the_start`, `src/command/issue_tests.rs`의 `a11_ardupilot_start_frame_never_carries_an_item`, `src/command/lane_tests.rs`의 `a17_undecided_lasts_until_the_last_frame`, `a17_a_repeat_is_the_same_first_frame`, `simi-mavlink/src/modes.rs`의 `every_mission_mode_is_a_row`. SITL은 `parity/e2e/scenarios/mission_start_first_item.py`다.
  - 결정 전 규칙: 모든 펌웨어에 MISSION_START(first_item) 한 프레임을 보냈다. 모드는 보지 않았다.
  - PR: #125
- **결정(2026-12-23, #126)**: PX4 mission_start는 시동을 걸지 않는다. PX4 v1.18은 MISSION_START를 받으면 MISSION으로 바꾸고 시동도 건다(`Commander.cpp:1273-1301`, 시동 `:1284-1285`). 그래서 GCS는 PX4에 MISSION_START를 보내지 않는다. PX4 시작은 두 단계다. MISSION_SET_CURRENT 메시지로 커서를 `first_item`에 두고, 신선한 MISSION_CURRENT가 그 번호를 보이기를 3 s까지 기다린 뒤, 차례를 다시 쥐고 #125의 재판정을 지나 DO_SET_MODE(MISSION)을 보낸다. 이 프레임은 시동하지 않는다. PX4를 시동하는 GCS 프레임은 COMPONENT_ARM_DISARM 하나다.
  - armed 규칙. PX4 시작(운용자, G4-12 재개)은 마지막 판정에서 MAVLink가 이끄는 armed=true가 신선할 때만 나간다. 신선한 armed=false는 409 `disarmed`, stale은 `observation_stale { field: armed }`, 본 적 없음은 `observation_unknown { field: armed }`다. 동반 컴퓨터가 텔레메트리를 이끌면 armed 값과 상관없이 `observation_unknown { field: armed }`다. 판정 순서는 펌웨어별 armed 판정 다음 임무 모드 판정이다. 재개가 건너뛰는 것은 마지막 임무 모드 거부 하나다. armed로 거부된 시작은 프레임도 메시지도 보내지 않고, C-8 읽기를 하지 않고, 패드 순서를 바꾸지 않는다. ArduPilot의 판정과 프레임은 바뀌지 않는다.
  - 클라이언트는 `arm`의 200을 받은 뒤 mission_start를 보낸다. ACK를 기다리는 `arm` 위에 온 시작은 arm의 사본을 멈추고 관측대로 거부된다. C-8 대조 중인 임무 모드의 `arm`은 뒤 시작에 `overtaken`으로 진다.
  - 오류. 커서 메시지가 큐에 들어갔을 수 있으면 `stage`를 싣는다. transfer가 메시지 전에 거부하면 `stage`가 없다. 미션 슬롯을 다른 transfer가 쥐었으면 503 `vehicle_busy`다. MISSION_CURRENT가 3 s 안에 번호를 보이지 않으면 504 `ack_timeout { stage: set_current }`다. 커서 확인 뒤 armed가 stale이 되거나 disarm하면 `observation_stale`이나 `disarmed`에 `stage: start`다. 시작 프레임의 ACK를 잃으면 HEARTBEAT가 MISSION을 보여도 504 `ack_timeout { stage: start }`다.
  - PX4 RTL도 임무 모드다. SITL 관문 G3에서 `RTL_TYPE` 1인 PX4가 RTL 중일 때 MISSION_SET_CURRENT를 받으면 모드는 RTL로 남지만 RTL이 커서를 따라 임무 항목을 다시 날았다. 그래서 PX4 RTL의 mission_start도 `vehicle_in_mission_mode`다.
  - 잔여. 마지막 판정 뒤 시작 프레임이 닿기 전에 기체가 disarm하면(RC, 자동) ACK는 깨끗하고 기체는 disarmed로 MISSION에 남는다. 그 뒤 어떤 arm이든 임무로 이륙한다. RC arm도 그렇다. 다음 HEARTBEAT가 disarmed와 MISSION을 보인다. 창은 마지막 판정 때 armed 관측의 나이(3 s 미만)에 전달 시간을 더한 것이다. 두 단계 사이에 지상의 armed PX4가 새 임무를 받으면 DO_SET_MODE가 PX4가 쥔 커서에서 새 임무를 난다(#125 ArduPilot 두 프레임과 같은 창).
  - PRFLT 경합. arm에서 시작 프레임까지 C-8 대조(많아야 13 s)와 커서 확인(많아야 3 s)이 `COM_SPOOLUP_TIME + COM_DISARM_PRFLT`를 넘으면 PX4가 지상에서 스스로 disarm한다. 그러면 시작은 `disarmed`로 거부되거나 위 잔여로 끝나고, 다시 시동하지 않는다. SITL(CI, PX4 v1.18.0, 2026-12-23)에서 `COM_DISARM_PRFLT`는 10.0 s였고, 운용자 arm 뒤 시작은 첫 시도에 200이었으며 자동 disarm은 없었다(`test_px4_mission_start_needs_seen_armed`).
  - 위협 모형 밖. GCS가 보내지 않는 시동 길이다. PX4 arm-on-boot 파라미터와 전원 재투입, ArduCopter 임무 항목 DO_AUX_FUNCTION(ARMDISARM)과 `AUTO_OPTIONS` 비트 0, 온보드 Lua, RC 스위치.
  - 이유. PX4 v1.18은 DO_SET_MISSION_CURRENT(224)를 UNSUPPORTED로 거절하므로 커서는 G4-12 재개가 쓰는 메시지 길로 옮긴다. DO_SET_MODE는 모드만 다룬다(`Commander.cpp:930`). SITL 관문(PX4 v1.18.0, 2026-12-23)에서 MISSION_SET_CURRENT(2) 뒤 DO_SET_MODE(MISSION)은 항목 2부터 날았고, disarmed PX4에 DO_SET_MODE(MISSION)은 ACCEPTED였고 10 s 동안 시동하지 않았다. pymavlink의 MISSION_START는 disarmed PX4를 시동했다("Armed by mission start").
  - Rust: `crates/ops-vehicle/src/command/validate.rs`의 `armed_now`, `crates/ops-vehicle/src/command/issue.rs`의 `frames`, `encode`, `Item`, `Commander::set_current`, `current_refused`, `crates/simi-mavlink/src/modes.rs`의 PX4 `mission`.
  - 시험: `appendix_a.rs`의 `a11_px4_mission_start_needs_fresh_armed`, `a11_px4_mission_start_freshness_boundary`, `a11_px4_hour_old_snapshot_refuses_mission_start`, `a11_px4_preview_matches_issue`, `a11_px4_companion_armed_never_starts`, `a11_px4_armed_is_judged_before_the_mission_mode`, `issue.rs`의 `a11_px4_mission_start_right_after_arm_ack`, `a11_px4_start_over_an_unanswered_arm`, `mission_safety.rs`의 `a11_px4_stale_mission_start_never_verifies`, `a11_px4_armed_stale_after_verify_refuses`, `a11_px4_start_overtakes_an_arm_in_its_check`, `appendix_a/sequencers.rs`의 `a11_px4_refused_start_keeps_pad_order`, `mission_start.rs`의 `a11_px4_start_sets_the_item_then_the_mission_mode`, `a11_a_px4_item_refused_before_the_vehicle_never_starts`, `a11_an_unshown_px4_item_never_starts`, `a19_a_newer_px4_start_between_steps_wins`, `a17_a_px4_start_while_the_slot_is_held_is_busy`, `a19_a_px4_start_stops_every_earlier_copy`, `mission_start_px4_repeat.rs`의 `a17_the_same_px4_start_between_steps_is_a_repeat`, `src/command/issue_tests.rs`의 `a11_px4_start_frame_is_the_continue_frame`, `a11_a_resume_skips_only_the_mission_mode_refusal`, `resume.rs`의 `a11_a_resume_start_with_stale_armed_stops`. SITL은 `parity/e2e/scenarios/px4_mission_start_arm.py`다.
  - 결정 전 규칙: PX4에도 MISSION_START(first_item) 한 프레임을 보냈다. armed가 stale이거나 모를 때도 보냈다.
  - PR: #126
- **결정(2026-12-30, #136)**: ArduCopter 재개는 멈춘 항목에서 이어 가거나 실패로 답한다. 두 겹이다.
  - 막는 겹. 안전 설정 전제 표에 `MIS_RESTART`가 있고 0만 받는다(C-8). 1이면 preview와 업로드가 409 `safety_param_unsupported`, 없으면 409 `safety_param_missing { field: mission_restart }`다. 업로드 뒤 바뀌면 임무에 들어가는 명령이 409 `safety_unverified { cause: differs, name: MIS_RESTART }`로 나가지 않는다.
  - 알아채는 겹. ArduPilot `continue`와 임무 모드로 가는 `set_mode`는 신선한 armed=false가 보이지 않으면 항목을 본다. 기대 항목은 프레임을 넣는 차례 안 스냅숏의 신선하고 신뢰하는 MISSION_CURRENT `seq`다. 링크 답(또는 텔레메트리 확인, A-19) 뒤 차례 밖에서 3 s까지 기다린다. 송신 뒤 처음 온 ACTIVE 보고가 기대 항목 이상이면 200이다. 그보다 앞이면 504 `mission_restarted { expected_item, item }`다. ACTIVE 보고가 없거나, 송신 때 기대 항목을 몰랐으면 504 `mission_item_unconfirmed { expected_item }`다(모르면 `null`). 다른 link epoch나 신뢰하지 않는 신원의 보고는 판정에 쓰지 않는다. 두 504 모두 기체가 명령을 받았다는 뜻이다.
  - 아무것도 송신 전에 막지 않는다. 미리보기는 그대로 `allowed: true`다(A-26, OPS-07). PX4 재개와 시동 끔 재개는 항목을 보지 않는다.
  - 패드 순서(A-22)는 두 504를 성공과 같은 장부로 적는다. `Depart` 기체는 순서에 남아 임무 끝에서 잡히고, `Land` 기체는 놓인다. 다시 보내지 않는다.
  - 이유. `MIS_RESTART`=0이어도 ArduCopter `resume()`은 끝난 임무, 커서 없음, 저장소 읽기 실패에서 `start()`로 가고, `DO_SET_RESUME_REPEAT_DIST`는 지난 경유점으로 되감는다(4.5.7 `AP_Mission.cpp:126-170`). 그래서 전제 행만으로는 재개 위치가 보장되지 않는다.
  - 잔여. 되감기는 운용자가 넣은 임무 동작인데 `mission_restarted`로 보인다. MAVLink 1 경로와 `mission_state`를 채우지 않는 기체에서는 시동 중 재개가 늘 `mission_item_unconfirmed`다.
  - Rust: `crates/ops-mission/src/safety/table.rs`의 `MIS_RESTART` 행, `crates/ops-vehicle/src/command/issue.rs`의 `ItemCheck`, `MissionItemFault`, `crates/ops-vehicle/src/sequencer/pad_order.rs`의 `answered`.
  - 시험: `crates/ops-mission/tests/safety_mis_restart.rs`, `crates/ops-vehicle/tests/resume_item.rs`, `resume_item_routine.rs`. SITL은 `parity/e2e/scenarios/mission_start_first_item.py`의 `test_continue_with_mis_restart_1_is_refused`, `test_start_with_mis_restart_1_is_refused`, `test_continue_resumes_at_the_paused_item`, `test_continue_after_complete_is_mission_restarted`다.
  - PR: #136

### A-12 좌표 명령은 COMMAND_INT

- 규칙: goto, land_here, change_altitude(DO_REPOSITION)와 point_gimbal_at(DO_SET_ROI_LOCATION, `GLOBAL_RELATIVE_ALT_INT`)은 COMMAND_INT로 보낸다. x=round(위도×1e7), y=round(경도×1e7)다. 버림이 아니라 반올림이다. 펜스 클램프 뒤 다시 인코딩할 때도 반올림한다. DO_REPOSITION 매개변수는 `(-1, CHANGE_MODE 플래그, 0, NaN)`이다.
- 이유: COMMAND_LONG의 float32 param5·6은 위도 37°에서 약 0.5 m를 잃는다(`ab4512cae4`, 2026-08-21). 버림은 왕복마다 1e-7 한 칸씩 밀려서 `8a076cb955`(2026-08-27)가 반올림으로 바꿨다.
- 출처: `dispatch.py:308-368`, `:521-535`, `:1105`.
- 옛 시험: `test_commands.py`의 `test_goto_sends_command_int_not_command_long`, `test_goto_keeps_full_coordinate_precision`, `test_change_altitude_carries_observed_position_and_new_altitude`.
- Rust: `crates/ops-vehicle/src/command/issue.rs`의 `encode`. goto와 change_altitude는 `CommandInt::reposition`, point_gimbal_at은 `CommandInt::roi_location`이다. 1e7 반올림은 `GlobalPoint::from_degrees`(`crates/simi-mavlink/src/encode.rs`)가 한 번만 한다. 클램프한 goto는 클램프한 점을 인코딩한다. 링크 관리자는 `MavCommand`(`Long` 또는 `Int`)를 그대로 보내고 ACK 상관 키에 `Wire`(command, frame, param 일곱 개의 비트)를 쓴다.
- 시험: `a12_coordinate_commands_use_command_int_1e7`
- PR: G2-15

### A-13 추적·ROI는 보고된 추적 컴포넌트로만

- 규칙
  - point_gimbal_at, point_gimbal_clear, stop_tracking은 인코딩·`_validate`·패드 순서를 건너뛰고 추적 경로로 간다. land_here 대기 취소(A-5)는 적용된다.
  - 대상 컴포넌트는 늘 기체가 보고한 추적 컴포넌트(`capability.tracking_component.compid`)다. `params.component`는 읽지 않는다.
  - 능력 보고가 없거나, 막는 사유가 있거나, 추적 컴포넌트가 없으면 `target_intel_unavailable`이다.
  - 자동 지향 중에 운용자 `gimbal` 명령이 오면 요청을 "overridden"으로 표시하고, `stop_tracking(source=operator_override)`을 ACK를 기다리지 않고 보낸 뒤 운용자 조준을 이어 간다. 자동 지향 중이란 이 GCS의 지향 요청이 살아 있거나 짐벌 primary가 추적 컴포넌트인 것이다. stop이 실패해도 운용자 조준은 막지 않는다.
- 이유: ROI를 오토파일럿에 보내면 ArduCopter나 PX4 navigator가 기수를 돌린다. "기체는 움직이지 않는다"는 약속이 깨진다(`dispatch.py:179-180` 주석, 옛 `docs/core/contracts.md:123`). `ad07b54e9a`(2026-10-02).
- 출처: `dispatch.py:181`(`_TRACKING_VERBS`), `:186`, `:890-891`, `:937-938`, `:1003-1070`.
- 옛 시험: `tests/commands/test_gimbal_geo_pointing.py`의 `test_pointing_goes_to_the_tracking_component_with_dem_relative_altitude`, `test_manual_aim_stops_the_pointing_this_gcs_started_first`, `test_manual_aim_does_not_send_a_stop_when_nothing_is_pointing`, `test_a_failed_stop_does_not_hold_back_the_operator`.
- Rust: 대상은 `crates/ops-vehicle/src/command/gimbal.rs`의 `tracking_component`다. 스냅샷 `target_intel`(`ops_api::TargetIntel`)의 추적 컴포넌트가 같은 sysid일 때만 쓴다. 없으면 `no_tracking_component`, 능력 보고가 지향을 막으면 point_gimbal_at만 `pointing_unavailable`이다(둘 다 옛 `target_intel_unavailable` 상황). 덮기는 `gimbal::take_back`이다. 이 서버의 지향(`GimbalPointing::Active`)이 살아 있으면 `Overridden`으로 바꾸고 stop을 링크 관리자 대기열에 먼저 넣은 뒤 답을 기다리지 않는다. 짐벌 primary가 추적 컴포넌트인 경우는 `GIMBAL_MANAGER_STATUS`를 아직 읽지 않아 보지 못한다(후속).
- 시험: `a13_tracking_only_reported_component`, `a13_operator_gimbal_overrides_tracking`
- PR: G2-15
- 참고: `params.component`로 추적 verb를 돌릴 수 없다는 옛 시험은 없다. `a13_tracking_only_reported_component`가 처음 고정한다.

### A-14 짐벌은 각도만

- 규칙: `gimbal`은 `DO_GIMBAL_MANAGER_PITCHYAW(pitch, yaw, NaN, NaN, flags, 0, 0)`이다. pitch ±90°, yaw ±180°를 벗어나면 `invalid_param`이다. flags는 ROLL_LOCK, PITCH_LOCK, YAW_IN_VEHICLE_FRAME이다. 대상은 `params.component`, 없으면 알린 짐벌 매니저, 그것도 없으면 100이다. 먼저 `DO_GIMBAL_MANAGER_CONFIGURE`로 primary를 잡는다. 이미 primary거나 매니저를 모르면 생략한다. 비행 상태 검사는 없다.
- 이유: rate 명령은 정지 명령이 따라와야 끝난다. 무선 링크가 끊기면 짐벌이 계속 돈다. `c708424540`(2026-09-08).
- 출처: `dispatch.py:83-91`(`_target_component`), `:163-169`, `:460-493`, `:1072-1094`(`_claim_gimbal`).
- 옛 시험: `test_commands.py`의 `test_gimbal_sends_angles_and_leaves_the_rates_empty`, `test_gimbal_rejects_angles_that_have_no_meaning`, `test_gimbal_works_on_the_ground`.
- Rust: `CommandLong::gimbal_pitch_yaw`(`crates/simi-mavlink/src/encode.rs`), 대상은 `crates/ops-vehicle/src/command/gimbal.rs`의 `angles_target`(알린 짐벌 매니저, 없으면 100)이다. 범위는 `GimbalPitch`, `GimbalYaw`가 만들 때 막는다. 클라이언트가 대상 컴포넌트를 고르는 칸은 없다. `DO_GIMBAL_MANAGER_CONFIGURE`로 primary 잡기는 매니저 상태를 읽은 뒤의 일이라 후속이다.
- 시험: `a14_gimbal_angles_only_rates_nan`
- PR: G2-15

### A-15 sysid 신원 충돌

- 규칙
  - 같은 sysid에 대해 AUTOPILOT_VERSION의 보드 지문이 이미 본 것과 다르면 충돌이다. 지문은 uid가 0이 아니면 `uid:<uid>`, 아니면 `uid2:<hex>`다. 둘 다 0이거나 없으면 판정하지 않는다. AUTOPILOT_VERSION은 (링크, sysid)마다 30 s마다 다시 요청한다.
  - 충돌 중에는 그 sysid로의 요청을 `vehicle_identity_conflict`로 거부한다. 요청은 COMMAND_LONG·INT, 파라미터 읽기·쓰기·전체 받기, 임무 올리기·받기·지우기, set_current다.
  - 요청 검사 순서는 `unknown_vehicle`, `link_down`, `vehicle_identity_conflict`, `link_signing_pending`이다.
  - 그 sysid의 경로가 링크에서 만료되거나(침묵 5 s), 링크가 다시 연결되거나, 링크를 지우면 충돌을 잊고 해제 사건을 낸다.
- 이유: sysid가 겹치면 RTL이 엉뚱한 기체로 갈 수 있다(`pymavlink_comms.py:132` 주석). `36996d5231`(2026-08-28). 처음에는 하트비트 송신 주소로도 판정했지만 pymavlink `udp_server`가 주소를 채우지 않아 `527c5762f9`가 뺐다. PX4 SITL의 uid는 상수라 PX4 충돌은 실기체로만 시험할 수 있다(`0fe40ec6c7`).
- 출처: `backend/comms/adapters/pymavlink/pymavlink_comms.py:125-143`(`_resolve_ready_vehicle_route`). 같은 폴더 `pymavlink_vehicle_identity.py:20-67`, `pymavlink_message_router.py:28`, `:75`, `:81-89`, `pymavlink_link.py:166-167`, `:344-345`, `:381-382`.
- 옛 시험: `tests/comms/test_comms_adapter.py`의 `test_신원이_흔들리는_기체에는_아무것도_안_보낸다`, `test_보드_지문이_다르면_링크가_달라도_충돌이다`, `test_uid가_0이면_uid2로_내려가고_둘_다_비면_판정하지_않는다`, `test_충돌하던_기체_하나가_조용해지면_남은_한_대는_다시_명령을_받는다`. `tests/e2e/test_sysid_collision.py::test_same_sysid_is_blocked_then_released`.
- Rust: `IdentityState::Conflict`(`crates/ops-api/src/vehicle.rs:56`), `LinkUnavailable::IdentityConflict`(`crates/ops-api/src/link.rs:226`). `ArmedGuard`는 `IdentityState::observations_trusted`가 거짓인 기체(충돌, `routable`이 빈 제한)를 모름으로 막는다(`crates/ops-api/src/guard.rs:231`). 송신 거부는 G2-08(`crates/ops-link`), 명령 검증의 거부는 G2-14(`crates/ops-vehicle/src/command/validate.rs`의 `verdict` 머리)다.
- 시험: `a15_identity_conflict_blocks_all_sends`
- PR: G2-08
- **결정(2026-12-08)**: 신원 충돌 중에는 그 sysid를 대상으로 하는 모든 프레임을 막는다. 운용자 명령, 파라미터·임무 요청, 링크 태스크의 주기 요청(REQUEST_DATA_STREAM, SET_MESSAGE_INTERVAL, AUTOPILOT_VERSION을 묻는 REQUEST_MESSAGE), 진행 중 트랜잭션의 재전송까지다. 진행 중 트랜잭션과 대기 중 명령은 `identity_conflict`로 실패한다. 대상이 없는 broadcast GCS HEARTBEAT는 계속 나간다. 계획 메모의 "신원 충돌 sysid에 대한 자기 링크 명령 mute"도 이것으로 닫는다. AUTOPILOT_VERSION 재요청도 막히므로 해제는 경로 만료, 재연결, 링크 제거로만 온다(위 규칙).
  - 결정 전 구조 문서와 시험 이름: "모든 전송 거부".
  - 옛 동작: 요청 경로만 막는다. 1 Hz GCS HEARTBEAT, 30 s 주기 요청, 이미 시작한 임무·파라미터 트랜잭션의 재전송은 계속 나간다.
  - 비컨의 호스트 충돌(`backend/comms/vehicle_beacon_listener.py:300-320`)은 경고와 준비 상태만 남기고 송신을 막지 않는다. 이 결정은 비컨 충돌에 닿지 않는다.
- **결정(2026-12-08, 재검토 반영)**: 위 결정을 고친다. 같은 sysid를 쓰는 가짜 보드 하나가 비행 중인 기체의 RTL을 끝없이 막을 수 있었기 때문이다.
  - 충돌 중에도 비상 명령(A-26의 set_mode, rtl, land, change_speed와 이를 쓰는 pause, continue)은 막지 않는다. 비상 명령은 그 sysid의 후보 링크 모두로 나간다. 어느 보드가 받았는지 모르므로 ACK는 `SendError::AckAmbiguous`로 끝난다. 그 밖의 프레임은 위 결정대로 막는다.
  - (2026-12-30, #130) 충돌 중 rtl과 land는 링크별 autopilot HEARTBEAT로 확인한다(A-19 결정(2026-12-30, #119 #130)). 링크 관리자는 충돌 중 두 보드 가운데 하나만 들린 링크와 그 보드를 `VehicleLink.sole_boards`로 내보낸다(`crates/ops-link/src/identity.rs`의 `sole_boards`). 송신 때 신선한 링크가 모두 이 목록에 들고 그 링크들에 두 보드가 다 매여 있어야 확인을 시작한다. 그 링크 모두가 창 안에서 요청한 모드 범주를 두 번 잇달아 보이면 200 `confirmed_by: telemetry`다. 그래서 200은 두 보드 모두 돌아온다는 뜻이다(조정자 결정 Q1). 충돌 중에는 창이 끝나도 조용한 링크를 빼지 않는다. 매임이나 신원이 기다리는 동안 바뀌면 확인하지 않는다. 그 밖에는 504 `ack_ambiguous`다. change_speed는 확인하지 않는다. 두 보드가 다 들리는 링크 하나만 있는 충돌(두 기체가 한 라디오망)도 504다. 앞 결정(2026-12-11, #129)은 충돌 중에는 확인하지 않는다였다. 기체 상태가 모든 링크의 보고를 합친 하나라서 어느 보드의 보고인지 몰랐기 때문이다. 충돌 중에도 합친 상태에는 어느 링크의 보고도 닿지 않는다(위 규칙 그대로). 시험은 `crates/ops-vehicle/tests/confirm_links.rs`의 `a15_*`, `crates/ops-link/tests/sole_boards.rs`, `crates/ops-vehicle/tests/issue.rs`의 `a15_a_conflict_at_the_send_confirms_nothing`, SITL `parity/e2e/scenarios/sysid_collision.py` S6이다.
    - 남는 한계: 충돌 중에는 둘째 잇단 보고가 창 안에 닿아야 한다. 마지막 사본(2 s)이 닿은 뒤 HEARTBEAT 하나를 잃으면 둘째 보고가 창 밖(약 5.3 s)이라 504 `ack_ambiguous`다. 정상 경로의 "HEARTBEAT 하나를 잃어도 창 안"은 충돌 중에는 없다.
    - 남는 위험: 두 보드가 섞인 링크에서 다른 보드의 AUTOPILOT_VERSION 답을 모두 잃으면 그 링크가 한 보드에 매인 채 남는다. 충돌 중 10 s마다 다시 묻고, 두 번 잇달아 규칙이 막는다. 다른 보드의 HEARTBEAT까지 하나 잃어야 거짓 200이 된다.
  - 충돌 중에는 AUTOPILOT_VERSION을 10 s마다 후보 링크 모두에 다시 묻는다. 충돌 차단을 넘는 주기 요청은 이것 하나다.
  - 한 보드가 30 s 동안 답했고 다른 보드가 그동안 답하지 않았으면 답하지 않은 보드를 잊고 충돌을 푼다. 두 보드가 다 답하거나 다 조용하면 충돌은 이어진다. 위 규칙의 경로 만료, 재연결, 링크 제거도 그대로 충돌을 푼다.
  - (2026-12-08, 마지막 검토 반영) 30 s는 보드의 마지막 답과 충돌 시작 중 늦은 쪽부터 잰다. 첫 보드가 답한 지 30 s가 지나 충돌이 시작되어도 두 보드 모두 탐침에 답할 시간을 온전히 받는다.
  - (2026-12-08, 마지막 검토 반영, 넷째 검토에서 아래 허용 목록으로 바꿨다) 한 보드를 남기고 다른 보드를 버리면(답하지 않음, 관리자 믿음, 서명 증거) 버린 보드만 들린 링크는 경로로 고르지 않는다. 그 링크가 남긴 보드를 보고하거나 그 sysid를 더 듣지 않으면 다시 고른다. 남긴 보드가 들리는 링크가 없으면 `no_route`다. 시험은 `crates/ops-link/tests/final_review.rs`의 `an_acknowledged_board_is_commanded_only_where_it_was_heard`, `a_board_dropped_for_silence_is_never_commanded_on_its_link`, `the_dropped_board_never_gets_a_command_once_the_kept_one_goes_quiet`, `a_late_conflict_gives_both_boards_a_full_window`다.
  - 관리자 동작 `acknowledge_identity(sysid, board)`(`LinkAdmin` trait, 관리자 HTTP 경로만 부른다)는 보드 하나를 믿고 충돌을 푼다. 그 뒤 다른 보드의 답은 충돌을 만들지 않는다. 그 sysid가 모든 링크에서 조용해져도 믿음은 남는다(아래 다섯째 검토 결정). 지금 그 sysid를 듣는 링크가 말한 적 없는 보드는 `LinkAdminError::UnknownBoard`로 거부한다.
- **결정(2026-12-08, 넷째 검토 반영)**: 위 "버린 보드만 들린 링크는 고르지 않는다"를 허용 목록으로 바꾼다. 버린 링크를 적어 두고 그 링크가 조용해지면 풀던 방식에는 두 구멍이 있었다. 링크가 7 s 끊겼다 돌아오면 버린 보드에게 ARM이 갔다. 남긴 보드가 사라지면 RTL까지 `no_route`였고, 관리자가 남은 보드를 믿어도 풀리지 않았다.
  - 신원 상태는 sysid마다 셋 중 하나다. 열림(버리거나 고른 보드가 없다), 충돌(두 보드가 답한다), 제한(보드 하나를 남겼다)이다. 상태가 바뀌는 길은 `crates/ops-link/src/identity.rs`의 표 하나에 적는다.
  - 보드 하나를 남기는 길은 넷이다. 답하지 않은 보드를 버린다. 한 보드가 들리던 링크가 모두 조용해진다. 서명 증거가 서명 없는 보드를 버린다. 관리자가 믿는다. 그러면 상태는 `IdentityState::Restricted { kept, routable }`이다.
  - 제한 상태에서 일반 명령과 파라미터·임무 요청은 마지막 AUTOPILOT_VERSION이 남긴 보드를 말한 링크로만 나간다. 그 링크 목록이 `routable`이다.
  - 링크가 그 sysid를 더 듣지 않으면 그 링크가 말한 보드를 잊는다. 조용했다 돌아온 링크와 처음 듣는 링크는 남긴 보드를 말할 때까지 경로가 아니다. 링크 태스크는 처음 들은 sysid에 AUTOPILOT_VERSION을 바로 묻는다.
  - `routable`이 비어 있으면 일반 요청은 `vehicle_identity_restricted`(`LinkUnavailable::IdentityRestricted`)로 거부한다. `LinkStatus.restricted`는 링크마다 일반 명령을 싣지 않는 sysid를 보여 준다.
  - 비상 명령(A-26)은 충돌 중이거나 후보 링크 하나라도 `routable`에 없으면 후보 링크 모두로 나간다. 첫 ACK가 `routable` 링크에서 오면 보통대로 끝내고, 다른 링크에서 오면 `SendError::AckAmbiguous`로 끝낸다. 그래서 그 sysid가 어느 링크에서든 들리는 동안 비상 명령은 `no_route`가 되지 않는다. 서명 대기(A-16)는 그대로다.
  - 남긴 보드는 관리자가 믿음을 옮길 때까지 남는다. 그 sysid가 모든 링크에서 조용해져도 남는다. 남긴 보드가 들리는 동안 다른 보드가 답하면 다시 충돌이다. 남긴 보드가 더 들리지 않으면 다른 보드가 답해도 충돌로 가지 않는다. 버린 보드가 저절로 명령을 받는 일은 없다. 관리자가 믿은 보드는 다른 보드의 답으로 충돌하지 않는다.
- **결정(2026-12-08, 다섯째 검토 반영)**: 모든 링크가 5 s 넘게 조용했다 돌아오면 남긴 보드 기록이 지워져, 답하지 않는 버린 보드가 열림 상태에서 ARM을 받고 `Ok`까지 나왔다. 그래서 남긴 보드 기록은 침묵으로 지우지 않는다. 보드를 실제로 바꾼 경우는 관리자가 `acknowledge_identity`로 믿음을 옮긴다. 기록은 sysid당 하나라 메모리는 유한하다.
  - 링크마다 마지막으로 말한 보드는 믿음과 상관없이 기억한다. 그래서 관리자는 지금 남은 보드로 믿음을 옮길 수 있다.
  - 링크가 `routable`에서 빠지면 그 (sysid, 링크)에 묶인 파라미터 읽기·쓰기·전체 받기는 `identity_restricted`로 실패한다. 임무 트랜잭션은 `MissionTransaction::ended()`로 끝을 알린다. 충돌이 시작될 때도 같다.
  - 시험은 `crates/ops-link/tests/fourth_review.rs`의 `emergency_control_survives_when_only_the_dropped_board_is_heard`, `an_admin_moves_trust_to_the_board_that_is_left`, `a_link_back_from_silence_carries_nothing_until_it_names_the_kept_board`, `a_trusted_board_keeps_a_link_back_from_silence_unroutable`, `an_emergency_ack_from_an_unconfirmed_link_is_never_clean`, `the_route_is_the_best_link_naming_the_kept_board`, `exchanges_pinned_to_a_link_that_stops_naming_the_kept_board_fail`다.
  - 충돌이 시작될 때 기다리던 파라미터 읽기·쓰기·전체 받기는 `identity_conflict`로 실패한다.
  - 발견 링크(A-25)의 프레임은 신원 증거가 아니다. 서명 경로가 있는 sysid는 서명 프레임만 증거로 쓴다.
  - 시험은 `a15_identity_conflict_blocks_all_sends`와 `crates/ops-link/tests/rereview.rs`의 `a_spoofed_board_stops_counting_once_only_the_real_one_answers`, `the_conflict_lasts_while_both_boards_answer_or_neither_does`, `only_emergency_commands_pass_a_conflict`, `an_acknowledged_board_is_trusted_until_the_sysid_is_silent_everywhere`, `params_pending_when_a_conflict_starts_fail`, `discovered_frames_are_never_identity_evidence`다.
- **결정(2026-12-08, G2-14 명령 검증)**: 신원을 믿을 수 없는 동안(충돌, `routable`이 빈 제한) 명령 검증은 rtl, land, change_speed만 통과시킨다. 나머지 verb는 `IdentityUnverified`로 거부한다. 위 재검토 결정의 비상 명령 목록에서 set_mode, pause, continue를 뺀다.
  - 이유. 모드 번호는 펌웨어마다 다르다. 충돌 중에는 어느 보드의 펌웨어인지 모르므로 모드 번호를 만들면 다른 보드에서 다른 모드로 바뀔 수 있다(A-7 이유). rtl, land, change_speed는 펌웨어와 상관없는 명령 번호라 그대로 보낸다.
  - 링크 관리자는 set_mode를 여전히 비상 명령으로 본다. 검증이 먼저 거부하므로 운용자 명령으로는 나가지 않는다.
  - 비행 중 disarm도 거부한다. 다른 보드가 보고한 고도로는 기체가 땅에 있는지 알 수 없다.
  - 가능 여부 미리보기도 같은 판정을 보여 준다. 시험은 `crates/ops-vehicle/tests/availability.rs`의 `untrusted_identity_allows_only_emergency_verbs`와 `crates/ops-vehicle/tests/appendix_a.rs`의 `untrusted_identity_refuses_all_but_emergency_verbs`다.
- **결정(2026-12-09, G4-18 멀티로터만)**: 명령 검증의 비상 verb는 land, rtl, change_speed 셋이다. 신원을 믿을 수 없는 동안에도 이 셋은 통과한다(위 G2-14 결정). 기체 종류 판정(A-7 2026-12-09 결정)은 이 셋에 disarm을 더한 넷을 `Unsupported`와 `Unresolved`인 기체에도 통과시킨다. disarm은 신원 판정에서는 비상 verb가 아니다. 충돌 중에는 다른 보드가 보고한 착지를 믿을 수 없어서다.

### A-16 서명 링크는 FC 시각을 알기 전 거부

- 규칙
  - 서명 링크에서 다음이 모두 참인 동안(`listening`) 요청을 `link_signing_pending`(409)으로 거부한다. FC 프레임을 하나도 검증하지 못했다. 서명 없는 FC 프레임도 보지 못했다. 연결을 연 뒤 5.0 s가 지나지 않았다.
  - comp 1의 서명 프레임이 검증되거나(`verified`) comp 1의 서명 없는 프레임을 보면(`fc_unsigned`) 바로 푼다.
  - 5.0 s 동안 둘 다 없으면 `unverified`로 넘어가 요청을 다시 받고, 같은 이름의 경보를 올린다.
  - 재연결 때 5 s 창은 FC를 한 번도 검증하지 못한 링크에만 다시 열린다.
  - HEARTBEAT와 스트림 요청은 창 안에서도 서명해서 보낸다.
- 이유: GCS가 FC 타임스탬프를 모르면 FC가 명령을 조용히 버린다(`pymavlink_comms.py:137` 주석). 비행 중 GCS를 재시작하면 벽시계 타임스탬프가 FC에서 `replay_rejected`로 버려진다. `7b31347be9`(2026-09-28).
- 출처: `pymavlink_comms.py:137-142`. `pymavlink_link_signing.py:29`(`LINK_SIGNING_PENDING_S = 5.0`), `:141-145`, `:183-186`, `:244-245`, `:271-291`. `pymavlink_link.py:227-232`. 경보 `backend/fleet/mavlink_signing_stage.py:164-165`, 상태 `backend/api/errors.py:40`.
- 옛 시험: `tests/comms/test_pymavlink_link_signing.py`의 `test_FC를_검증하기_전_5초는_명령을_막고_그_뒤에는_푼다`, `test_FC가_무서명이면_기다리지_않는다`, `test_비행_중_GCS_재기동은_FC를_들은_뒤에야_명령이_통한다`.
- Rust: `LinkUnavailable::SigningPending`(`crates/ops-api/src/link.rs:296`), `VehicleSigning`(`link.rs:133`). 판정은 G2-08이 만들었고 G5-13이 기체별로 바꿨다. 키는 링크가 아니라 기체에 속한다. 대기는 링크가 듣는 서명 기체마다 따로 센다.
- **결정(2026-12-09, G5-13 기체별 서명)**: 서명 키는 기체마다 하나다. 모든 링크가 같은 서명 표로 sysid별로 검증한다. 다른 기체의 키로 서명한 프레임은 bad_signature다.
  - 대기 키는 그 기체의 FC(comp 0, 1)가 그 키로 서명한 프레임이 검증되면 바로 현재 키가 된다. 다른 기체를 기다리지 않는다.
  - 동반 컴퓨터가 없는 기체는 SETUP_SIGNING으로 키를 받는다. 그 링크에서는 키가 평문으로 지나간다. 미리보기가 기체마다 `delivery`(companion, link)를 보인다.
  - ArduPilot은 첫 포트(채널 0)에서 서명 없는 프레임을 늘 받는다. 강제는 GCS가 받는 쪽에서 한다.
- **결정(2026-12-09, G5-13 리뷰 수정)**: 강제하는 기체는 모든 링크에서, 재시작을 넘어서도 새로 서명된 프레임만 받는다.
  - 재전송 창은 링크가 아니라 기체마다 하나다. 한 링크에서 받은 타임스탬프는 다른 모든 링크에서 재전송이다. 우리 두 링크로 똑같이 들어온 프레임도 둘째는 버린다.
  - 바닥값은 기체별로 저장한다. 비콘 바닥값도 저장한다. 읽을 때는 저장 주기의 두 배(2 s)를 더한다. 마지막 저장 뒤에 받은 프레임도 재시작 뒤 재전송으로 버리기 위해서다. 바닥값을 읽지 못하면 GCS는 시작하지 않는다.
  - 새 스트림은 그 기체의 가장 새 타임스탬프와 로컬 서명 시계 중 큰 값에서 60 s를 뺀 값보다 낮으면 버린다.
  - 보내는 서명 시계도 기체마다 하나다. 한 기체의 타임스탬프가 다른 기체의 시계를 움직이지 않는다. 벽시계보다 1시간 넘게 앞선 타임스탬프는 따르지 않는다. 시계는 2^48-1에서 멈추고 `signing_clock_saturated` 경보를 올린다.
  - 받은 프레임이 검사를 통과하지 못하는 표의 기체에도 HEARTBEAT를 그 기체의 현재 키로 보낸다. FC 시계가 우리보다 늦어도 우리 타임스탬프를 따라오게 하기 위해서다.
  - 서명 표는 링크보다 먼저 만들어 링크 관리자에 넘긴다. 강제로 바뀐 기체의 검증되지 않은 경로는 바로 버린다.
  - 강제 기체의 키가 없거나 읽히지 않으면 그 기체는 표에 `KeyMissing`으로 남는다. 그 sysid의 프레임은 모두 버리고 아무것도 보내지 않는다. 뷰는 `key_missing`을 보이고 `signing_key_missing` 경보가 선다. 강제는 열린 채로 실패하지 않는다.
- **결정(2026-12-09, 평문 키 전달)**: 키는 승인 없이 신뢰할 수 없는 링크를 평문으로 건너지 않는다.
  - `delivery: link`는 경로가 시리얼(USB 포함)이나 이 컴퓨터의 루프백(`127.0.0.0/8`, `::1`, `localhost`)일 때만 그냥 보낸다.
  - 그 밖의 링크면 미리보기가 그 기체에 `needs_plaintext_ack`를 보인다. 관리자가 `StartRun`의 `acknowledge_plaintext_key`에 그 sysid를 넣어야 실행이 시작된다. 없으면 `plaintext_key_not_acknowledged`(422)다. 승인은 그 실행에만 쓴다.
  - 승인한 sysid는 `fleet.run.start` 감사에 남는다. 보낼 때마다 `fleet.signing.key_over_link` 감사에 링크 id, 엔드포인트, 직결 여부, 승인 여부를 남긴다. 다른 `fleet.signing.*` 감사에도 링크와 엔드포인트를 남긴다.
  - `delivery`와 승인 필요 여부는 단계와 함께 계획 토큰에 든다. 미리보기와 시작 사이에 바뀌면 `plan_stale`이고 `changed`에 그 sysid가 든다.
  - `SigningRotateResume`은 같은 실행의 승인이 남아 있을 때만 네트워크 링크로 키를 보낸다. 없으면 기다리며 `signing_rotation_needs_acknowledgement` 경보를 올린다.
  - `rotate_compromised`는 기체가 새 키로 옮기면 옛 키를 모든 링크에서 바로 버린다. 보통 회전은 하루 동안 옛 키를 받는다.
- 시험: `a16_signed_link_rejects_until_fc_time_known`
- PR: G2-08, G5-13
- 참고: 시험 이름은 FC 시각을 알 때까지 막는 것처럼 읽힌다. 규칙은 5 s 뒤 거부를 풀고 경보로 넘긴다. 계획 G2-08("5 s까지")과 구조 문서("≤ 5 s")는 이 규칙과 같다. 시험은 5 s 경계와 서명 없는 FC 프레임의 즉시 해제까지 본다.

### A-17 단일 비행

- 규칙
  - COMMAND_LONG·INT의 키는 `(sysid, command, target_component)`다. target_component는 따로 주지 않으면 경로의 오토파일럿 컴포넌트다. 중복은 `request_in_flight`다.
  - 파라미터 읽기·쓰기의 키는 `(sysid, param_name)`이고 읽기와 쓰기가 같은 키를 쓴다. 중복은 `request_in_flight`다.
  - 파라미터 전체 받기는 sysid마다 하나다. 중복은 `param_list_busy`다.
  - 임무 올리기·받기·지우기는 임무 종류와 상관없이 sysid마다 한 자리다. 중복은 `mission_busy`다. set_current는 이 자리를 쓰지 않는다.
    - 결정(2026-12-30, PR #248): PX4의 set_current는 이 자리를 쓴다. PX4에는 명령 224가 없어 MISSION_SET_CURRENT 메시지로 보내는데, PX4 `v1.18.0`은 임무 전송 중에 받은 이 메시지를 무시하고 statustext만 보낸다(`src/modules/mavlink/mavlink_mission.cpp:758-783`). 자리 없이 보내면 확인 대기 끝에 504가 나고, 자리를 쓰면 바로 `vehicle_busy`다. ArduPilot의 set_current는 명령 224라 이 자리를 쓰지 않는다.
  - 줄 세우지 않고 바로 거부한다. 대기 기한은 ACK·파라미터 3.0 s, 임무 15.0 s다. 끝난 요청의 늦은 정리가 다음 요청의 자리를 지우지 않는다.
- 이유: MAVLink 응답에는 요청 id가 없다(`pymavlink_comms.py:159` 주석). 수동 임무와 스크립트가 겹쳐 PX4가 "WPM: IGN MISSION_COUNT: Busy"로 답했고, 업로드가 504로 실패했고, 첫 요청이 15 s 동안 고아로 남았다. QGC·Mission Planner처럼 줄 세우지 않고 거부한다. `mission_busy`는 `be7ba85d37`(2026-07-28), `request_in_flight`는 `36996d5231`(2026-08-28), `param_list_busy`는 `b0b766fd24`(2026-08-23)가 넣었다.
- 출처: `pymavlink_comms.py:69-74`, `:109-116`, `:158-177`(`_register_pending_future`, `_discard_pending_future`). `pymavlink_command_transport.py:63-68`. `pymavlink_parameter_transport.py:33-36`, `:63-66`, `:91-98`. `pymavlink_mission_transport.py:22-33`.
- 옛 시험: `test_comms_adapter.py`의 `test_같은_요청이_이미_대기_중이면_뒤엣것을_거절한다`, `test_끝난_요청의_뒤늦은_정리가_다음_요청의_자리를_지우지_않는다`, `test_mission_transaction_guard_is_cross_type`, `test_두_번째_목록_요청은_거절된다`. `tests/e2e/test_mission_busy.py::test_overlapping_requests_are_serialized`.
- Rust: `SendError::RequestInFlight { by }`(`crates/ops-api/src/link.rs:492`), `ParamError::RequestInFlight`(`link.rs:510`). 키 관리는 G2-08, 임무 트랜잭션은 G2-10. `by`는 대기 중인 명령을 넣은 쪽(`QueuedBy::{Operator, PadOrder, LandHere}`)이다. 링크 관리자는 대기 중인 명령마다 `LinkControl::queue_command`가 받은 `QueuedBy`를 적어 두고, 같은 키의 명령을 거부할 때 막은 그 명령의 것을 돌려준다. 파라미터나 임무 전송이 키를 잡고 있으면 `None`이다. 반복 허용 목록은 `crates/ops-link/src/ack.rs`의 `REPEAT_AFTER_STOP`이다.
- 시험: `a17_single_flight_command_param_mission`, `a17_request_in_flight_names_who_queued_the_command`(`crates/ops-vehicle/tests/command_http.rs`), `a_refusal_names_who_queued_the_waiting_command`, `an_overtaken_one_shot_command_still_blocks_its_repeat`(`crates/ops-link/tests/order.rs`), `order_an_identical_repeat_of_a_waiting_request_never_overtakes_it`(`crates/ops-vehicle/tests/order.rs`)
- PR: G2-08
- **결정(2026-12-08)**: 코드 셋을 나눠 둔다. 임무 트랜잭션 중복은 `mission_busy`, 파라미터 전체 받기 중복은 `param_list_busy`, 그 밖의 중복은 `request_in_flight`다. 화면이 무엇이 바쁜지 더 잘 설명하기 때문이다. 파라미터 전체 받기는 sysid마다 하나다. 펜스 올리기·받기·지우기도 임무 트랜잭션 자리를 쓰므로 `mission_busy`다.
  - 결정 전 구조 문서: 중복을 모두 `request_in_flight`로 적었다. 계획 G2-08은 파라미터 전체 받기의 단일 비행을 적지 않았다.
  - 옛 동작: 위 규칙과 같다.
- **결정(2026-12-08, 재검토 반영)**: COMMAND_LONG·INT의 단일 비행은 A-19의 결정을 따른다. 바이트가 같은 명령과 비상 명령(A-26)은 대기나 격리 중인 같은 키의 명령을 대신한다. 그 밖의 중복은 위 결정대로 `request_in_flight`다. 파라미터 응답(PARAM_VALUE)은 요청이 나간 링크에서 온 것만 그 요청에 답한다.
- **결정(2026-12-10, #104 명령 순서)**: 409 `request_in_flight`는 늘 `params.source`에 이미 나가 있는 명령을 누가 넣었는지 싣는다. 값은 `operator`, `pad_order`, `land_here`다. 기체는 어느 쪽이든 같은 명령을 받으므로 거부는 안전하다. 운용자가 왜 거부됐는지 알도록 출처를 보인다. 감사 행은 `{"code":"request_in_flight","params":{"source":"pad_order"}}`처럼 적는다.
  - 링크 관리자의 거부는 그 키를 막은 명령에 적힌 출처를 싣는다. 차선의 반복(아래)은 `operator`다.
  - 운용자 요청의 반복은 같은 `Command`인 요청이다. mission_start끼리는 첫 프레임 바이트가 같아도 반복이다(#125). ArduPilot mission_start 0과 1이 그렇다. 다른 verb는 바이트를 보지 않는다. ArduPilot set_current 0은 결정 중인 mission_start의 첫 프레임과 바이트가 같아도 반복이 아니고 더 새 요청이다. 두 프레임 시작의 반복은 마지막 프레임이 승인될 때까지 `request_in_flight`다.
  - 반복 허용 목록. 첫 ACK를 기다리는 명령과 바이트가 같은 명령은 앞 명령의 사본을 다른 요청이 멈췄고(A-19) 명령이 목록에 있으면 나간다. 목록은 RTL, LAND, DO_SET_MODE, DO_CHANGE_SPEED, COMPONENT_ARM_DISARM, DO_REPOSITION이다. A-19의 다시 보내는 명령 묶음에 goto, land_here, change_altitude가 쓰는 DO_REPOSITION을 더했다. 다른 요청이 운용자의 뜻을 바꾼 뒤 같은 것을 다시 바라는 것이라 막으면 RTL이 기체에 닿지 못할 수 있다. mission_start, takeoff, motor_test, 사진·짐벌 명령은 사본마다 다시 움직이므로 단일 비행을 지킨다.
  - 첫 요청이 아직 링크에 닿지 않았을 때 온 같은 요청은 바로 409 `request_in_flight`(`source: operator`)로 답한다. 아무것도 멈추지 않고 첫 요청을 앞지르지 않는다. 링크에 닿기 전에 기다리는 요청(펜스 클램프를 하는 goto와 land_here, 양보 훅이 있는 ArduPilot arm)만 이렇게 된다. 기다림이 없는 요청은 한 차례에 링크까지 가므로 그 반복은 링크의 단일 비행을 만난다.
  - 결정 전 규칙: 다른 요청 뒤에 온 같은 명령도 앞 명령이 첫 ACK를 기다리면 `request_in_flight`였다. 기다리던 요청의 반복은 첫 요청을 409 `overtaken`으로 끝내고 자기가 나갔다. 거부는 출처를 싣지 않았다.

### A-18 ACK 상관 키에 대상 컴포넌트

- 규칙
  - (sysid, srcComp)에서 온 COMMAND_ACK는 키 `(sysid, ack.command, srcComp)`인 대기를 푼다.
  - srcComp가 0이나 1이고, 그 sysid에 경로가 있고, 경로의 오토파일럿 컴포넌트가 srcComp와 다르면 `(sysid, command, 경로 오토파일럿 컴포넌트)` 대기도 푼다. 경로는 comp 0·1 하트비트만 등록하고 0을 1로 적으므로 실제로는 comp 0의 ACK를 오토파일럿 대기에 붙이는 규칙이다.
  - 페이로드 대기(카메라 100, 짐벌 154)는 그 컴포넌트의 ACK로만 풀린다.
  - ACK가 온 링크와 ACK의 target 필드는 보지 않는다.
  - 3.0 s 안에 ACK가 없으면 `ack_timeout`이다.
- 이유: 키가 (기체, 명령)일 때 같은 command_id인 짐벌 ACK가 오토파일럿 대기를 일찍 닫았다. 오토파일럿 ACK만 받으면 페이로드 ACK를 받을 수 없다. 오토파일럿도 IMAGE_START_CAPTURE를 처리하므로 그 ACK가 카메라 대기를 닫으면 찍지 않은 사진을 성공으로 보고한다. 그래서 0/1 허용은 오토파일럿에만 둔다. `6ffde344f4`(2026-08-28).
- 출처: `pymavlink_message_router.py:41-49`, `:91-92`, `:112-120`(`_resolve_command_ack`). `pymavlink_command_transport.py:63-65`.
- 옛 시험: `test_comms_adapter.py`의 `test_command_ack_from_gimbal_does_not_resolve`, `test_command_ack_from_the_camera_resolves_the_camera_wait`, `test_an_autopilot_ack_does_not_take_the_payloads_wait`, `test_an_autopilot_that_acks_as_component_1_still_resolves_its_own_wait`.
- Rust: `TargetComponent`(`crates/ops-api/src/link.rs:194`). 상관은 G2-08 `ack.rs`.
- 시험: `a18_ack_key_includes_component_payload_strict`
- PR: G2-08

### A-19 IN_PROGRESS는 수락

- 규칙: MAV_RESULT 0(ACCEPTED)이나 5(IN_PROGRESS)면 바로 수락으로 끝내고 단일 비행 자리를 푼다. 뒤에 오는 최종 ACK는 대기가 없어 버린다. 그 밖의 결과는 결과 코드와 함께 거부다.
- 이유: IN_PROGRESS를 거부로 보면 보정 같은 긴 명령이 실패로 보고된다. 최종 ACK를 기다리면 HTTP 요청이 붙잡히고, 같은 command_id의 취소 명령이 단일 비행에 막힌다. `36996d5231`(2026-08-28).
- 출처: `pymavlink_command_transport.py:77-80`. `pymavlink_shared.py:17`, `:19`.
- 옛 시험: `test_comms_adapter.py`의 `test_진행_보고는_거부가_아니라_수락이다`, `test_진행_중인_명령을_같은_id로_취소할_수_있다`.
- Rust: `LinkControl::queue_command`와 `send_command` 계약(`crates/ops-api/src/link.rs`). 거부 결과는 `VehicleResult`로 나눈다(OPS-06). 시험은 `crates/ops-link/tests/appendix_a.rs`. HTTP는 깨끗한 수락이면 `confirmed_by: ack`로 200이다. ACK가 없거나(`NoAck`) 모호하면(`AckAmbiguous`) 모드 전환, arm, disarm, PX4 takeoff는 텔레메트리로 확인한다. 아래 결정(2026-12-10, 텔레메트리 확인)을 따른다(`crates/ops-vehicle/src/command/confirm.rs`의 `Witness`). 확인하지 못하면 `NoAck`는 504 `ack_timeout`, `AckAmbiguous`는 504 `ack_ambiguous`다. ArduPilot 재개(`continue`, 임무 모드로 가는 `set_mode`)는 수락이나 확인 뒤에 항목도 본다. 504 `mission_restarted`, `mission_item_unconfirmed`다(A-11 #136 결정).
- 시험: `a19_in_progress_counts_as_accepted`
- PR: G2-15
- 참고: 시험은 IN_PROGRESS 뒤 같은 command_id 요청이 단일 비행에 막히지 않는 것까지 본다.
- **결정(2026-12-08, 재검토 반영)**: ACK 상관 키(A-18) 하나에 모호성 규칙 하나를 둔다. ACK에는 요청 id가 없어서 앞 명령의 늦은 ACK가 뒤 명령의 수락으로 보고될 수 있었다. 또 3 s 안에 ACK가 없던 RTL은 격리에 막혀 다시 보낼 수 없었다.
  - ACK는 명령이 나간 링크에서 온 것만 그 명령의 후보로 본다.
  - ACK가 한 키의 두 명령 중 어느 것의 것인지 모르면 뒤 명령을 깨끗한 수락으로 끝내지 않는다. 결과는 `SendError::AckAmbiguous`다.
  - 3.0 s 안에 ACK가 없으면 `ack_timeout`으로 끝내고 그 명령을 3.0 s 더 격리한다. 격리 중에 온 ACK는 아무것도 풀지 않는다.
  - 바이트가 같은 명령(command와 param 일곱 개가 같다)은 격리 중이거나 IN_PROGRESS를 받은 항목을 대신한다. 어느 사본의 ACK든 뜻이 같으므로 보통대로 푼다. 같은 명령이 아직 첫 ACK를 기다리면 다시 보낸 것은 `request_in_flight`다.
  - 비상 명령(A-26의 set_mode, rtl, land, change_speed)은 격리 중이거나 진행 중인 다른 명령에 막히지 않는다. 앞 명령을 대신하고, 아직 기다리던 앞 명령은 `SendError::Superseded`로 끝난다. ACK가 앞 명령의 것일 수 있으면 비상 명령은 `SendError::AckAmbiguous`로 끝난다. 결과는 텔레메트리로 확인한다(아래 결정(2026-12-10, #111 텔레메트리 확인)). 신원 충돌 중에는 rtl과 land만 두 보드 모두의 보고로 확인한다(A-15, 아래 결정(2026-12-30, #119 #130)).
  - IN_PROGRESS는 호출자에게 수락으로 끝내고 자리를 푼다. 그 명령은 마지막 IN_PROGRESS 뒤 6.0 s(ACK 기한과 격리) 동안 답을 받을 수 있는 것으로 남는다. 그동안 다른 명령에 온 최종 ACK는 위 모호성 규칙을 따른다.
  - 비상 명령이 아니고 바이트도 다른 명령은 격리 중 `request_in_flight`로 거부한다.
  - (2026-12-08, 마지막 검토 반영) IN_PROGRESS를 받은 명령은 다른 명령이 대신하거나 ACK가 모호해도 진행 중으로 남고, 그 키에 오는 IN_PROGRESS마다 6.0 s를 다시 받는다. 그래서 그 명령이 계속 보내는 IN_PROGRESS는 뒤 명령을 수락으로 끝내지 않는다. 시험은 `final_review.rs`의 `a_stale_in_progress_never_accepts_a_later_command`다.
  - (2026-12-08, 넷째 검토 반영) 같은 키에 새 명령이 나가면 진행 중인 명령은 적어도 새 명령의 ACK 기한까지 답을 받을 수 있는 것으로 남는다. 그래서 진행 중 명령의 늦은 최종 ACK는 뒤 명령을 수락으로 끝내지 않는다. 시험은 `fourth_review.rs`의 `a_final_ack_for_a_running_command_never_answers_a_later_one`이다.
  - (2026-12-08, 넷째 검토 반영) 비상 명령을 후보 링크 모두로 보낼 때(A-15) 신원 규칙이 믿지 않는 링크에서 온 ACK는 모호하다. 결과는 `SendError::AckAmbiguous`다.
  - 시험은 `crates/ops-link/tests/rereview.rs`의 `an_identical_retry_supersedes_the_quarantine_and_resolves_normally`, `hold_goes_out_through_a_quarantined_mode_change_and_is_never_clean`, `an_emergency_command_supersedes_a_waiting_one`, `in_progress_frees_the_key_and_a_later_final_ack_is_ambiguous`, `each_in_progress_keeps_the_running_command_on_its_key`다.
  - 결정 전 규칙: 뒤에 오는 최종 ACK는 대기가 없어 버린다.
- **결정(2026-12-10, pad_order_swarm 간헐 실패)**: 다시 보내도 뜻이 같은 명령은 첫 ACK를 기다리는 동안 1.0 s마다 같은 명령을 다시 보낸다. MAVLink 명령 규약이 그렇게 하라고 한다.
  - 대상은 A-26 비상 명령(set_mode, rtl, land, change_speed)과 arm, disarm이다. 두 번째 사본이 닿아도 기체는 이미 그 상태라서 같은 답을 한다. ArduPilot mission_start의 MISSION_START, takeoff, 사진, 모터 시험처럼 사본마다 다시 움직이는 명령은 한 번만 보낸다. PX4 mission_start의 시작 프레임은 PX4 continue와 같은 DO_SET_MODE(MISSION)이라 모드 전환처럼 다시 보낸다. 사본은 시동하지 않는다. PX4 mission_start의 도착은 앞 명령의 사본을 모두 멈춘다. 첫 항목을 옮기는 시작은 옛 커서의 continue와 같은 것을 바라지 않는다(#126).
  - 사본은 0, 1, 2 s에 나간다. 다음 사본은 앞 사본을 보낸 때부터 1.0 s 뒤에 나간다. 그래서 늦게 깬 타이머가 사본 둘을 잇달아 보내지 않는다. COMMAND_LONG은 `confirmation`을 1씩 올린다. 기한 3.0 s와 격리는 그대로다.
  - 사본을 보내는 조건은 신원 규칙이 믿는 링크에서 받은 기체의 최신 HEARTBEAT가 첫 송신 때와 같은 armed 비트와 custom_mode를 보이는 것이다. 믿지 않는 링크의 HEARTBEAT는 다른 보드의 것일 수 있어 세지 않는다. 그 HEARTBEAT는 2.0 s 안에 받은 것이어야 한다. 둘 중 하나라도 바뀌면 그 명령은 그때부터 다시 보내지 않는다. 다시 원래 값으로 돌아와도 보내지 않는다. 첫 송신 때나 사본을 보낼 때 신선한 HEARTBEAT가 없으면 보내지 않는다. 믿는 링크에 대한 시험은 `only_a_heartbeat_from_a_trusted_link_keeps_the_copies_going`이다.
  - (2026-12-10, 넷째 검토 반영) 신원 충돌 중에는 믿는 링크가 없다. 그래서 위 조건대로면 HEARTBEAT를 하나도 세지 않아 충돌 2 s 뒤 비상 명령의 사본이 끊겼다. 충돌 mute를 넘어 보낸 비상 명령(A-15)은 그 명령이 나간 링크마다 HEARTBEAT를 센다. 링크마다 다른 보드일 수 있다.
    - 첫 송신 때 그 링크 모두에 2.0 s 안에 받은 HEARTBEAT가 있어야 한다. 링크마다 그때의 armed 비트와 custom_mode를 적는다.
    - 사본은 그 링크 모두가 신선한 HEARTBEAT로 적어 둔 상태를 그대로 보일 때만 나간다. 한 링크라도 상태가 바뀌거나 HEARTBEAT가 끊기면 어느 링크로도 사본을 보내지 않는다.
    - 시험은 `resend.rs`의 `during_an_identity_conflict_each_board_keeps_the_copies_going`, `during_an_identity_conflict_one_board_in_rtl_stops_every_copy`다.
  - 이 조건이 막는 것은 다른 행위자가 바꾼 상태를 사본이 되돌리는 일이다. 배터리 failsafe가 RTL로 바꾼 뒤 GUIDED 사본이 닿는 경우, 조종사가 RC 모드 스위치를 돌린 경우, 조종사가 RC로 disarm한 뒤 ARM 사본이 지상 요원 옆에서 다시 arm하는 경우다.
  - (2026-12-10, 셋째와 넷째 검토 반영, #104에서 고침) 같은 기체로 가는 뒤 운용자 비행 요청은 앞 명령의 사본을 모두 멈춘다. 키가 달라도 멈춘다. 뒤 요청이 나가든 거부되든 같다. 그래서 사본은 운용자의 마지막 명령을 되돌리지 않는다.
    - GUIDED 프레임을 잃은 뒤 300 ms에 RTL을 보내 수락받으면, RTL을 보이는 HEARTBEAT가 아직 없어도 1 s의 GUIDED 사본은 나가지 않는다.
    - ARM 프레임을 잃은 뒤 300 ms에 보낸 DISARM이 `request_in_flight`나 `already_disarmed`로 거부돼도 ARM 사본은 나가지 않는다.
    - 같은 명령(command와 param 일곱 개가 같다)을 다시 보낸 요청은 사본을 멈추지 않는다. 같은 것을 바라므로 사본이 이미 그것을 나른다. 운용자가 RTL을 두 번 누르면 둘째 요청은 `request_in_flight`로 거부되고 첫 RTL의 사본은 0, 1, 2 s에 그대로 나간다. 넷째 검토 전에는 이 거부가 사본을 멈춰, 프레임을 잃은 RTL이 기체에 닿지 않았다.
    - 사진과 짐벌 요청(capture, gimbal, point_gimbal_at, point_gimbal_clear, stop_tracking)은 사본을 멈추지 않는다. 비행 명령과 어긋날 수 없다. ops-vehicle은 `Command::reach`의 전수 match로 나누고, 이 요청들은 링크에 `EarlierCopies::Keep`으로 넣는다. 사본을 멈출지는 링크 관리자가 대상 구성요소로 가리지 않고 요청을 보낸 쪽이 정한다. 탑재체 명령은 모두 이름 붙은 구성요소로 간다.
    - 서버가 스스로 보내는 명령(패드 순서 단계, land_here 착륙, 짐벌 되찾기의 `stop_tracking`)도 사본을 멈추지 않는다. 운용자의 새 뜻이 아니기 때문이다. 링크에 `EarlierCopies::Keep`으로 넣는다. 그래서 풀린 패드 단계가 운용자 RTL의 사본을 멈추는 일이 없다.
    - HTTP 처리기는 먼저 본문을 해석한다. 해석되지 않으면 무엇을 바라는지 모르므로 사본을 모두 멈춘다(`Commander::interrupt`). 해석되면 요청이 기체의 차례 안에서 도착할 때 검증보다 먼저 사본을 멈춘다(`Turn::arrive`). 다만 이 요청이 보낼 명령과 같은 명령의 사본은 남긴다(`LinkControl::stop_resends`의 `keep`). 그래서 GCS 안에서 거부된 요청(`already_disarmed` 따위)도 다른 명령이면 사본을 멈춘다. 멈춘 뒤에 답하므로 운용자가 답을 받은 뒤에는 앞 명령의 사본이 나가지 않는다. A-5의 land_here 취소는 모든 운용자 요청이 도착할 때 한다.
    - 차선. 기체마다 차선 하나가 명령 순서를 정한다(`crates/ops-vehicle/src/command/lane.rs`의 `Lanes`, `Lane`). 지난 판의 `latest.rs`(`Latest` 표)를 대신한다. 차선마다 차례가 하나이고 한 번에 한 요청만 잡는다. 차례는 먼저 기다린 요청부터 받는다. 한 기체의 차례는 다른 기체를 기다리게 하지 않는다(A-26).
    - 요청마다 자기 작업. `Commander::issue`와 `Commander::interrupt`는 맨 먼저 요청 전체를 tokio 작업으로 띄우고 그 결과를 기다린다. 클라이언트가 연결을 끊거나 앞 요청을 취소해도 요청은 끝까지 간다. 그래서 번호를 받은 요청은 늘 대기열 판정까지 간다. 감사 행도 최종 결과를 받는다. `simi-http` 관문이 명령 처리기에 `AuditCloser`를 넘기고, 처리기는 그것을 요청 작업으로 옮겨 끝날 때 결과를 적는다. 이 경로에서는 관문이 행을 닫지 않는다. 요청 작업이 panic하면 행은 `result_unknown`으로 남고 처리기는 500으로 답한다. `AuditCloser`가 결과 없이 버려져도(서버가 죽은 경우) 행은 `result_unknown`이다.
    - 번호와 사본 멈춤. 운용자 비행 요청과 해석되지 않는 요청만 도착할 때 차례 안에서 기체별 번호(`Ticket`)를 받고 앞 명령의 사본을 멈춘다. 운용자 비행 요청은 링크에 `EarlierCopies::Stop`으로 넣는다. 링크가 그 명령을 받든 거부하든 앞 명령의 사본을 멈추고, 같은 명령의 사본만 남긴다. 사진·짐벌 요청, 짐벌 되찾기, 내부 명령은 번호를 받지 않고 `EarlierCopies::Keep`으로 넣는다. 번호를 받는 일과 사본을 멈추는 일은 한 차례 안의 한 걸음이다. 그래서 요청의 사본 멈춤은 그 요청이 가장 새 번호일 때 돌고, 앞 요청의 늦은 멈춤이 뒤 요청의 사본을 멈추지 않는다.
    - 대기열 판정. 요청은 차례 안에서 링크 관리자 대기열에 넣기 직전에 판정을 받는다. 비상 명령이 아닌 비행 요청은 아직 가장 새 번호일 때만 나간다. 아니면 보내지 않고 409 `overtaken`으로 끝난다. 두 프레임 mission_start가 둘째 프레임 앞에서 앞질리면 `stage: start`를 싣는다. 그때는 항목 프레임만 나갔다. 비상 명령은 뒤 번호가 이미 대기열에 들어갔을 때만 `overtaken`이다(A-26). 판정, 텔레메트리 확인의 송신 시각과 송신 전 상태(`Witness::before_send`), 대기열 넣기는 같은 차례 안에서 한다. 그래서 요청은 번호 순서로 대기열에 들어가고, 클램프 중이던 goto가 뒤에 온 RTL 다음에 나가 기체를 GUIDED로 되돌리는 일이 없다. #118을 닫는다.
    - 기다림이 없는 요청(비상 명령, 사진·짐벌 요청 포함)은 도착, 검증, 패드 순서 검사(A-22), 인코딩, 대기열 넣기를 차례 한 번에 한다. 펜스 클램프를 하는 goto와 land_here, 양보 훅이 있는 ArduPilot arm(A-23)만 도착 뒤 차례를 놓고 기다린 다음 대기열에 넣을 때 차례를 다시 잡는다. 그 사이에 온 같은 요청은 A-17대로 409 `request_in_flight`(`source: operator`)다. 그 사이에 다른 비행 요청이 오면 기다리던 요청의 자리를 비우므로, 그 뒤에 온 같은 요청은 자기 번호를 받아 나간다. 두 프레임 mission_start(A-11)는 항목 프레임을 넣은 뒤 차례를 놓고 그 답을 기다린 다음, 시작 프레임을 넣을 때 차례를 다시 잡는다. 다시 잡기는 대기 수를 세지 않는다.
    - 차례 안에서 기다리는 것은 링크 관리자와의 사본 멈춤 왕복 한 번, 대기열 넣기(짐벌 되찾기가 있으면 둘), 짐벌 되찾기의 함대 입력 보내기(20 ms 상한, `TAKE_BACK_INPUT_WAIT`)뿐이다. 클램프, 로그 양보, ACK, 텔레메트리 창은 차례 밖에서 기다린다.
    - 차례는 대기열에 넣을 때까지만 잡는다. ACK 대기까지 잡으면 RTL이 앞 명령 뒤에서 3 s까지 막혀 A-26을 어긴다. 그래서 `LinkControl::queue_command`는 대기열에 넣으면 끝나고 답은 따로 기다린다. 링크 관리자 actor는 대기열 순서대로 보낸다.
    - 표시 둘. 링크 관리자는 대기 중인 명령마다 표시 둘을 둔다(`crates/ops-link/src/ack.rs`의 `Outstanding`).
      - `stopped`. 다른 요청이 사본을 멈춘 명령이다. `stop_resends`가 `keep`과 바이트가 다른 그 기체의 명령 모두에 붙인다. 단계와 상관없고 사본이 없는 명령(다시 보내지 않는 명령, HEARTBEAT 변화로 다시 보내기가 이미 끝난 명령)에도 붙는다. 그 명령의 사본은 운용자의 마지막 뜻을 더는 나르지 않는다. 그래서 반복 허용 목록(A-17)의 같은 명령은 그것에 막히지 않고 나간다.
      - `contradicted`. 그 뒤에 다른 명령이 같은 기체의 자동조종장치로 나간 명령이다. 누가 보냈는지는 보지 않는다. 기체 상태가 둘 사이에 바뀌었을 수 있어 그 ACK는 뒤의 같은 명령의 ACK와 뜻이 같지 않다. 탑재체 구성요소로 가는 명령은 자동조종장치가 보고하는 모드와 armed를 바꾸지 못하므로 세지 않는다.
      - 표시가 둘인 이유. GCS 안에서 거부된 요청(`request_in_flight`로 거부된 disarm, 해석되지 않는 본문)도 사본을 멈추므로, 멈춘 명령이 운용자의 반복을 막으면 안 된다. 그 요청은 기체에 아무것도 바꾸지 않았으므로 앞 명령의 늦은 ACK가 반복에 답해도 참이다(`rereview.rs`의 `an_identical_retry_supersedes_the_quarantine_and_resolves_normally`). 나간 다른 명령은 기체를 바꿨을 수 있으므로 앞 ACK가 반복을 깨끗한 수락으로 끝내면 안 된다.
      - 같은 명령이 새로 나가면 `contradicted`인 앞 명령은 아직 기다렸으면 `Superseded`로 끝내고, 그 `until`까지 키에 ACK 후보로 남긴다. 대기, 격리, 진행 중 어느 단계든 같다. 두 명령이 함께 쓴 링크로 온 ACK는 후보가 둘이라 새 명령을 `AckAmbiguous`로 끝내고 텔레메트리가 결과를 본다. 모드 전환과 arm은 텔레메트리로 확인하거나 504 `ack_ambiguous`다. goto는 확인할 텔레메트리가 없어 504 `ack_ambiguous`다. 기체가 따랐어도 실패로 보고하지만 안전한 쪽이다. `contradicted`가 아닌 앞 명령은 위 결정대로 지운다. 어느 사본의 ACK든 뜻이 같다.
      - 모호한 첫 ACK는 반복의 사본도 끝낸다. 그래서 반복의 프레임을 잃었으면 다시 보내지 않고 504로 끝난다. 안전하고, 반복을 409로 거부하던 전보다 낫다.
      - 남는 한계: 사본 사이에 조종사가 모드를 바꾸면 `contradicted`를 붙이지 않는다. rtl#1의 사본이 닿고 ACK가 늦은 사이에 해석되지 않는 요청이 사본을 멈추고, 조종사가 모드를 바꾸고, rtl#2를 잃으면 rtl#1의 ACK가 rtl#2를 깨끗한 수락으로 끝낸다. 지금의 격리 대신(위 결정)과 같은 한계다.
      - 링크를 지우면(`remove_link`) 대기 중인 명령의 사본 대상과 링크별 송신 전 상태에서 그 링크를 빼고 그 링크의 HEARTBEAT 기록을 지운다. 남은 링크의 보드가 사본을 계속 판정한다. 기체를 잊으면(`ForgetVehicle`) 그 기체의 HEARTBEAT 기록을 지운다.
    - 차선 상한. 차례를 기다리는 비상 명령이 아닌 운용자 요청이 이미 16개(`LANE_WAITING_MAX`)면 새 요청은 바로 503 `vehicle_busy`로 답한다. 번호를 받지 않고 아무것도 멈추거나 취소하지 않는다. 비상 명령과 내부 명령은 세지 않고 거부하지 않는다(A-26). 본문을 해석하지 못한 요청은 비상 명령이 아닌 것으로 센다. 요청 작업이 클라이언트보다 오래 살아서 HTTP 연결 수 상한은 기다리는 요청 수를 막지 못한다. 그래서 차선이 따로 막는다. 짐벌 되찾기의 `Overridden` 입력이 20 ms 안에 함대에 닿지 못하면 짐벌 요청도 503 `vehicle_busy`이고 아무것도 대기열에 넣지 않는다. 이때 land_here 대기는 도착할 때 이미 끝났다.
    - 남는 한계: HTTP 게이트에서 401, 403, 413으로 거부된 요청과 차선 입구에서 503 `vehicle_busy`로 거부된 요청은 처리기의 차례에 닿지 않아 사본을 멈추지 않는다. A-5와 같다.
    - 시험은 `crates/ops-link/tests/resend.rs`의 `an_accepted_later_command_stops_the_copies_of_an_earlier_one`, `a_refused_later_command_still_stops_the_copies_of_an_earlier_one`, `a_request_refused_before_the_link_stops_the_copies_too`, `a_repeat_refused_before_the_link_keeps_the_copies`, `a_repeat_of_the_waiting_command_keeps_its_copies`, `a_camera_command_keeps_the_copies_of_a_flight_command`, `a_land_after_a_lost_mode_change_stops_its_copies`, `a_mode_change_after_a_lost_return_stops_its_copies`와 `crates/ops-vehicle/tests/command_http.rs`의 `a19_a_refused_request_still_stops_the_copies_of_earlier_commands`, `a19_a_repeat_of_the_waiting_command_keeps_its_copies`, `a19_a_payload_request_keeps_the_copies_of_a_flight_command`, `a19_a_take_back_keeps_the_copies_of_a_flight_command`, `a19_a_request_whose_client_left_records_its_outcome`, `crates/ops-vehicle/tests/issue.rs`의 `a19_a_request_overtaken_while_it_waits_never_goes_out`, `a19_the_witness_starts_when_the_command_is_queued`이다.
    - #104의 순서 시험은 `crates/ops-vehicle/tests/order.rs`의 `order_an_identical_repeat_of_a_waiting_request_never_overtakes_it`, `order_a_repeat_after_a_different_request_takes_its_own_turn`, `order_a_dropped_request_still_goes_out`, `a_requests_stop_runs_while_it_is_the_newest`, `a_panic_under_the_turn_releases_it`, `a13_a_later_pointing_survives_an_earlier_take_back`, `a13_payload_requests_keep_their_order`, `crates/ops-link/tests/order.rs`의 `a_repeat_after_a_contradicting_command_goes_out`, `a_late_ack_of_an_overtaken_command_never_confirms_its_repeat`, `a_flip_flop_ends_on_the_last_request`, `an_overtaken_one_shot_command_still_blocks_its_repeat`, `during_a_conflict_removing_a_link_keeps_the_copies_on_the_other`, `a_refusal_names_who_queued_the_waiting_command`, `crates/ops-vehicle/src/command/order_tests.rs`의 `a13_a_take_back_never_sends_without_marking_the_override`, `crates/ops-vehicle/src/command/lane_tests.rs`의 `an_emergency_ticket_is_dropped_only_by_a_later_admitted_one`, `every_emergency_verb_runs_in_one_hold`, `crates/ops-vehicle/src/command/issue_tests.rs`의 `every_flight_command_goes_to_the_autopilot`이다. 감사 행은 `crates/simi-http/tests/gate.rs`의 `a_closer_records_the_outcome_after_the_client_left`, `a_dropped_closer_leaves_the_row_result_unknown`, `a_panicking_command_task_leaves_the_row_result_unknown`이 본다.
  - 남는 위험: 다른 행위자가 상태를 바꾼 뒤 그것을 보이는 HEARTBEAT가 GCS에 닿기 전에 나간 사본은 그 변경을 되돌릴 수 있다. HEARTBEAT는 1 Hz라서 이 창은 보통 1 s에 지연을 더한 만큼이다. HEARTBEAT 하나를 잃으면 2 s까지 늘어난다. 신원 충돌 중에는 링크마다 따로 보므로 두 보드의 HEARTBEAT가 섞여 보이지 않는다. 다만 한 링크에 두 보드가 함께 있으면 그 링크의 최신 HEARTBEAT만 센다.
  - 남는 한계: 기체가 명령대로 상태를 바꾸고 ACK만 잃은 경우다. 바뀐 상태를 보이는 HEARTBEAT가 다음 사본보다 먼저 닿으면 사본이 나가지 않는다. HEARTBEAT는 1 Hz라서 대개 그렇게 된다. 사본이 지키는 것은 주로 명령 프레임을 잃은 경우다. ACK를 잃은 경우는 아래 텔레메트리 확인이 지킨다. 그 창은 송신부터 4.5 s라서 마지막 사본(2 s)이 바꾼 상태도 본다(#129).
  - 사본이 남은 동안 온 거부는 호출자에게 답하지 않는다. 기체는 사본 하나를 거부하고 다음 사본을 따를 수 있다. ArduCopter는 arm 점검이 실패하면 FAILED로 답하고(`GCS_Common.cpp:4780-4783`), PX4는 TEMPORARILY_REJECTED로 답한다(`Commander.cpp:1122-1123`). 둘 다 1 s 뒤면 풀릴 수 있다.
    - 어느 사본이든 ACCEPTED나 IN_PROGRESS를 받으면 수락이다.
    - 거부를 받으면 더 보내지 않는다. 남은 사본이 기한까지 답이 없으면 `SendError::AckAmbiguous`다.
    - 보낸 사본 모두가 거부를 받으면 그 거부다.
  - ACK는 사본마다, 링크마다 하나씩 기다린다. 비상 명령을 링크 둘로 보내면 사본 하나에 ACK 둘을 기다린다. 모든 메시지가 답을 받거나 창이 끝날 때까지 그 명령은 키에 남는다. 그래서 늦게 온 사본의 ACK나 다른 링크의 ACK는 다음 명령을 깨끗한 수락으로 끝내지 않고 위 모호성 규칙을 따른다.
  - 라우터가 ACK 하나를 링크 둘로 전하면 같은 프레임이 같은 순번으로 두 번 온다. 다른 링크에서 같은 순번으로 온 ACK는 한 번만 센다. 우연히 순번만 같은 다른 ACK도 한 번만 세지만, 그러면 명령이 키에 더 오래 남을 뿐이다. 시험은 `ack.rs`의 `one_ack_forwarded_onto_two_links_answers_one_copy`다.
  - 비상 명령을 링크 둘로 보냈는데 믿는 링크의 사본은 거부되고 다른 링크의 사본은 답이 없으면 `AckAmbiguous`다. 거부로 보고하지 않는다. 답이 없는 사본을 기체가 따랐을 수 있고, 거부로 끝내면 텔레메트리 확인을 건너뛴다. 모호로 끝내야 텔레메트리가 결과를 본다.
  - 신원 규칙이 믿지 않게 된 링크로는 사본을 보내지 않는다. 다만 신원 충돌 mute를 넘어 보낸 비상 명령(A-15)은 처음 보낸 링크 모두로 계속 보낸다.
  - 사본은 명령, 링크, `confirmation`, 기체 번호와 함께 모두 로그에 남는다.
  - 이유: CI의 swarm SITL에서 mavp2p가 채널의 쓰기 대기열(64 프레임)이 차면 프레임을 말없이 버렸다. 기체는 GUIDED로 바뀌었거나 arm했는데 ACK가 GCS 소켓에 닿지 않아 `ack_timeout`이 났다. 무선 링크도 프레임을 잃는다. 한 번만 보내면 프레임 하나를 잃을 때마다 운용자 명령이 실패한다.
  - 시험은 `crates/ops-link/tests/resend.rs`와 `crates/ops-link/src/ack.rs`의 단위 시험이다.
- **결정(2026-12-10, #111 텔레메트리 확인)**: ACK가 없거나 모호한 명령은 기체의 텔레메트리로 결과를 확인한다. GCS는 ACK만 성공의 증거로 봤다. 기체가 보내는 보고가 이미 결과를 보이는데도 그랬다.
  - 대상은 모드 전환(set_mode, rtl, land, pause, continue)과 arm, disarm, PX4 takeoff다(2026-12-11, #129). 동사마다 무엇으로 확인하는지는 `crates/ops-vehicle/src/command/confirm.rs`의 `Proof::of` 한 곳에서 정한다. 와일드카드가 없어 새 동사는 정하기 전에는 빌드되지 않는다.
  - 확인하지 않는 동사와 이유. change_speed, goto, land_here, change_altitude, set_yaw, hold_yaw는 결과가 창보다 오래 걸려 쌓인다. 탑재물 명령은 기체 상태에 결과가 없다. motor_test, motor_stop은 추론으로 끝냈다고 보고하지 않는다. set_current는 임무가 날며 MISSION_CURRENT를 스스로 올린다.
  - mission_start는 확인하지 않는다(2026-12-11, #129). ArduCopter의 MISSION_START 처리(`Copter-4.5.7` `GCS_Mavlink.cpp:956-966`)는 4.5.7에서 `first_item`을 읽지 않고, 4.6.3과 4.7.3에서는 0이 아니면 거부한다. 어느 판이든 AUTO로 바꾼 뒤 `MIS_RESTART`에 따라 이어서 시작한다(#125). PX4 `v1.18.0`은 시작 항목을 MISSION_CURRENT로만 보이고, continue도 같은 MISSION 모드와 현재 항목을 보인다. 어느 쪽도 모드만으로 이 명령이 `first_item`에서 임무를 시작했다는 것을 보이지 못한다. 잘못된 200보다 정직한 504를 고른다. #125 뒤 ArduPilot은 항목 프레임으로 첫 항목을 먼저 둔다. 그래도 모드만으로는 이 명령이 시작했음을 보이지 못하므로 확인하지 않는다.
  - 송신 직전 상태가 믿는 신원의 신선한 값이어야 한다. 그 값이 요청한 상태가 아니어야 한다. 송신 전부터 요청한 상태였으면 확인하지 않고 링크 결과 그대로 끝난다. 그 보고는 명령이 한 일을 보이지 않는다. (2026-12-30, #119) 송신 직전 상태는 링크마다 따로 본다. 신원 규칙이 세는 링크 가운데 송신 때 HEARTBEAT가 신선한 링크 모두가 요청한 상태가 아니어야 한다.
  - 보고는 송신 뒤에 받은 것이어야 하고, 송신 시각부터 4.5 s 안에 받은 것이어야 한다(양 끝 포함). 4.5 s는 ACK 기한 3.0 s에 HEARTBEAT 주기 1.0 s와 지연 0.5 s를 더한 값이다. 2 s에 나간 마지막 사본의 결과가 HEARTBEAT 하나를 잃어도 창 안에 닿는다(2026-12-11, #129. 앞은 3.0 s). 그동안 신원 상태와 `link_epoch`가 송신 때와 같아야 하고, 기체가 함대에 남아 있어야 한다. (2026-12-30, #130) 충돌 중 링크의 보드 매임(`sole_boards`)도 같아야 한다. 신원과 매임은 그 HEARTBEAT를 기록한 값에서 읽는다. 하나라도 바뀌면 확인하지 않는다. 다른 보드의 보고일 수 있어서다.
  - 운용자 명령의 요청한 상태가 보이지 않으면 답은 송신 뒤 4.5 s에 온다(앞은 3 s). 확인하지 않는 동사는 링크의 답(3 s) 그대로다. 그래서 앞 요청의 답이 뒤 요청의 답보다 늦게 올 수 있다. 클라이언트는 답마다 그 요청의 결과로 읽고, 기체의 현재 상태로 읽지 않는다.
  - 판단은 링크마다 창 안에서 받은 마지막 보고로 한다(2026-12-30, #119. 앞은 모든 링크를 합친 마지막 보고). 링크가 답하기를 기다리는 동안에도 보고를 읽는다. 그래서 링크가 창이 끝난 뒤에 답해도 창 안의 보고가 센다.
  - 송신 때 신선했던 링크가 모두 창 안에서 보고했고 보고한 링크의 마지막 보고가 모두 요청한 모드(rtl, land는 같은 범주)나 armed 비트를 보이면 수락이다. HTTP는 `confirmed_by: telemetry`로 200이다. 창이 끝나면 송신 뒤 조용한 링크를 빼고 보고한 링크로 판단한다. 한 링크의 늦은 보고는 혼자 확인하지 못한다. 그래서 링크가 여럿이면 답은 가장 느린 링크의 첫 창 안 보고까지 늦어질 수 있다. 확인은 autopilot HEARTBEAT만 읽는다. companion이 이끄는 동안에도 그렇다(조정자 결정 Q2). armed는 텔레메트리에서 온 값만 센다. ACK로 적은 값은 세지 않는다. 송신 직전 상태로는 ACK로 적은 값이 그 링크의 HEARTBEAT보다 새로우면 그 값을 쓴다.
  - 마지막 보고가 송신 전과 같거나 링크마다 다르면 링크 결과 그대로다.
  - 보고한 링크가 모두 요청한 모드도 송신 전 모드도 아닌 같은 모드(failsafe RTL 따위)를 보이면 성공이 아니다. 504 `vehicle_in_other_mode`로 그 모드(`mode`, 이름을 모르면 `custom_mode`)와 링크 결과(`ack`)를 함께 알린다. 기체가 명령을 따른 뒤에 바뀌었는지는 알 수 없다.
  - 확인 출처는 명령 결과와 감사 행에 남는다. 감사 행의 `params.outcome`은 `{"confirmed_by":"ack"}`나 `{"confirmed_by":"telemetry","ack":"ack_timeout"}`다. 실패면 `{"code":"ack_timeout"}`처럼 오류 코드와 params를 적는다(`simi_http::AuditOutcome`).
  - 다시 보내기(위 결정)는 그대로 둔다. 둘은 서로 다른 손실을 지킨다. 명령 프레임을 잃으면 기체는 바뀌지 않아 텔레메트리가 확인할 것이 없다. 이때 HEARTBEAT는 송신 전 상태를 보이므로 사본이 안전하게 나간다. ACK만 잃으면 HEARTBEAT가 바뀐 상태를 보여 사본은 멈추고 텔레메트리가 확인한다.
  - PX4 takeoff는 TAKEOFF 모드로 확인한다(2026-12-11, #129). PX4 commander는 NAV_TAKEOFF를 받으면 AUTO_TAKEOFF로 바꾸고(`Commander.cpp:1210-1219`), 공중에서 이륙을 마치면 AUTO_LOITER로 바꾼다(`:2212-2220`). 그래서 창 안에서 TAKEOFF를 본 뒤의 hold 모드(LOITER)는 계속 확인으로 친다. 그 밖의 뒤 모드는 그 모드로 알린다(504 `vehicle_in_other_mode`). TAKEOFF를 본 뒤에는 송신 전 모드도 그 밖의 모드다.
    - 송신 직전에 armed가 신선하게 armed, 고도가 신선하게 home 위 1.0 m 이하(`AIRBORNE_ALT_M`), 모드가 신선하고 TAKEOFF가 아니어야 한다. 아니면 확인하지 않는다.
    - Takeoff 범주의 다른 모드(ArduCopter THROW)는 이륙 증거가 아니다.
  - ArduCopter takeoff는 확인하지 않는다(2026-12-11, #129). ArduCopter는 이륙 모드가 없고 GUIDED에 머문다. GUIDED의 상승은 takeoff 명령만 만들지 않는다. 다른 제어기의 자세 목표(`mode_guided.cpp:925-969`, 양의 상승률이나 추력이 이륙을 시작한다)나 아직 오르는 앞 takeoff도 같게 보인다.
  - 패드 순서의 pause가 `NoAck`로 끝나면 창을 기다리지 않고 링크가 답할 때 이미 온 보고로 판단한다(2026-12-11, #129). 실패한 pause는 순서의 다음 판정이 다시 보낸다. 같은 pause는 격리를 넘는다. 창을 기다리면 기체가 위층 쪽으로 1.5 s를 더 오른다(SITL 상승률 2.49 m/s로 약 3.7 m). 모호한 답은 일찍 올 수 있어 창을 기다린다. 패드 순서의 continue도 창을 기다린다. 기다리는 동안 기체는 BRAKE로 멈춰 있다.
  - 남는 한계: 마지막 사본(2 s)의 결과를 보이는 HEARTBEAT를 둘 넘게 잇달아 잃으면 창 밖에 닿는다. 그 사본의 ACK까지 잃으면 `ack_timeout`이다.
  - 남는 위험: 텔레메트리 확인이 보이는 것은 기체가 창 안에서 요청한 상태에 이르렀다는 것뿐이다. 명령이 그렇게 만들었다는 증거는 아니다. 다음 경우에는 명령이 닿지 않았어도 수락으로 보고한다.
    - failsafe가 요청한 모드로 바꾼 경우. rtl을 보냈는데 배터리 failsafe가 RTL로 바꾸면 rtl은 수락이다.
    - 임무가 끝나 기체가 스스로 RTL이나 LAND로 바뀐 경우.
    - 착륙 뒤 자동 disarm(ArduCopter `DISARM_DELAY`, PX4 `COM_DISARM_LAND`)이 창 안에 일어난 경우. disarm은 수락이다.
    - 다른 GCS나 조종사의 RC 스위치가 같은 4.5 s 안에 같은 모드나 armed 상태를 고른 경우. 창이 3 s에서 4.5 s로 늘어 이 노출도 절반 늘었다.
    - 기체가 4.5 s 안에 재부팅해 기본 모드로 올라왔고 그 모드가 요청한 모드인 경우. 재부팅은 disarm도 만든다. 링크는 5 s 동안 조용해야 죽으므로(A-20) 창 안에서는 `link_epoch`가 그대로다.
    - 다른 동사가 같은 상태를 요청한 경우. continue와 set_mode AUTO, pause와 set_mode BRAKE, rtl과 set_mode RTL, land와 land_here의 LAND가 그렇다. 모드 동사는 같은 DO_SET_MODE를 보내므로 그 상태가 결과 전부다. 200은 거짓을 말하지 않는다.
    - PX4에서 takeoff의 ACK를 잃은 뒤 운용자의 set_mode TAKEOFF, 다른 GCS나 RC 스위치가 TAKEOFF를 고른 경우. 기체는 이륙하지만 `alt_m`이 아니라 `MIS_TAKEOFF_ALT`까지 오른다. 남는 위험으로 받아들인다(조정자 결정 Q11).
  - (2026-12-30, #119) 앞에는 송신 직전 상태를 합친 기체 상태에서 골랐다. 느린 둘째 링크가 늦게 전한 옛 HEARTBEAT가 송신 직전 상태로 잡히면, 이미 요청한 상태였던 기체가 바뀐 것으로 보였다. 이제 확인은 링크별 기록(`crates/ops-vehicle/src/heard.rs`)을 읽는다. 아래 결정(2026-12-30, #119 #130)이다.
  - 이유: pad_order_swarm 간헐 실패에서 기체는 GUIDED로 바뀌었거나 arm했는데 mavp2p가 ACK를 버려 504가 났다. 다시 보내기만으로는 고칠 수 없었다. 기체가 바뀌면 그것을 보이는 HEARTBEAT가 다음 사본보다 먼저 닿아 사본이 나가지 않는다.
  - 시험은 `crates/ops-vehicle/tests/issue.rs`의 `a19_a_lost_ack_is_confirmed_by_the_mode_change_telemetry_shows`, `a19_a_failsafe_after_the_change_is_not_success`, `a19_a_report_inside_the_window_counts_however_late_the_link_answers`, `a19_a_new_link_epoch_during_the_wait_confirms_nothing`, `a19_arm_and_disarm_are_confirmed_by_the_armed_bit`, `a19_an_ambiguous_disarm_is_confirmed_by_the_armed_bit`와 `crates/ops-vehicle/tests/command_http.rs`의 `a19_the_audit_row_says_how_the_command_was_confirmed`다.
  - #129의 시험은 `crates/ops-vehicle/src/command/confirm_tests.rs`(`every_verb_has_a_decided_proof`, `the_window_bound_is_inclusive`, `only_a_lost_or_ambiguous_ack_is_witnessed`), `crates/ops-vehicle/tests/issue.rs`의 `a19_every_mode_verb_is_confirmed_by_the_mode_it_asks_for`, `a19_a_lost_arducopter_takeoff_ack_keeps_the_link_answer`, `a19_a_lost_px4_takeoff_ack_is_confirmed_by_the_takeoff_mode`, `a19_a_verb_without_a_proof_keeps_the_link_answer`, `a19_a_report_after_the_last_copy_still_confirms`, `a19_an_unconfirmed_command_answers_when_the_window_ends`, `a19_a_vehicle_forgotten_during_the_window_confirms_nothing`, `a19_an_earlier_request_can_answer_after_a_later_one`, `crates/ops-vehicle/tests/order.rs`의 `a26_an_emergency_command_never_waits_for_an_earlier_verdict`, `crates/ops-vehicle/src/command/order_tests.rs`의 `a22_a_pad_pause_with_no_answer_is_retried_when_the_link_gives_up`, `crates/ops-vehicle/tests/command_http.rs`의 `a19_a_takeoff_confirmed_by_telemetry_says_so`, `crates/simi-mavlink/src/modes.rs`의 `takeoff_mode_follows_firmware`다. SITL은 `parity/e2e/scenarios/ack_loss.py`다. ACK를 모두 버리는 프록시(`_ack_drop.py`)를 거쳐 ArduPilot과 PX4에서 arm, disarm, 모드 전환, RTL, land, PX4 takeoff가 `confirmed_by: telemetry`로 끝나는지 본다.
- **결정(2026-12-30, #119 #130 링크별 확인)**: 텔레메트리 확인은 링크마다 따로 들은 autopilot HEARTBEAT로 한다. 설계는 orchestrate 저장소의 `designs/issue-119-130.md`다.
  - 함대 라우터가 목록에 든 sysid의 autopilot HEARTBEAT를 링크마다 최근 둘씩 기록한다(`crates/ops-vehicle/src/heard.rs`). 신원 규칙이 세지 않는 링크의 것도 기록하지만 합친 기체 상태에는 그대로 닿지 않는다(A-15). 한 링크 안에서 먼저 받은 프레임이 늦게 오면 새 기록을 대신하지 않는다. 신원과 충돌 중 보드 매임은 링크 관리자의 값이 바뀔 때 같은 기록에 넣는다. 목록에서 빠진 sysid와 잊은 기체의 기록은 지운다.
  - 링크를 세는 규칙은 송신 때 신원으로 정한다. 열림은 모든 링크, 제한은 `routable`, 충돌은 `sole_boards`에 든 링크다. 세지 않는 링크의 보고는 송신 직전 상태도, 보고한 링크도 되지 않는다. 송신 뒤 처음 들린 링크는 세면 보고한 링크에 든다.
  - 판정은 순수 함수 하나다(`crates/ops-vehicle/src/command/confirm.rs`의 `decide`). 창이 끝나기 전, 패드 순서 pause의 `NoAck`, 함대가 멈췄을 때, 충돌 중에는 송신 때 신선했던 링크가 모두 보고하고 보고한 링크가 모두 요청한 상태여야 한다. 창이 끝나면 보고한 링크가 하나 이상이고 모두 요청한 상태거나 모두 같은 다른 모드여야 한다. 그 밖에는 링크 결과다.
  - 남는 위험: 송신 때 신선했던 링크가 창 내내 조용하고 남은 링크가 4.5 s보다 늦게 옛 상태를 전하면 창 끝 판정이 틀릴 수 있다. 4.5 s 넘는 지연은 신선도 3 s보다 길어 실제로는 신선한 링크가 아니다.
  - 시험은 `crates/ops-vehicle/tests/confirm_links.rs`(`a19_*`, `a22_a_pad_pause_needs_every_link_at_the_answer`), `crates/ops-vehicle/src/command/confirm_tests.rs`의 `a19_a_vehicle_no_longer_listed_during_the_wait_confirms_nothing`이다.

### A-20 링크 죽음은 침묵으로만

- 규칙
  - 하트비트로 치는 것은 오토파일럿 HEARTBEAT뿐이다(autopilot ≠ INVALID, srcComp 0·1). 다른 트래픽은 링크를 살리지 않는다.
  - 하트비트를 받은 링크는 마지막 하트비트 뒤 5 s 동안 조용하면 죽는다. 받은 적 없는 링크는 연 뒤 15 s 동안 조용하면 죽는다.
  - 죽으면 전송을 닫고, 그 링크의 경로를 다른 링크로 넘기거나 지우고, 신원 상태를 잊고, 다시 연다. 다시 열면 15 s 창이 새로 시작한다.
  - 링크가 살아 있어도 그 링크의 sysid마다 마지막 하트비트 뒤 5 s가 지나면 그 기체의 경로만 잃는다.
  - 송신 실패는 근거가 아니다.
- 이유: 공유 링크에서 살아 있는 기체 하나가 링크를 살려 두면 죽은 기체의 경로가 영영 남는다(`36996d5231`). TCP를 받고 말이 없는 상대는 15 s 규칙이 없으면 재연결되지 않는다(`9893ca9491`). 실제 소켓으로 재 보니 12 s 동안 모든 전송에서 송신 실패가 0번이었다. UDP 송신은 허공으로도 성공하고 무선은 상향만 끊길 수 있다(`0fe40ec6c7`, 2026-08-28).
- 출처: `pymavlink_comms.py:67-68`, `:80-82`. `pymavlink_message_router.py:41-46`, `:54`. `pymavlink_link.py:223-224`, `:256-303`, `:330-391`. 옛 앱은 생성자 기본값을 쓴다(`backend/api/app.py:162`).
- 옛 시험: `test_comms_adapter.py`의 `test_하트비트를_받은_적_없는_링크도_침묵하면_죽은_것으로_본다`, `test_하트비트를_받은_뒤의_침묵은_더_짧은_자로_잰다`, `test_송신_실패는_죽음의_근거가_아니다`, `test_한_링크에_기체가_둘이면_조용해진_쪽만_라우트를_잃는다`. `tests/e2e/test_multi_vehicle_link.py::test_three_vehicles_share_one_link_and_lose_routes_independently`.
- Rust: 구현됐다(G2-07, #20). `crates/ops-link/src/link_task.rs:42`(`HEARTBEAT_TIMEOUT`), `:45`(`FIRST_HEARTBEAT_TIMEOUT`), `:582-597`(`death_deadline`), `:623-640`. 기체별 만료는 `crates/ops-link/src/route_expiry.rs:53`. 시험은 `crates/ops-link/tests/appendix_a.rs`(`a20_link_death_by_silence_only`, `a20_route_expires_per_vehicle`, 더해서 `a20_first_heartbeat_deadline_is_15s`, `a20_transport_loss_alone_is_not_death`, `a20_first_heartbeat_deadline_counts_from_transport_open`, `a20_death_gets_a_fresh_transport_at_once`).
- 시험: `a20_link_death_by_silence_only`, `a20_route_expires_per_vehicle`
- PR: G2-07
- 참고: 옛 코드는 5.0 s, 15.0 s를 넘어야(`>`) 죽고 1 s 수신 주기 때문에 판정이 최대 약 1 s 늦다. Rust는 기한 시각에 바로(`deadline <= now`) 판정한다. 차이는 경계 한 시점이고 더 일찍 죽는 쪽이다.

### A-21 경로는 죽었거나 엄격히 높을 때만 옮긴다

- 규칙
  - 우선순위 숫자는 작을수록 앞이다. primary 10, secondary 50, recovery 90이다. 서명 링크는 5를 뺀다. 5는 역할 사이 간격보다 작아서 서명 secondary가 무서명 primary를 이기지 않는다.
  - sysid S의 오토파일럿 하트비트가 링크 L로 오면 다음 중 하나일 때만 L로 옮긴다. S의 경로가 없다. 지금 경로의 링크가 연결되지 않았다(`connected == False`). L의 우선순위 숫자가 엄격히 작다. 같은 우선순위는 경로를 가져가지 않는다. 지금 링크의 하트비트는 경로(컴포넌트 포함)를 갱신한다.
  - 링크 죽음, 링크 제거, 기체별 만료(A-20) 때는 S를 들은 적 있고 연결돼 있고 멈추는 중이 아닌 다른 링크 중 `(우선순위, 이름)`이 가장 작은 것으로 넘긴다. 없으면 경로를 지운다.
- 이유: 마지막 하트비트의 링크로 덮어쓰면 LTE와 무선이 1 Hz로 경로를 빼앗았다(`288e0b2fdd`, 2026-08-26). 서명 −5는 `7b31347be9`(2026-09-28, `pymavlink_link.py:30` 주석).
- 출처: `pymavlink_message_router.py:50-59`. `pymavlink_link.py:30-31`, `:94`, `:117`, `:124`, `:314-328`. `backend/comms/link_endpoint.py:10`(`_ROLE_PRIORITY`), `:100-101`.
- 옛 시험: `test_comms_adapter.py`의 `test_같은_우선순위_하트비트가_라우트를_매초_빼앗지_않는다`, `test_primary가_돌아오면_secondary에서_승격한다`. `test_pymavlink_link_signing.py::test_서명_링크는_같은_역할의_무서명_링크보다_라우팅이_앞선다`.
- 시험: `a21_route_moves_only_dead_or_strictly_higher`
- PR: G2-08
- 참고: "현재 링크가 죽었거나"는 링크 단위다. 살아 있는 링크에서 조용해진 기체는 A-20의 기체별 만료로만 옮긴다. 이름으로 동점을 가르는 규칙은 새 문서에 처음 적는다. 옛 코드는 −5를 `add_link`과 `set_link_signing`에서만 붙이고 기동 때 `start()`가 만든 링크에는 붙이지 않는다.

### A-22 패드 순서 시퀀서

- 규칙
  - 검사는 `_validate`와 지오펜스 뒤, 송신 직전에 돈다. 시퀀서 자신의 명령(`source=pad_order`)은 건너뛴다.
  - 중립 verb는 순서를 건드리지 않는다. arm, capture, gimbal, point_gimbal_at, point_gimbal_clear, stop_tracking, change_speed, motor_test, motor_stop이다.
  - 순서 안 기체로 가는 mission_start는 그 기체가 멈춤 상태("pausing" 또는 "held")면 `precondition_failed`로 거부한다. 문장에 어느 기체를 기다리는지 싣는다. 아직 떠나지 않은 기체면 거부도 해제도 하지 않고 자리를 지킨다.
  - 그 밖의 명령은 그 기체를 순서에서 푼다. 떠난 뒤 멈추지 않은 기체로 가는 mission_start도 푼다. 송신 전에 풀기 때문에 기체가 거부하거나 전송이 실패해도 풀린다. GCS가 앞 단계에서 거부한 명령은 풀지 않는다. Rust에서는 뒤 요청에 앞질려 409 `overtaken`으로 끝난 요청도 GCS가 거부한 명령이라 풀지 않는다.
- 이유: 화면 안내대로 모두 ARM하면 순서 제어가 풀려 3대가 동시에 떴다(ISS-182). 운용자 arm과 mission_start는 순서를 지키게 고쳤다. 첫 구현은 `e661a3c2ec`(2026-10-27), 수정은 `fc089b51f0`, `aa081ff182`(2026-11-04, PR #306)다.
- 출처: `backend/commands/pad_order_sequencer.py:36-40`(`ORDER_NEUTRAL_VERBS`, `ORDER_START_VERBS`), `:243-254`, `:305`. `dispatch.py:905-909`.
- 옛 시험: `tests/commands/test_pad_order_sequencer.py`의 `test_a_mission_start_to_a_drone_held_for_landing_is_refused`, `test_a_mission_start_while_the_pause_is_in_flight_is_refused`, `test_camera_gimbal_speed_and_ground_only_commands_keep_the_pad_order`, `test_a_flight_command_the_gcs_refused_does_not_release_the_drone`, `test_any_flight_command_that_goes_out_releases_the_drone`.
- Rust: `crates/ops-vehicle/src/command/http.rs`의 `CommandBody`(`deny_unknown_fields`). 모르는 칸은 400 `invalid_command`, 범위 밖 값은 400 `invalid_param {field}`다. 출처는 `crates/ops-vehicle/src/command/issue.rs`의 `CommandSource { Operator, Internal(Internal) }`이고 HTTP 경로는 늘 `Operator`를 붙인다. `Internal`(`InternalKind::{PadOrder, LandHere}`)은 crate 밖에서 만들 수 없다. 순서 검사는 `crates/ops-vehicle/src/sequencer/pad_order.rs`의 `PadOrders::gate`이고 운용자 요청의 대기열 판정(A-19) 때 기체의 차례 안에서 검증 뒤에 돈다. 앞지르기 판정이 먼저라서 409 `overtaken`으로 끝난 요청은 `gate`에 닿지 않는다. 거부는 409 `pad_order_held`이고 기다리는 기체를 `waiting_for`에 싣는다. 시퀀서 자신의 단계는 `gate`를 거치지 않는다. 기체의 차례 안에서 대기열에 넣기 직전에 `PadOrders::admits`가 그 단계의 순서가 아직 그 기체를 쥐고 있는지 본다. 아무 순서가 아니라 자기 순서를 본다. 그래서 새 순서 등록이 기체를 가져갔거나 순서를 지웠으면 단계는 나가지 않는다(`SequencerReleased`). 멈춤과 재개는 같은 자리에서 그때의 스냅샷으로 다시 판정한다. 실패 안전 장치나 조종사가 기체를 가져갔으면 기체를 풀고 단계를 보내지 않는다. 그 판정이 부르는 명령만 보낸다. 운용자의 풀어 주는 요청도 같은 차례 안에서 판정되므로, 단계가 먼저 들어가면 운용자 명령이 뒤따르고 운용자 명령이 먼저 들어가면 단계가 버려진다. 단계는 링크에 `QueuedBy::PadOrder`와 `EarlierCopies::Keep`으로 넣는다. 그래서 단계는 다른 명령의 사본을 멈추지 않고 land_here 대기를 끝내지 않는다. 같은 명령을 운용자가 보내면 409 `request_in_flight`(`source: pad_order`)다(A-17). 기체마다 따로 보내므로 한 기체의 늦은 ACK가 다른 기체의 멈춤을 늦추지 않는다. 한 기체에는 한 번에 명령 하나만 나간다. 순서는 `POST /api/ops/v1/pad-orders`, `DELETE /api/ops/v1/pad-orders/{id}`이고 기체마다 스냅샷 `pending.pad_order`에 실린다. 임무 끝 판정은 MISSION_CURRENT(스냅샷 `mission`)를 읽는다. ArduPilot은 home을 `total`에서 빼므로 마지막 항목 번호가 `total`이고 PX4는 `total - 1`이다. 옛 구현은 둘을 같게 보아 ArduPilot 기체가 home 위에서 이륙 항목을 날 때 임무 끝으로 보았다(SITL `pad_order_swarm.py`에서 찾았다).
- 시험: `a22_pad_order_held_rejects_mission_start`, `a22_operator_command_releases_hold`, `a22_pad_order_never_resumes_over_a_failsafe`, `a22_client_cannot_set_source`. 순서와 함께 보는 시험은 `crates/ops-vehicle/tests/order.rs`의 `a22_a_pad_step_never_overtakes_a_waiting_operator_request`, `a22_an_operator_command_after_a_pad_step_wins`, `a22_an_operator_pause_over_a_pad_pause_keeps_its_copies`, `a22_a_neutral_request_keeps_the_pad_step`, `a22_a_pad_pause_whose_copies_stopped_is_sent_again`, `a22_a_pad_step_keeps_the_copies_of_a_neutral_operator_command`, `a22_an_unparsed_request_never_releases_the_vehicle`, `a22_an_overtaken_request_never_releases_the_vehicle`, `crates/ops-vehicle/src/command/order_tests.rs`의 `a22_a_released_pad_step_never_stops_the_operators_copies`, `a22_a_released_pad_step_never_cancels_a_land_here_wait`, `a22_a_step_of_a_replaced_order_never_goes_out`, `a22_a_pad_step_is_judged_again_at_admission`이다.
- PR: G2-18, G2-15(`a22_client_cannot_set_source`)
- **결정(2026-12-08)**: 명령 출처는 서버만 붙인다. HTTP body `Command`에는 출처 칸이 없다. 클라이언트가 보낸 `source`(예 `pad_order`)는 HTTP 경계에서 모르는 칸으로 400 거부한다. 시퀀서, 지정 착륙, 운용자 짐벌 덮기는 서버 안에서 출처를 붙여 발행한다. 시험은 `a22_client_cannot_set_source`(G2-15)다.
  - 옛 동작: `CommandRequest.params`는 자유 dict다. HTTP 사용자가 `params.source="pad_order"`를 넣으면 대기 검사를 건너뛴다(`backend/api/routers/vehicle_commands.py:39-41`, `:192-199`). 같은 방법으로 `source=land_here`, `operator_override`도 꾸밀 수 있다.

### A-23 ArduPilot arm은 로그 양보를 2 s까지 기다린다

- 규칙: verb가 arm이고, 상태가 있고, 펌웨어가 ArduPilot이고, 양보 훅이 있으면 동반 컴퓨터의 로그 받기 양보를 최대 2.0 s 기다린다. 시간을 넘기거나 실패해도 arm은 나간다. 기다리는 사이 그 기체로 다른 명령(내부 명령 포함)이 오면 `precondition_failed`("다른 명령이 들어와 시동을 취소")로 거부한다. Rust에서는 운용자 비행 요청과 해석되지 않는 요청만 취소한다. 사진과 짐벌 요청은 arm과 어긋나지 않아 취소하지 않는다(A-19 2026-12-10 결정). 내부 명령(패드 순서 단계, land_here 착륙)은 운용자의 새 뜻이 아니라서 취소하지 않는다. 같은 arm을 다시 보낸 요청도 취소하지 않고 바로 409 `request_in_flight`(`source: operator`)로 답한다(A-17). 그렇지 않으면 상태를 다시 읽어 `_validate`를 다시 돈다. PX4에는 묻지 않는다. PX4는 로그를 받는 중에도 시동이 걸린다.
- 이유: 동반 컴퓨터가 로그를 받는 동안 ArduPilot이 "PreArm: Downloading logs"로 시동을 거부해, 배터리 교체 뒤 비행이 최대 30분 막혔다(ISS-192, dx-sky_drone #24). `66d824f079`(2026-11-04, PR #320).
- 출처: `dispatch.py:55`(`FLIGHT_LOG_YIELD_WAIT_S = 2.0`), `:849-850`, `:912-922`, `:958-966`.
- 옛 시험: `tests/commands/test_arm_flight_log_yield.py` 9개(`test_the_wait_before_arm_is_bounded_at_two_seconds`, `test_a_companion_that_fails_does_not_stop_the_arm`, `test_a_command_arriving_during_the_yield_wait_drops_the_pending_arm`, `test_the_arm_is_validated_again_against_the_state_after_the_wait`, `test_a_px4_vehicle_is_never_asked_because_px4_arms_while_logs_download` 등).
- Rust: `crates/ops-vehicle/src/command/arm_yield.rs`(`LOG_YIELD_WAIT`, `LogYield`), `lane.rs`(기체별 차선 `Lane`과 번호 `Ticket`)와 `issue.rs`의 `Commander::issue`. 양보 훅이 있는 arm은 차례를 두 번 잡는다(`Holds::Two`). 도착할 때 번호를 받고 차례를 놓은 뒤 양보를 기다린다. 둘째 차례는 대기열 판정 때 잡고, 그 차례 안에서 앞지르기를 보고 텔레메트리 확인(`Witness::before_send`)의 송신 시각과 송신 전 상태를 잡는다(A-19). 취소는 409 `overtaken`이다(옛 `precondition_failed` 상황). 넷째 검토 전에는 `arm_cancelled`였다. 같은 검사가 이제 기다린 모든 요청에 쓰여 이름을 바꿨다(A-19). 시험은 `command_http.rs`의 `a23_a_request_that_does_not_parse_cancels_a_waiting_arm`, `crates/ops-vehicle/tests/order.rs`의 `a23_a_payload_request_never_cancels_a_waiting_arm`, `order_an_identical_repeat_of_a_waiting_request_never_overtakes_it`(arm), `crates/ops-vehicle/tests/issue.rs`의 `a19_the_witness_starts_when_the_command_is_queued`도 있다. 앱은 `apps/simi-gcs/src/assembly/records.rs`의 `CompanionYield`를 훅으로 넘긴다. 짝지은 동반 컴퓨터가 없으면 네트워크 없이 곧바로 false다. 함대 에이전트가 생기기 전의 arm은 `LateLogYield`가 곧바로 false로 답한다. 양보 경로 `POST /api/ops/v1/vehicles/{sysid}/flight-log/yield`도 같은 호출을 쓴다(G6-03).
- 시험: `a23_ardupilot_arm_waits_log_yield_2s_then_revalidates`
- PR: G2-15

### A-24 임무 코덱은 fail closed

- 규칙
  - 코덱을 고르기 전. 텔레메트리가 없으면 `unknown_vehicle`, autopilot이나 기체 종류를 모르면 `profile_unresolved`, ArduPilot·PX4가 아니면 `codec_unknown_firmware`다.
  - PX4. `verified`가 거짓이면 인코딩·디코딩 모두 `codec_unverified`다. 인코딩은 프레임 3→6, 0→5로 바꾸고 NAV_TAKEOFF param1을 0으로 둔다. 위도와 경도가 모두 0인 이동 항목(NAV_TAKEOFF, NAV_WAYPOINT, NAV_LOITER 넷, NAV_LAND)은 `codec_zero_position { at }`으로 거부한다. `at`은 첫 그런 항목의 논리 번호다. ArduPilot은 0,0을 기체 자리로 읽지만 PX4는 북위 0° 동경 0°로 읽는다(이슈 #122). 디코딩은 current를 0으로 두고 seq를 0..N-1로 다시 매긴다. seq 빈틈과 홈 검사는 없다.
  - ArduPilot 인코딩. 합성 홈 항목(NAV_WAYPOINT, GLOBAL)을 앞에 붙이고 DO_JUMP 대상을 1 더한다. 대상이 [0, 길이) 밖이면 `codec_bad_jump`다.
  - ArduPilot 디코딩. 비어 있으면 빈 목록이다. seq가 정확히 0..N-1이 아니면 `codec_bad_wire_seq`다. 첫 항목이 NAV_WAYPOINT가 아니거나 프레임이 0(GLOBAL)·5(GLOBAL_INT)가 아니면 `codec_bad_home`이다. DO_JUMP 대상에서 1을 뺀 값이 본문 밖이면 `codec_bad_jump`다.
  - 업로드 인코딩 오류 가운데 `codec_unverified`(기체 펌웨어 탓)는 409다. 계획 내용 탓인 `codec_bad_jump`, `codec_too_many_items`, `codec_zero_position`은 422다. 받기 디코딩 오류는 요청을 실패시키지 않고 원 항목을 `decoded=false`와 오류 코드와 함께 돌려준다.
- 이유: ArduPilot은 wire seq 0을 홈에 쓴다. 코덱이 없을 때 첫 웨이포인트가 사라지고 DO_JUMP 대상이 하나씩 밀렸다(이슈 #44, `ac13886cdf` 2026-07-28). 코덱과 fail closed 검사는 `aa3dc254c5`(2026-07-22)가 넣었다.
- 출처: `backend/comms/mission_protocol/mavlink_mission_codec.py:33`, `:104-132`(PX4), `:135-218`(ArduPilot), `:221-228`(`codec_for_firmware`). `backend/api/routers/vehicle_missions.py:87-104`, `:204-206`, `:251-260`.
- 옛 시험: `tests/missions/test_mission_codec.py`의 `test_px4_unverified_fails_closed`, `test_codec_factory_unknown_firmware_fails_closed`, `test_ardupilot_decode_rejects_noncontiguous_wire_seq`, `test_ardupilot_decode_rejects_unexpected_seq0`, `test_ardupilot_encode_rejects_out_of_range_jump`.
- Rust: 아직 없다. G2-10 `crates/simi-mavlink/src/mission_codec.rs`.
- 시험: `a24_px4_codec_rejects_unverified`, `a24_ardupilot_codec_rejects_seq_gap_and_bad_home`
- PR: G2-10
- **결정(2026-12-08)**: PX4 verified는 기체의 PX4 펌웨어 판(AUTOPILOT_VERSION, major.minor)이 `simi-mavlink` 프로필의 지원 판 표에 있다는 뜻이다. 표는 SITL e2e가 도는 판으로 시작한다(지금 v1.18, `parity/pins.toml`의 `px4`). 판은 그 판의 SITL 임무 시나리오가 통과하는 PR에서만 더한다. 표에 없거나 판을 모르는 PX4는 임무·펜스 올리기를 `codec_unverified { version }`으로 거부한다. 관리자 우회는 없다. 받기 디코딩은 위 규칙대로 실패시키지 않고 `decoded=false`로 돌려준다. `a24_px4_codec_rejects_unverified`가 이 뜻을 고정한다.
  - 옛 동작: 앱은 PX4 코덱을 늘 `px4_verified=True`로 만든다(`vehicle_missions.py:101`). `ac13886cdf`가 "px4_verified 운영 게이트를 두지 않는다"며 일부러 뺐다. 그래서 "PX4는 verified 아니면 거부"는 운영에서 발동한 적이 없다.
  - 결정 전 계획 G2-10: "PX4는 확인된 항목만". 이런 항목별 검사는 옛 코덱에 없다.

### A-25 비컨 포트는 송신하지 않는다

- 규칙
  - 비컨 소켓은 UDP `0.0.0.0:<포트>`에 broadcast를 켜고 묶는다. 기본 포트는 14549, 링크 포트는 14550이고 둘이 같으면 기동을 거부한다. 이 소켓으로는 아무것도 보내지 않는다.
  - 오토파일럿 하트비트(autopilot ≠ INVALID, comp 0·1)만 센다. 중계기의 GCS 하트비트(sysid 125, comp 191)는 기체가 아니다.
  - 서명 기체(`require_signed_beacon`)의 비컨은 현재·대기 키로 HMAC이 맞고 타임스탬프가 마지막 수락보다 커야 쓴다. 아니면 unsigned, bad_signature, replay로 기록하고 버린다.
  - 처음 본 sysid는 바로 `discovered-<sysid>` 링크(udpout 호스트:14550, 서명 키 포함)를 만든다. 문턱이 없다.
  - 이미 가진 발견 링크를 새 호스트로 옮기려면 두 조건이 모두 필요하다. 옛 링크가 15.0 s 이상 조용하다(하트비트를 받은 적 없으면 무한으로 본다). 새 호스트에서 신뢰할 수 있는 비컨이 연속 3개 왔다(이번 비컨 포함). 다른 호스트가 끼면 수를 1로, 옛 호스트의 비컨이 오면 0으로 되돌린다.
  - 5 s마다 30 s 넘은 호스트 관측을 잊는다. 발견 링크는 모든 비컨이 30 s를 넘고 링크가 연결되지 않았을 때만 지운다. 살아 있는 링크는 지우지 않는다.
  - 발견 링크만 다룬다. 고정 링크와는 A-21로 겨룬다.
- 이유: pymavlink `udpbcast`는 처음 답한 상대에 묶이고 broadcast를 꺼서, 한 번 답하면 주소가 바뀐 뒤 다시 찾지 못한다(`7a93fb4695`, 2026-09-07). 같은 랜의 누구나 sysid를 위조할 수 있어서 비컨 한 번으로 링크를 옮기지 않는다. 15 s는 링크 침묵 기준의 3배다(`7fe09a7edd`, 2026-09-11). 서명 비컨은 `82b5fb7abe`(2026-09-28)가 넣었다.
- 출처: `backend/comms/vehicle_beacon_listener.py:37-46`, `:117-142`, `:217-258`, `:296-298`, `:330-401`, `:426-460`, `:474-519`. `backend/platform/bootstrap_config.py:40-43`, `:351-352`. `backend/config.py:84`.
- 옛 시험: `tests/comms/test_vehicle_discovery.py`의 `test_listener_never_answers_the_beacon`, `test_new_address_replaces_link_only_when_the_old_one_is_dead`, `test_one_unauthenticated_beacon_never_moves_a_link`, `test_relay_own_gcs_heartbeat_is_not_a_vehicle`, `test_서명_기체의_무서명_위조_비컨은_발견에_안_쓰고_거절을_남긴다`.
- 시험: `a25_beacon_port_never_sends`, `a25_discovered_switch_needs_15s_silence_3_beacons`, `a25_discovery_off_by_default`, `a25_first_add_needs_3_beacons`, `a25_signed_vehicle_unsigned_beacon_dropped`
- PR: G2-08, G5-13(`a25_signed_vehicle_unsigned_beacon_dropped`)
- **결정(2026-12-08)**: 비컨 발견은 설정으로 켜고 기본은 끈다. 켜면 처음 보는 sysid의 발견 링크도 같은 호스트에서 신뢰할 수 있는 비컨이 연속 3개 와야 만든다(위 규칙의 "문턱이 없다"를 바꾼다). 비컨 포트는 어느 경우에도 보내지 않는다. 서명 기체의 비컨 검증(위 규칙의 HMAC, 타임스탬프, 거부 기록)은 필수이고 키링을 가진 G5-13이 만든다. 그 전에는 서명을 요구하는 기체의 비컨을 발견에 쓰지 않는다.
  - 옛 동작: 기본값은 발견을 끈다(`GCS_MAVLINK_DISCOVERY_PORT=0`). 처음 본 sysid는 비컨 하나로 링크를 만든다.
  - 결정 전 계획 G2-08: 포트 14549만 적었다. 서명 비컨 검증은 구조 문서와 계획 G2-08에 없었다.

### A-26 비행 중 일부러 막지 않는 명령

- 규칙: set_mode, change_speed, rtl, land, pause, continue에는 비행 상태(armed, 고도, 신선도)를 읽는 검사가 없다. 남은 검사는 비행 상태와 무관하다.
  - rtl, land. 검사가 없다.
  - change_speed. 속도가 0 m/s보다 커야 한다. 아니면 `invalid_param`이다.
  - set_mode. 펌웨어를 알아야 하고(`profile_unresolved`) 모드가 맞아야 한다(`unknown_mode`).
  - pause. 펌웨어를 알아야 한다. ArduPilot은 BRAKE, PX4는 LOITER로 바꾼다. 그 밖은 `unsupported_firmware`다.
  - continue. 펌웨어를 알아야 한다. AUTO로 바꾼다.
  - 이 여섯은 패드 순서 때문에 거부되지 않는다. change_speed는 중립이라 기체를 순서에 둔 채 나가고, 나머지 다섯은 기체를 순서에서 푼다(A-22).
  - 링크 단계 검사(A-15, A-16, A-17)는 이 여섯에도 적용된다.
- 이유: 운용자는 비행 중 언제든 RTL·착륙·정지·모드 전환을 할 수 있어야 한다. pause와 continue를 DO_PAUSE_CONTINUE 대신 모드 전환으로 보내는 것은 그 명령이 지상과 LOITER에서 아무것도 하지 않았기 때문이다(실기체 2026-08-24, 옛 `docs/core/contracts.md:97`, `dispatch.py:101-102`). 이 규칙 자체를 적은 옛 커밋은 없다. change_speed, pause, continue는 `423b236456`에서 들어왔다.
- 출처: `dispatch.py:229-232`, `:698-759`(`_validate`에 이 verb들의 분기가 없다). `pad_order_sequencer.py:243-254`.
- 옛 시험: `tests/commands/test_observation_freshness.py::test_unrelated_commands_do_not_require_fresh_position`(rtl, land만). set_mode, change_speed, pause, continue의 비행 중 시험은 옛 저장소에 없다.
- Rust: `crates/ops-vehicle/src/command/validate.rs`의 `verdict`. rtl, land, change_speed는 검사가 없다. set_mode, pause, continue는 펌웨어 검사만 한다. 범위는 `crates/ops-vehicle/src/command/types.rs`의 `Mps`가 막는다. 미리보기는 같은 `verdict`를 모든 verb에 돌린다(`crates/ops-vehicle/src/command/availability.rs`). 비상 verb 여섯은 `crates/ops-vehicle/src/command/types.rs`의 `Command::emergency`가 전수 match로 정한다. 링크의 `EMERGENCY_COMMANDS`(`crates/ops-link/src/ack.rs`)와 같은 명령인지는 `every_emergency_verb_is_an_emergency_on_the_wire`가 본다. 순서는 `crates/ops-vehicle/src/command/lane.rs`의 기체별 `Lane`이 정한다(A-19).
- 시험: `a26_emergency_verbs_never_blocked_airborne`. 순서는 `crates/ops-vehicle/tests/order.rs`의 `a26_one_vehicles_turn_never_holds_another`, `a26_an_emergency_command_never_waits_for_an_earlier_ack`, `a26_an_emergency_request_is_never_dropped_for_a_later_refused_one`, `a26_the_queue_ahead_of_an_rtl_is_bounded`, `crates/ops-vehicle/tests/command_http.rs`의 `a26_an_aborted_first_click_still_sends_the_rtl`, `a26_a_full_lane_answers_vehicle_busy`, `crates/ops-vehicle/src/command/lane_tests.rs`의 `an_emergency_ticket_is_dropped_only_by_a_later_admitted_one`, `every_emergency_verb_runs_in_one_hold`, `crates/ops-vehicle/src/command/issue_tests.rs`의 `every_emergency_verb_is_an_emergency_on_the_wire`가 본다.
- PR: G2-14
- 참고: 시험은 "비행 중, 시동, 신선도를 이유로 막지 않는다"를 본다. 펌웨어 모름과 링크 단계 거부는 이 시험의 범위 밖이다. 새 판에서 이 verb들에 비행 중 차단을 더하지 않는다는 것도 이 시험이 고정한다. 가능 여부 미리보기도 비행 중 이 여섯에 늘 `allowed: true`다(OPS-07).
- **결정(2026-12-08, 재검토 반영)**: 운용자는 비행 중인 기체의 비상 제어를 늘 가진다. 링크 관리자는 set_mode, rtl, land, change_speed를 비상 명령으로 본다. pause와 continue는 set_mode로 나가므로 같이 들어간다. 위 규칙의 "링크 단계 검사는 이 여섯에도 적용된다"를 고친다.
  - 신원 충돌(A-15)은 비상 명령을 막지 않는다. 후보 링크 모두로 보낸다. (2026-12-08, 넷째 검토 반영) 보드 하나를 남긴 제한 상태도 비상 명령을 막지 않는다. 남긴 보드를 말하지 않은 후보 링크가 있으면 후보 링크 모두로 보낸다.
  - 단일 비행(A-17)과 ACK 격리(A-19)는 비상 명령을 막지 않는다. 비상 명령은 앞 명령을 대신한다.
  - 서명 대기(A-16), 경로 없음, 링크 끊김은 그대로 적용된다. 보낼 길이 없거나 FC가 버릴 프레임이기 때문이다.
  - (2026-12-23, #126) PX4 mission_start의 시작 프레임은 링크에서 비상 명령으로 다뤄진다. continue와 같은 DO_SET_MODE(MISSION)이기 때문이다. 차선과 판정에서는 비상 verb가 아니다.
  - 앞 명령과 섞일 수 있는 ACK는 `SendError::AckAmbiguous`로 끝난다. 화면과 G2-15는 이 결과를 수락으로 보지 않고 텔레메트리로 모드와 위치를 확인한다.
  - (2026-12-10) 모드 확인은 A-19의 결정(2026-12-10, #111 텔레메트리 확인)을 따른다. ACK가 없을 때도 확인한다. 응답의 `confirmed_by` 값은 `mode_observed`에서 `telemetry`로 바뀌었다. 요청하지 않은 제3의 모드는 504 `vehicle_in_other_mode`다.
- **결정(2026-12-08, G2-14 명령 검증)**: 신원을 믿을 수 없는 동안(A-15의 충돌, `routable`이 빈 제한) 허용하는 비상 명령은 rtl, land, change_speed 셋이다. set_mode, pause, continue는 `IdentityUnverified`로 거부한다. 모드 번호가 펌웨어마다 달라서다(A-15 같은 날 결정). 신원을 믿을 수 있으면 위 규칙대로 여섯 모두 비행 상태로 막지 않는다.
- **결정(2026-12-10, #104 명령 순서)**: 비상 명령은 자기 기체의 차례만 기다린다(A-19).
  - 차례는 기체마다 하나다. 한 기체의 차례는 다른 기체의 비상 명령을 기다리게 하지 않는다. 차례는 사본 멈춤 왕복, 대기열 넣기, 짐벌 되찾기 동안만 잡힌다. 펜스 클램프, 로그 양보, ACK, 텔레메트리 창은 차례 밖이다. 비상 명령에는 기다리는 단계가 없어 도착부터 대기열 넣기까지 차례 한 번에 한다. 예외는 아래 결정(2026-12-11)의 임무 진입이다.
  - 비상 명령은 뒤에 온 운용자 비행 요청이 이미 링크 대기열에 들어갔을 때만 409 `overtaken`으로 버린다. 뒤 요청이 아직 판정 중이거나, GCS 안에서 거부됐거나(펜스, 검증), 본문을 해석하지 못했으면 버리지 않는다. A-26의 예외가 아니라 규칙이다.
  - 비상 명령은 차선 상한(A-19의 16개)에 세지 않고 503 `vehicle_busy`로 거부하지 않는다. 그래서 RTL 앞에는 비상 명령이 아닌 운용자 요청 16개, 패드 순서 단계 하나, 착륙 하나와 앞서 온 비상 명령만 선다.
  - 가정: 비상 명령의 수는 막지 않는다. 클라이언트가 앞 요청을 취소해도 요청 작업은 끝까지 가므로(A-19), 앞 fetch를 취소하는 화면의 속도 슬라이더가 보낸 change_speed도 모두 나간다. 차례가 요청 하나를 비우는 시간(예산 약 5 ms, 잰 값 아님)보다 천천히 들어오는 동안은 괜찮다. 그보다 빨리 보내는 화면이 생기면 이 가정을 다시 본다.
  - 짐벌 되찾기는 함대 입력을 20 ms(`TAKE_BACK_INPUT_WAIT`)까지만 기다린다. 넘으면 짐벌 요청은 503 `vehicle_busy`로 끝나고 차례를 놓는다. 그래서 짐벌 요청이 RTL을 기다리게 하는 시간에도 상한이 있다.
- **결정(2026-12-11, G4-22 시작 전 대조와 #104)**: `continue`와 AUTO/MISSION 계열 `set_mode`는 비상 명령이지만 임무 진입이기도 하다. 그래서 C-8 시작 전 대조(A-11 결정, 최대 13 s)를 먼저 하고, 대조가 실패하면 409 `safety_unverified`로 거부한다. 위 규칙("비행 상태로 막지 않는다")의 예외다. 다른 비상 명령(rtl, land, change_speed, pause, 임무 밖 모드로의 set_mode)은 대조를 거치지 않고 기다리지 않는다.
  - 대조하는 동안 임무 진입 요청은 기체의 차례를 놓는다(`Holds::Two`). 그 사이 온 RTL 같은 명령은 바로 차례를 잡아 대기열에 들어간다. 차례는 tokio의 공정한 FIFO라 이미 기다리던 RTL이 임무 진입의 둘째 차례보다 먼저다.
  - 대조가 걸친 동안 뒤 요청이 링크 대기열에 들어갔으면, 임무 진입 요청은 대조 뒤 409 `overtaken`으로 버린다(위 #104 결정의 비상 명령 버림 규칙과 같다). 그래서 늦게 끝난 continue나 AUTO 전환이 뒤에 나간 RTL을 되돌리지 않는다.
  - 남는 위험. 대조하는 동안 그 임무 진입 자체가 늦다(최대 13 s). 대조가 실패하면 멈춘 임무를 continue로 이어 가지 못하고 기체는 멈춘 모드(BRAKE, LOITER)에 남는다. 비상 제어(RTL, land, pause)는 그대로다. 패드 순서의 재개(`continue`)도 같은 대조를 거치고, 실패하면 A-22의 순서가 원인을 보이며 물러선다.
  - Rust: `crates/ops-vehicle/src/command/issue.rs`의 `needs_verify`와 `Commander::operator`의 `Holds::Two` 갈래, 패드 순서는 `Commander::internal`. 시험: `crates/ops-vehicle/tests/mission_safety.rs`의 `emergency_verbs_never_verify_safety`(V9), `newer_command_wins_over_verifying_start`(V14), `crates/ops-vehicle/tests/command_http.rs`의 `start_overtaken_while_checked_is_overtaken`.
