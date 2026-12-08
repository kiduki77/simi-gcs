## 부록 C. 임무 업로드 관문

- 이 문서가 부록 C의 정본이다. 구조 문서([`../../architecture.md`](../../architecture.md) 부록 C)는 요약이다. 표기와 출처 규칙은 [`appendix-a.md`](appendix-a.md) 머리와 같다.
- 관문은 운용(링크, 파라미터 읽기), 플릿(장착 이력, 동반 컴퓨터 능력), 카탈로그(카메라 사양)를 함께 읽는다. 그래서 영역 crate가 아니라 조립 코드 `apps/simi-gcs/src/assembly/upload_gate.rs`에 둔다(G5-30). 시험은 `apps/simi-gcs/tests/appendix_c.rs`다.
- 옛 출처는 `backend/api/routers/vehicle_missions.py`(`PUT /api/v1/vehicles/{id}/missions/upload`, `:174-244`)다.

### 순서

1. 측량 의도가 임무와 맞지 않으면 의도만 버리고 계속한다(`:180-184`).
2. 펌웨어 프로필을 찾고 임무를 직렬화한다. 검증 실패는 400이다.
3. 관문. `survey_camera_refusal(...) or capture_refusal(...)`(`:200`). 첫 거부가 409 `api_error(409, code, **facts)`(`:203`)로 나간다. 사실 값은 `detail.params`에 실린다.
4. 코덱 인코딩(A-24). 그 뒤 송신(A-17 임무 단일 비행).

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
