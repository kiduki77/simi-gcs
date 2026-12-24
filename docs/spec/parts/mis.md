## 임무·계획 (mis)

- 범위: 계획 화면(`frontend/src/plan/`), 임무 계산·검사, 임무 보관함, 기체 임무 업로드·확인·지우기·재개, 자동 측량, 지형, 배경지도.
- 옛 경로 기준 연산 42개. 짝 표는 `parity/feature_map/mis.tsv`.
- 영역 crate는 `ops-mission`이 중심이다. 업로드 관문은 운용·플릿·카탈로그를 함께 읽으므로 `apps/simi-gcs` 조립 코드에 둔다(구조: 영역 사이의 공개 인터페이스).

### 계획 편집

#### MIS-01 계획 문서
- 제품·위치: GCS > 계획, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 계획은 공통 앞, 기체별 구간(레인), 공통 뒤, 지오펜스로 된 문서다. 계획에는 소유 기체가 없고 받을 기체는 업로드 때 정한다. 문서 모양은 화면 타입(`frontend/src/plan/mission_types.ts` `MissionPlan`)에만 있고 서버는 보관함 `payload`를 해석하지 않는다(`backend/api/routers/mission_library.py` `SaveMissionRequest.payload`).
- 문제:
  - 서버가 문서를 모르니 업로드용 `OrderedMission` 조립(구간 펼치기, do_jump 번호 변환, 측량 촬영 명령 감싸기)을 화면이 457줄로 한다(코드: `frontend/src/plan/plan_upload.ts`). 서버 규칙과 화면 규칙이 두 벌이다.
  - 문서 버전이 엇갈린다. 화면 문서는 2판인데 서버 행의 `schema_version` 기본값은 `"1"`이고 화면은 이 칸을 보내지 않는다(코드: `frontend/src/plan/saved_mission_storage.ts:15`, `backend/missions/mission_library/saved_mission.py:17`, `frontend/src/api/mission_library_api.ts` `createLibraryMission`).
- 개선:
  - `MissionPlan`을 `ops-mission`의 Rust 타입으로 정의하고 생성 TS 클라이언트로 화면에 준다(구조: 기술 스택 API 계약).
  - 구간을 기체 하나가 받을 `OrderedMission`으로 펼치는 일은 서버 한 곳에서 한다. 업로드(MIS-22)와 QGC 내보내기(MIS-21)가 같은 함수를 부른다.
  - 문서에 판 번호를 하나만 둔다. 옛 1판·2판 문서는 들여올 때 한 번 올려 새 revision으로 저장한다(옛 revision을 고쳐 쓰지 않는 지금 원칙 유지).
  - 계획에 소유자가 없다는 원칙(받을 기체는 업로드 때)은 그대로 둔다.

#### MIS-02 명령 편집
- 제품·위치: GCS > 계획 > 계획 패널, 영역 crate `ops-mission`(화면 `web/apps/gcs`)
- 사용자: 운용자
- 구분: 유지
- 우선순위: P0
- 현재: 명령 16종(이륙, 경유점, 선회 4종, 착륙, 귀환, 대기, 속도, 방위, ROI 지정·해제, 점프, 짐벌, 측량)을 팔레트로 넣고 상세 칸·인라인 숫자로 고친다. 고도 일괄 변경, 되돌리기·다시 하기(연속 입력 묶기), 저장 안 한 계획 초안 유지, 빈 계획 시작 화면, 공통 슬롯 좌표 명령 확인 창이 있다. 근거 `frontend/src/plan/MissionCommandPanel.tsx`, `PlanCommandList.tsx`, `PlanCommandPalette.tsx`, `mission_command_catalog.ts`, `plan_history.ts`, `plan_draft_storage.ts`, `PlanStartChoices.tsx`, `CommonSlotPositionDialog.tsx`.
- 문제: 없음
- 개선:
  - 동작은 그대로 옮긴다. 명령 카탈로그(어떤 명령이 어떤 칸을 쓰는지)는 MIS-01의 Rust 타입에서 생성해 화면과 서버가 한 벌을 쓴다.
  - 되돌리기는 지금처럼 명령 슬롯만 대상으로 하고 이름·그룹·지오펜스는 건드리지 않는다(펜스는 서버에 등록된 값이라 되돌리면 어긋난다, 코드: `plan_history.ts`).

#### MIS-03 지도 그리기·수정
- 제품·위치: GCS > 계획 > 지도, 영역 crate `ops-mission`(화면 `web/packages/map`)
- 사용자: 운용자
- 구분: 유지
- 우선순위: P0
- 현재: 지도 도구(선택, 경유점, 측량, 선회, 지오펜스), 점 끌기, 구간 사이 점 넣기, 여러 점 선택, 지도·점 우클릭 메뉴, 단축키, 지도 핀 번호와 목록 번호 통일, 기체 위치 표시. 근거 `PlanScreen.tsx`, `PlanMapToolbar.tsx`, `use_plan_draw_tools.ts`, `use_plan_modify_tools.ts`, `use_plan_leg_insert.ts`, `use_plan_multi_select.ts`, `PlanMapContextMenu.tsx`, `PlanPointContextMenu.tsx`.
- 문제: 없음. 번호 불일치(이슈 #658), 측량 격자 점 번호 없음(이슈 #654), 긴 구간 이름(이슈 #644)은 고쳐진 상태라 회귀 시험으로 옮긴다.
- 개선: 그대로. 지도 부품은 공용 `web/packages/map`으로 옮겨 운용 지도와 같은 배경지도·좌표 변환을 쓴다(구조: 저장소 구조).

#### MIS-04 계획 검사
- 제품·위치: GCS > 계획 > 검사 줄, 업로드 창. 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `POST /api/v1/missions/validate`가 `OrderedMission`을 받아 단계 순서, 끝 뒤 단계, do_jump 범위, 고도 기준, 좌표계, 지오펜스 통과를 본다. 계획 화면은 이 연산을 부르지 않고 같은 검사를 화면에서 따로 한다(코드: `frontend/src/plan/mission_command_validation.ts`, `PlanCheckSummary.tsx`).
- 문제:
  - 검사가 두 벌이라 갈린다. 이륙이 맨 앞인지, 복귀·착륙으로 끝나는지는 화면에만 있고 서버에는 없다(이슈 #649, 코드: `backend/missions/mission_definition/ordered_mission_validation.py`).
  - 상한 750도 두 곳에 따로 적혀 있다(코드: `ordered_mission_schema.py:14`, `mission_command_validation.ts:16`).
  - 서버 검사 결과가 한국어 문장 목록이라 화면이 사유를 갈라 그릴 수 없다(코드: `ordered_mission_validation.py` `errors.append(f"...")`).
  - 화면에서 부르는 곳이 없다(코드: `frontend/src/` 검색 결과 호출자 없음).
- 개선:
  - 검사는 서버 한 곳에 둔다. 입력은 `MissionPlan` 전체이고, 결과는 `{code, slot, step_index, params}` 목록이다. 코드는 닫힌 enum으로 OpenAPI에 나온다(구조: 기술 스택 API 계약).
  - 화면은 편집이 멈추면 한 번 부르고 결과를 검사 줄과 명령 줄에 그린다. 화면 쪽 검사 코드는 지운다.
  - 이륙 맨 앞, 끝 명령 필수(이슈 #649) 규칙을 서버 검사에 넣는다. 업로드(MIS-22)도 같은 검사를 지난다.
  - 검사 줄의 통과 문구는 지금처럼 실제로 돈 검사만 적는다(원칙: PRODUCT.md 3 상태는 정직하게).
- 안전: 부록 A 6(지오펜스 판정과 같은 펜스 자료를 쓴다)

#### MIS-05 펌웨어별 임무 능력
- 제품·위치: GCS > 계획 > 명령 줄 배지, 업로드 창 기체 표. 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `GET /api/v1/missions/firmware-support`가 펌웨어별 지원 명령 표를, `GET /api/v1/vehicles/{vehicle_id}/missions/capability`가 그 기체의 펌웨어·지원 명령·프레임을 준다. 편집기는 "PX4 미지원" 배지만 달고 막지 않으며, 막는 것은 업로드 창이다(코드: `frontend/src/plan/mission_firmware_support.tsx`, `mission_capability.ts`, `use_plan_upload.ts`). 펌웨어를 모르면 409 `profile_unresolved`.
- 문제: 펌웨어 지원 표는 GCS 판에 묶여 실행 중 바뀌지 않는데(코드: `mission_firmware_support.tsx` 주석) 화면이 API로 받아 오고, 못 받으면 "펌웨어 지원을 검사했다"고 말할 수 없는 상태가 생긴다.
- 개선:
  - 펌웨어 지원 표는 생성 클라이언트에 상수로 싣는다. 화면이 못 받은 상태가 없어진다. 연산은 지운다.
  - 기체별 능력 조회는 유지하고, 펌웨어 미확인은 닫힌 오류 코드로 돌려준다.
  - allowlist가 fail closed라는 규칙(PX4에 DO_JUMP·CONDITION_YAW 등 금지)은 그대로 둔다.
- 안전: 부록 A 7(펌웨어 모르면 거부), 24

#### MIS-06 고도 그래프
- 제품·위치: GCS > 계획 > 고도 그래프, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 유지
- 우선순위: P0
- 현재: 명령마다 home 상대 고도와 지면선(DEM 표고 − home 표고), 지형 여유를 그린다. 지면을 모르는 점이 하나라도 있으면 지면과 여유를 통째로 비운다. 그래프에서 고도를 끌어 고친다. 지형은 MIS-27 여러 점 조회를 쓴다. 근거 `PlanAltitudeProfile.tsx`, `plan_altitude_profile.ts`, `use_plan_profile_terrain.ts`.
- 문제: 지형이 없는 곳에서 조회가 내려받기를 60초쯤 기다려 요청이 쌓일 수 있었다(이슈 #639). 화면은 점을 멈춘 뒤 한 번만 묻게 막아 두었다.
- 개선:
  - 동작은 그대로. 지형 조회 지연은 MIS-27에서 원천을 고쳐 해결한다.
  - 모르는 지면을 0으로 채우지 않는 규칙을 시험으로 고정한다(원칙: PRODUCT.md 3 상태는 정직하게).

#### MIS-07 3D 보기
- 제품·위치: GCS > 계획 > 3D 보기, 영역 crate `ops-mission`(화면 `web/packages/scene3d`)
- 사용자: 운용자
- 구분: 유지
- 우선순위: P1
- 현재: 계획 경로, 기체 home, 구간 이격 표시를 지형 표면 위에 그린다. 표면은 MIS-28 격자를 쓴다. 근거 `PlanScene3D.tsx`, `plan_scene_3d.ts`, `plan_scene_3d_layers.ts`, `use_plan_terrain_grid.ts`, 이슈 #632, #640.
- 문제: 없음
- 개선: 그대로. three.js 공용 부품은 `web/packages/scene3d`로 옮겨 검토 3D와 같이 쓴다(구조: 저장소 구조). 들여온 월드 패키지(MIS-29)가 있으면 장애물도 같이 그린다.

#### MIS-08 계획 화면 지오펜스 편집
- 제품·위치: GCS > 계획 > 지오펜스 탭, 영역 crate `ops-vehicle`(펜스 API는 OPS 담당)
- 사용자: 운용자
- 구분: 유지
- 우선순위: P0
- 현재: 포함·제외 폴리곤을 그리고 기체별로 할당해 서버 펜스로 등록한다. 업로드 창에서 기체 온보드 펜스로 올리며 침범 시 행동은 매번 운용자가 고른다. 펜스는 초안·되돌리기에서 빠진다. 근거 `PlanGeofenceSection.tsx`, `PlanFenceUploadSection.tsx`, `use_plan_fences.ts`, `use_plan_fence_upload.ts`, `onboard_fence_status_store.ts`, `docs/core/contracts.md` 펜스 항목.
- 문제: 기체의 지금 펜스 상태는 서버가 답하지 않아 화면이 이 세션에서 한 일만 기억한다(코드: `onboard_fence_status_store.ts` 주석).
- 개선:
  - 편집 화면은 그대로 옮긴다. 펜스 API와 온보드 펜스 상태는 OPS 명세를 따른다.
  - 온보드 펜스 업로드 결과를 서버 기록으로 남기도록 OPS에 요청한다. 그러면 화면 새로고침 뒤에도 "올렸음·켰음·다시 읽은 값 다름"을 정직하게 보여 줄 수 있다(원칙: PRODUCT.md 3 상태는 정직하게).
- 안전: 부록 A 6

### 자동 계획

#### MIS-09 면적 측량 계획
- 제품·위치: GCS > 계획 > 측량 명령, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `POST /api/v1/missions/plan`이 측량 폴리곤과 측량 조건(목표 GSD, 카메라, 겹침)으로 격자 경로를 만들고, 요청하면 지형(DEM/DSM, 여유 고도)을 적용한다. 결과에 측량 의도(`survey`: 줄 범위, 촬영 간격, 카메라)를 싣는다. 화면은 `area_survey`만 부른다(코드: `frontend/src/plan/plan_survey.ts`, `use_plan_survey.ts`).
- 문제:
  - 서버 템플릿 6종 중 `waypoint_route`, `takeoff_route_rtl`, `takeoff_route_land`, `orbit`, `corridor_survey`는 화면 호출자가 없다(코드: `backend/missions/mission_application/mission_planning_orchestrator.py:39`, `frontend/src/plan/` 검색).
  - 오류가 문자열 코드와 한국어 문장이라 화면이 문장을 그대로 보인다(코드: `mission_service.py` `Error("invalid_template", ...)`).
- 개선:
  - 측량 계획기는 그대로 옮기고 Python 출력 fixture(계획 경로, 지형 샘플)로 허용오차 비교한다(구조: 동등성 확인).
  - `waypoint_route`, `takeoff_route_*`, `orbit` 템플릿은 폐기한다. 편집기(MIS-02)가 같은 일을 하고 부르는 곳이 없다.
  - `corridor_survey`는 계획기와 시험(`tests/missions/test_corridor.py`)이 있으나 화면이 없다. 순찰이 주 사업이 되어(사용자, 2026-12-09) 회랑 임무(MIS-41)로 옮긴다.
  - 측량 고도를 지형 기준으로 주면 촬영점마다 지면 위 고도가 같아진다. 펼치기는 지형 추종(MIS-35)이 한다. 경사지에서도 GSD가 고르다.
  - 오류는 닫힌 enum(`survey_area_invalid`, `terrain_coverage_incomplete` 등)과 인자로 돌려준다.
  - 측량 의도 규칙(의도가 바뀌면 싣지 않음, 줄 번호 범위)은 그대로 둔다(코드: `docs/core/contracts.md` 계획은 측량 의도를 싣는다).

#### MIS-10 분담 측량
- 제품·위치: GCS > 계획 > 측량 > 여러 대로 나누기, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 유지
- 우선순위: P1
- 현재: `POST /api/v1/missions/plan/shares`가 측량 구역을 면적이 같은 조각으로 자르고 조각마다 격자를 계획한다. 한 조각이라도 실패하면 전체 오류(`share_disjoint`, `share_too_thin`). 근거 `SurveyShareDialog.tsx`, `plan_survey_shares.ts`.
- 문제: 없음
- 개선: 그대로. 전부 아니면 전무 규칙을 시험으로 고정한다. 조각과 기체 짝은 지금처럼 업로드 때 정한다.

#### MIS-11 구간 이격 검사
- 제품·위치: GCS > 계획 > 이격 표시, 업로드 창 검사. 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `POST /api/v1/missions/plan/separation`이 구간 쌍마다 가장 가까운 수평·수직 거리와 지점, 충돌 여부를 준다. 지도·3D에 표시하고, 업로드 창은 충돌이 있으면 확인을 받는다. 같은 계산(`leg_separation`)을 재개 경로 판정(MIS-26)도 쓴다. 근거 `use_plan_separation.ts`, `PlanSeparationConflict.tsx`, `use_plan_upload_checks.ts`.
- 문제: 화면이 구간 점 목록을 직접 뽑아 보낸다. 측량은 서버 격자를 써야 하고 이착륙은 기체별 home이라 빼야 하는 규칙이 화면에 있다(코드: `frontend/src/plan/plan_separation.ts` 주석).
- 개선:
  - 입력을 `MissionPlan`으로 바꾸고 구간 경로 뽑기를 서버로 옮긴다(MIS-01과 같은 이유).
  - 최소 이격값과 시간 이격 예외(자동 측량 경계)는 그대로 둔다. 업로드 창은 시간 이격 계획의 접근도 숨기지 않고 확인을 받는다(코드: `docs/core/contracts.md` 경계의 시간 이격).

#### MIS-12 자동 측량 생성
- 제품·위치: GCS > 계획 > 자동 측량, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `POST /api/v1/fleet-survey/runs`로 기체 1~4대의 정사영상·3D·수색 측량을 실행으로 돌리고 `GET .../runs/{run_id}`로 진행·결과를, `POST .../cancel`로 취소한다. 결과는 기체별 경로·이동 층·이착륙 순서·이격·커버 검사, 또는 거절 `{code, params}`다. 한 번에 하나, 메모리에 최근 20개. 화면은 결과를 기체별 구간으로 바꿔 계획에 넣는다(이륙 직후 순항 속도 명령 포함). 근거 `backend/api/routers/fleet_survey.py`, `backend/missions/mission_application/fleet_survey_runs.py`, `FleetSurveySteps.tsx`, `fleet_survey_to_lanes.ts`.
- 문제:
  - 입력만으로 알 수 있는 거절(이착륙 자리 간격)이 지형 준비 약 90초 뒤에 나왔다(이슈 #438). 300 km 떨어진 이착륙 자리로 910분 계획이 나왔다(이슈 #436). 둘 다 고쳐졌으나 순서 규칙으로 고정되어 있지 않다.
  - 방향 후보 탐색이 피함 구역이 많으면 수 분 걸렸다(이슈 #560, #571). GIL을 피하려고 프로세스 풀을 쓴다(코드: `fleet_survey_runs.py` `_default_workers`).
  - 엔진이 카메라 한 종만 계산해서 기체마다 카메라가 다르면 생성할 수 없다(코드: `frontend/src/plan/fleet_survey_store.ts:105`).
- 개선:
  - 계산 순서를 입력 검사 → 지형 준비 → 탐색으로 고정하고, 입력만으로 판정되는 거절(대수, 간격, 거리, 고도 범위, 카메라)은 지형 준비 전에 낸다는 시험을 둔다.
  - 탐색은 rayon 풀과 레인별 세마포어로 돌린다(구조: 기술 스택 수치). 결과 계획은 Python fixture와 비교한다.
  - 실행 기록은 메모리 유지. 결과는 계획에 넣어 보관함에 저장하므로 따로 영속할 이유가 없다.
  - 진행은 폴링 대신 실행 상태 WS 메시지(생성 스키마)로 보낸다(구조: 기술 스택 WS 계약).
  - 장착 카메라를 따르는 규칙(이슈 #504)은 유지한다. 기체별 다른 카메라 계산은 P2로 둔다.
- 안전: 부록 C(`survey_camera_mismatch`는 업로드 때 다시 본다)

#### MIS-34 월드 캡처 임무
- 제품·위치: GCS > 계획 > 자동 측량(월드 캡처), 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 신규
- 우선순위: P0
- 현재: 자동 측량에 정사영상·3D·수색 종류가 있고, 사선 촬영 발자국 계산과 원형 임무 틀이 있다. 촬영 결과를 시뮬 월드로 쓰는 길은 없다 (코드: `backend/missions/mission_planning/oblique_camera_footprint.py`, `survey_profiles.py`, `mission_templates.py::make_orbit_mission`)
- 문제: Studio가 현장과 같은 월드를 만들려면 재구성에 맞는 촬영(연직과 여러 방향 사선, 구조물 둘레, 충분한 겹침, RTK 위치)이 필요하다. 지금 3D 측량은 정사영상 기준 겹침으로 짜여 있어 건물 벽면과 처마 아래가 비기 쉽다(추정) (구조: `docs/design/sim-to-real.md` 월드)
- 개선:
  - 3D 모델링 촬영의 목적은 Studio가 시뮬레이션할 sim-to-real 월드를 만드는 것이다(사용자, 2026-12-09). 따로 떼어 낸 사진측량 제품이 아니다. 흐름은 한 줄이다. 월드 캡처 임무 → 소티 아카이브(REC-23) → Studio 재구성(STU-24) → `WorldPackage` → GCS 들여오기(MIS-29).
  - 임무 하나가 현장 하나를 덮는다. 바탕은 면 패스다. 연직 격자 하나와 네 방향 사선 격자로 지형과 지면을 덮는다. 고도는 지형 기준으로 펼쳐(MIS-35) 경사지에서도 GSD가 고르다
  - 현장에 건물·구조물이 있으면 구조물 촬영(MIS-39)을 같은 임무에 더한다. 월드에 쓰이지 않는 촬영 종류(따로 도는 사선 격자, 벽면만 찍는 임무)는 두지 않는다
  - 촬영 설정을 계획에 싣는다. 카메라 모델(센서 크기, 초점 거리, 해상도), 트리거(거리 또는 시간 간격), 노출 권고(셔터 상한, ISO 상한). 겹침 목표는 재구성 기준으로 정한다
  - 재구성에 필요한 메타데이터가 소티에 실려야 한다. 사진마다 위치(RTK면 cm 수준)와 RTK 상태, 짐벌 자세, 시각, 노출 값. 위치와 자세는 동반 컴퓨터 촬영 기록에서, 노출 값은 사진 EXIF에서 온다. 계획은 이 묶음(촬영 명세)을 업로드 기록에 붙이고 소티 아카이브가 Studio로 옮긴다
  - 계획 결과에 촬영 품질 보고를 싣는다. 면 종류(지면, 지붕, 벽면)마다 GSD, 앞·옆 겹침, 한 지점을 본 사진 수, 빈 곳 다각형. 목표에 못 미치면 경고한다
  - 업로드 전에 RTK 고정 여부와 카메라·짐벌 능력을 검사한다. RTK가 없으면 막지 않고 "월드 정확도 낮음"으로 알린다
  - 지상 검사점 위치를 계획에 표시해 두고, 소티에 함께 기록한다. Studio 정확도 보고서(STU-52)가 이것을 쓴다
  - 결과 소티는 아카이브 내보내기(REC-23)로 Studio에 넘긴다. 착륙 뒤 현장 품질 분석(REC-29)이 같은 방문 안에 재촬영을 제안하고, 재촬영은 재촬영 요청과 승인(MIS-48)으로만 들어온다
  - 촬영 프로필 조합은 MIS-47이다
- 안전: 부록 C(업로드 관문은 다른 측량과 같다). 지형 추종을 쓰면 부록 C-7

#### MIS-39 월드 캡처 구조물 촬영
- 제품·위치: GCS > 계획 > 자동 측량(월드 캡처) > 구조물, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 신규
- 우선순위: P1
- 현재: 옛 자동 측량의 3D 종류는 정사영상 기준 겹침과 첫 방향에 직각인 이중 격자뿐이다(코드: `backend/missions/mission_planning/survey_cross_pass.py`). 구조물 둘레 촬영은 한 점 둘레 선회 틀 하나다. 반지름 30 m이고 촬영 명령이 없다(코드: `mission_templates.py::make_orbit_mission`).
- 문제:
  - 위에서만 찍으면 벽면과 처마 아래가 빈다(MIS-34 문제와 같다). 그 월드에서 벽 가까이 나는 시뮬은 실제와 다르다.
  - 건물마다 윤곽과 높이를 손으로 그리면 현장 준비가 길고 틀리기 쉽다(추정).
- 개선:
  - 건물 윤곽과 높이는 자료에서 먼저 가져온다. 원천 순서는 들여온 월드 패키지의 건물 층(MIS-29) → V-World 건물 층(MIS-36이 받아 둔 자료) → 운용자가 그린 윤곽과 높이다. 건물마다 원천을 적는다. 층수만 있으면 층 높이로 어림하고 "어림"으로 표시한다.
  - V-World 후보 층은 도로명주소 건물 `LT_C_SPBD`와 건축물정보 `LT_C_BLDGINFO`다(V-World 2D 데이터 목록, 2026-12-09 확인). 높이·층수 속성 이름은 받을 때 실제 응답으로 확정한다.
  - 건물마다 둘레 고리를 여러 고도에 둔다. 고리는 윤곽을 정한 거리만큼 바깥으로 부풀린 경로다. 높이를 나눠 고리마다 고도와 짐벌 각을 정하고, 벽면 GSD와 위아래 겹침 목표를 맞춘다. 맨 위 고리는 지붕을 비스듬히 본다. 기수는 건물 쪽을 본다.
  - 높거나 넓고 평평한 벽은 벽면 패스를 고를 수 있다. 벽에서 정한 거리의 세로 지그재그이고 짐벌은 수평이다. 기본은 끔이다.
  - 고리와 벽면 패스는 건물 윤곽에서 최소 거리, 이웃 건물 높이, 지형 ceiling(MIS-35)을 지킨다. 못 지키면 `structure_clearance_violation`으로 거부한다.
  - 고리마다 벽면 GSD와 겹침을 MIS-34 촬영 품질 보고에 더한다.
- 안전: 부록 C(MIS-34와 같다)

#### MIS-47 월드 캡처 프로필 조합
- 제품·위치: GCS > 계획 > 자동 측량(월드 캡처) > 프로필, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 신규
- 우선순위: P0
- 현재: 없음. 옛 3D 측량은 정사영상 기준 이중 격자 하나다(MIS-39 현재와 같다).
- 문제: 현장마다 필요한 촬영이 다르다. 넓은 지면은 연직과 사선, 건물은 고리, 경사지는 지형 추종이 필요하다. 프로필을 따로 짜면 같은 자리를 두 번 찍고 품질 보고가 프로필마다 갈린다.
- 개선:
  - 촬영 프로필은 여섯이다(사용자, 2026-12-09). 연직, 교차 격자, 다섯 방향 사선(연직 + 네 방향 사선 띠), 건물 고리(MIS-39), 지형 추종(MIS-35, 모든 프로필에 걸리는 조합 칸), 품질 유도 재방문(MIS-48이 승인한 요청). 한 현장 계획에서 조합한다.
  - 조합 순서는 연직 → 교차 → 사선 → 고리 → 재방문이다. 같은 자리의 촬영점은 하나로 합친다. 배터리 어림을 넘으면 소티를 나눈다.
  - 품질 보고는 프로필 합집합으로 센다. 면마다 어느 프로필이 시점을 보탰는지 적는다.
  - 고도에 고정 상한을 두지 않는다. 프로필은 GSD 목표에서 고도를 계산하고, 임무 안전 설정(MIS-38)의 고도 상한을 넘으면 계획 문제를 낸다. 승인 번호가 있으면 업로드가 받는다.
  - 다섯 방향 띠 촬영은 OpenFlyScan(Apache-2.0)의 방식을 참고한다.
- 안전: 부록 C(MIS-34와 같다). 고도 상한은 부록 C-9

#### MIS-48 재촬영 요청과 운용자 승인
- 제품·위치: GCS > 계획 > 재촬영 요청, 영역 crate `ops-mission`(형식은 `world-api`)
- 사용자: 운용자
- 구분: 신규
- 우선순위: P0
- 현재: 없음. 촬영 판정의 재점검 임무(REC-15)는 측량 판정 구역을 같은 면 패스로 다시 찍을 뿐이다.
- 문제: 월드 재구성에 모자란 자리(빈 곳, 시점 부족, 좁은 기선, 벽면, 얇은 구조)는 위치, 방향, 띠 단위로 다시 찍어야 한다. 분석기가 임무를 바로 만들면 공역, 지형, 펜스 검사를 건너뛸 수 있다.
- 개선:
  - 현장 품질 분석(REC-29)과 Studio(STU-59)는 같은 재촬영 요청 형식만 만든다. 요청은 대상마다 영역, 위치, 방향, 띠, 이유, 신뢰도를 싣고 언제나 제안이다. 비행할 수 있는 임무는 GCS만 만든다.
  - 요청을 임무로 바꾼 뒤 업로드와 같은 검사(지형 추종, 공역, 펜스, 구조물 여유, 안전 설정, 항목 상한)를 지난다. 지나지 못한 대상은 이유와 함께 빼고, 다른 대상의 검사는 건너뛰지 않는다.
  - 운용자가 승인해야 보관함에 들어간다. 승인은 운용자 권한이고 감사 기록에 남는다. 자동 업로드는 없다.
  - 고도 상한을 넘는 대상은 빼지 않고 승인 때 승인 번호를 받는다. 번호는 감사에 남는다(MIS-38).
  - 막는 공역에 걸린 대상은 빼고 승인 번호로 되살리지 않는다. 고도와 다른 이 비대칭은 의도다. 분석기 제안에 공역 차단 풀기를 섞지 않는다. 그 자리를 꼭 찍어야 하면 운용자가 보통 계획을 만들어 공역 승인 번호(MIS-37)로 올린다
  - 들어오는 길은 셋이다. 같은 GCS의 현장 분석기, 파일, 짝지은 Studio(PLT-09). 비행 중에는 분석, 제안, 승인까지만 하고 업로드는 착륙 뒤 같은 방문 안에서 한다(사용자 결정 2026-12-24).
- 안전: 부록 C 전부(업로드는 다른 임무와 같다)

#### MIS-13 도로 피함 구역
- 제품·위치: GCS > 계획 > 자동 측량 > 피함 구역, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P1
- 현재: `POST /api/v1/fleet-survey/road-zones`가 구역 안의 도로를 VWorld 도시계획 도로 면과 표준노드링크로 찾아 피함 구역 후보로 준다. AI를 부르지 않는다. 피함 구역은 금지가 아니라 지나는 길이에 비용을 더한다. 키가 없으면 409 `vworld_no_key`.
- 문제: 인터넷과 VWorld 키가 있어야만 된다. 현장 오프라인 운용에서 쓸 수 없다(원칙: PRODUCT.md 5 현장에서 혼자 끝남).
- 개선:
  - 들여온 월드 패키지(MIS-29)에 도로·장애물 층이 있으면 그것을 먼저 쓰고, 없을 때만 VWorld를 부른다. 결과의 `source`에 어느 자료인지 적는다.
  - 피함 구역은 금지가 아니고 금지는 지오펜스라는 구분은 그대로 둔다.

#### MIS-14 측량 도우미 대화
- 제품·위치: GCS > 계획 > 자동 측량 > AI 도우미, 영역 crate `assistant`(측량 사실 계산은 `ops-mission`)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P1
- 현재: `POST /api/v1/fleet-survey/assistant/turns`는 말을 폼 변경 제안·질문으로 바꾸고 적용은 화면이 한다. `.../summary`는 끝난 실행을 좌표 없이 요약하고 결과에 없는 숫자가 있으면 `null`이다. `.../revise`는 거절된 실행의 대안을 승인 대기로 낸다(고도 상한·배터리·속도를 올리는 대안은 버린다). LLM에 좌표를 주지 않는다. 근거 `fleet_survey.py`, `backend/missions/survey_assistant/`, `FleetSurveyChat.tsx`.
- 문제: LLM을 부르는 코드가 임무 모듈 안에 있다. 아키텍처는 도우미를 LLM을 부르는 유일한 영역으로 두고, 다른 영역은 공개 서비스 함수로 부르게 한다(구조: 영역과 소유 데이터). 지금은 `missions`가 `assistant.claude_code_session`을 import한다(코드: `backend/api/routers/fleet_survey.py` import).
- 개선:
  - 세 연산을 `assistant` crate의 측량 도구로 옮긴다. 폼 칸 정의·범위·품질 하한 검사와 요약 사실 추출(좌표 제거)은 `ops-mission`의 순수 함수로 공개하고 도우미가 부른다.
  - 운용은 도우미를 모른다는 의존 규칙을 지킨다(구조: 의존 규칙).
  - 도우미가 막혀도 생성(MIS-12)은 그대로 된다는 규칙, 숫자 대조, 승인 대기 규칙은 그대로 둔다(원칙: PRODUCT.md 2 안전이 편의보다 앞섬).

#### MIS-15 지도로 찾기
- 제품·위치: GCS > 계획 > 자동 측량 > 지도로 찾기, 영역 crate `assistant`(이미지 생성은 `ops-mission`)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P2
- 현재: `POST /api/v1/fleet-survey/assistant/region-proposals`는 위성 이미지에서 측량 구역을, `.../zone-proposals`는 피할 구역을 픽셀로 받아 GCS가 경위도로 바꾸고 도로 자료에 붙인다. 관리자 동의(MIS-16)가 없으면 403이고 이미지를 만들지도 않는다. 결과는 운용자가 하나씩 승인해야 들어간다.
- 문제:
  - MIS-14와 같은 영역 위치 문제.
  - 픽셀 좌표가 문구에 새어 나온 적이 있다(이슈 #437).
- 개선:
  - `assistant` crate로 옮기고 위성 스냅샷 그리기와 픽셀→경위도 변환·검사는 `ops-mission` 순수 함수로 둔다.
  - 도우미 출력에서 좌표·픽셀 숫자를 거르는 시험을 둔다(이슈 #437 회귀).
  - 동의 없으면 이미지를 만들지 않는 규칙은 그대로 둔다.

#### MIS-16 외부 AI 이미지 전송 동의
- 제품·위치: GCS > 설정 > AI 도우미, 영역 crate `assistant`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P1
- 현재: `GET`·`PUT /api/v1/fleet-survey/assistant/settings`로 위성 이미지를 외부 AI에 보낼지 정한다. 기본 끔, 쓰기는 관리자. 부팅 설정 파일에 저장한다.
- 문제: 도우미 전체 설정(`/api/v1/assistant/settings`)과 따로 자동 측량 경로 아래에 있다. 설정 화면 카드는 두 경로를 섞어 부른다(코드: `frontend/src/setup/assistant_settings_card.tsx:9`).
- 개선: 도우미 설정의 한 칸으로 합친다. 저장은 `gcs.db` 설정 표로 옮긴다(구조: 저장소). 기본 끔과 관리자 전용 쓰기는 그대로 둔다.

#### MIS-17 AI 연결 관리 (자동 측량 경로)
- 제품·위치: GCS > 설정 > AI 도우미, 영역 crate `assistant`
- 사용자: 관리자
- 구분: 폐기
- 우선순위: P1
- 현재: `GET .../assistant/status`(CLI 설치·로그인 상태), `POST .../test`(연결 시험), `POST .../login`(GCS PC에서만), `POST .../logout`이 모두 `/api/v1/fleet-survey/assistant/` 아래에 있다. 실제 쓰는 곳은 설정의 AI 도우미 카드다(코드: `frontend/src/setup/assistant_settings_card.tsx`).
- 문제: 같은 Claude CLI 연결을 GCS 도우미와 같이 쓰는데(코드: `docs/core/contracts.md` 대기열은 GCS AI 도우미와 같이 쓴다) 경로만 자동 측량 아래에 있다.
- 개선: 이 경로들은 폐기하고 같은 기능을 PLT 담당 도우미 연결 관리로 옮긴다. 로그인은 GCS PC 화면에서만 한다는 규칙(`assistant_not_local`)은 거기서 유지한다.

### 임무 보관함

#### MIS-18 임무 보관함 저장·수정
- 제품·위치: GCS > 계획 > 왼쪽 보관함 목록, 저장 창. 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `GET /api/v1/mission-library`가 목록을, `POST`가 새 임무를(키 중복 409), `PUT .../{key}`가 내용 수정을 새 revision으로 쌓는다. revision은 불변이고 payload 해시는 RFC 8785 바이트로 계산한다. 목록은 그룹·검색·정렬·썸네일을 보여 준다. 도우미 재점검 임무 카드가 `POST`를 쓴다. 근거 `backend/api/routers/mission_library.py`, `backend/missions/adapters/postgres_mission_library_store.py`, `MissionLibraryTree.tsx`, `mission_library_source.ts`, `PlanSavePopover.tsx`.
- 문제:
  - 저장소 모드가 셋이다(서버 DB, DB 없음이면 브라우저 localStorage, DB 장애면 쓰기 안 함). 화면은 열 때 정본을 고르고 localStorage를 서버로 한 번 옮기는 코드까지 있다(코드: `frontend/src/plan/mission_library_source.ts`, `mission_library.py` 501 `storage_disabled`, `docs/core/contracts.md` 저장 미션 보관함의 정본).
  - `PUT`에 기준 revision이 없어 두 화면이 같은 임무를 고치면 나중 저장이 앞 저장을 조용히 덮는다(코드: `mission_library.py` `ReviseMissionRequest`).
  - 서버가 payload를 해석하지 않아 잘못된 문서도 저장된다(MIS-01).
- 개선:
  - SQLite가 늘 있으므로 localStorage 모드, `storage_disabled`, `not_installed` 분기, 로컬→서버 이관 코드를 폐기한다(구조: 저장소, 사라지는 것).
  - `PUT`에 `base_revision`을 받고 현재 revision과 다르면 409 `revision_conflict`와 현재 revision을 돌려준다. 화면은 "다른 곳에서 먼저 고쳤습니다"와 다시 불러오기·새 이름으로 저장을 보인다.
  - 저장 때 MIS-01 타입으로 검사하고 잘못된 문서는 422로 거절한다.
  - revision 불변, 해시, soft delete, 새 항목과 갱신을 이름으로 가르는 화면 규칙은 그대로 둔다.

#### MIS-19 보관함 정리
- 제품·위치: GCS > 계획 > 보관함 목록 메뉴, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `PATCH /api/v1/mission-library/{key}`가 이름·그룹을 고치고(새 revision 없음, 둘 다 없으면 422), `DELETE`가 soft delete한다(revision은 남는다). 화면에 복제·그룹 이동이 있다(코드: `saved_mission_storage.ts` `duplicateSavedMission`, `moveSavedMissionToGroup`).
- 문제: `PATCH`가 이름과 그룹을 따로 두 번 써서 하나만 바뀐 채 실패할 수 있다(코드: `mission_library.py` `update_mission`의 `rename` 뒤 `set_group`).
- 개선:
  - 이름·그룹 변경을 한 트랜잭션으로 묶는다(SQLite writer actor 한 번의 쓰기, 구조: 저장소).
  - 삭제는 운용자 확인을 받고, 기체에 올라간 적 있는 임무면 그 사실을 확인 창에 적는다(기록은 남고 목록에서만 빠진다).

#### MIS-20 임무 이력 보기·되돌리기
- 제품·위치: GCS > 계획 > 보관함 > 이력, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 신규
- 우선순위: P2
- 현재: 없음. revision은 쌓이지만 이를 읽는 API와 화면이 없다(코드: `postgres_mission_library_store.py` `mission_revisions`, 라우터에 목록 연산 없음).
- 문제: 어느 revision이 어느 기체에 올라갔는지 기록은 있으나(업로드 계보) 운용자가 보관함에서 확인하거나 옛 내용으로 돌아갈 수 없다. 기록이 있는데 보이지 않는다(원칙: PRODUCT.md 1 전달력이 먼저).
- 개선: 임무별 revision 목록(시각, 저장한 사람, 올린 기체)과 특정 revision 불러오기를 둔다. 되돌리기는 옛 revision 내용을 새 revision으로 쌓는다(불변 원칙 유지).

#### MIS-21 파일 내보내기·가져오기
- 제품·위치: GCS > 계획 > 보관함 메뉴, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P1
- 현재: 보관함 임무를 `dx-sky-gcs.saved-missions` JSON으로 내보내고 가져온다(이름 겹치면 `(2)`). 계획 또는 구간 하나를 QGroundControl `.plan`으로 내보낸다. 모두 화면에서 만든다. 근거 `saved_mission_storage.ts` `exportSavedMissions`·`importSavedMissions`, `qgc_plan_export.ts`.
- 문제: QGC 내보내기가 업로드와 같은 구간 펼치기를 화면에서 다시 한다(코드: `plan_upload.ts:361` 주석 "업로드와 QGC 내보내기가 같은 목록을 쓴다").
- 개선:
  - 내보내기·가져오기를 서버 연산으로 옮겨 MIS-01 타입 검사와 판 올림을 한 곳에서 한다. QGC `.plan`은 MIS-22와 같은 펼치기 결과를 쓴다.
  - 저장 임무 파일 형식을 Studio World 시나리오의 임무 입력으로 정한다. 운용자가 만든 임무를 엔지니어가 시뮬 시나리오로 그대로 돌릴 수 있다(구조: 제품 사이의 흐름, 영역과 소유 데이터 월드).

### 기체 임무 연동

#### MIS-22 기체 임무 업로드
- 제품·위치: GCS > 계획 > 기체에 업로드 창, 영역 crate `ops-mission`(관문 조립 `apps/simi-gcs`)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `PUT /api/v1/vehicles/{vehicle_id}/missions/upload`가 `OrderedMission`을 받아 측량 의도 대조(어긋나면 의도만 뺌), 펌웨어 allowlist 직렬화, 카메라 대조, 촬영 능력·PX4 트리거 파라미터 확인, 인코딩, 전송을 한다. 성공하면 이착륙 순서를 풀고 업로드 기록을 남긴다. ArduPilot 실패는 `partialMissionMayRemain`. 업로드는 저장만 하고 arm·시작을 붙이지 않는다. 업로드 창은 구간마다 받을 기체를 고르고 이격·구간 기체·복귀 고도 검사 확인을 받은 뒤 한 대씩 올리고 대조한다. 근거 `backend/api/routers/vehicle_missions.py`, `PlanUploadDialog.tsx`, `PlanUploadVehicleTable.tsx`, `use_plan_upload.ts`, `use_plan_upload_checks.ts`, `plan_return_altitude.ts`.
- 문제:
  - 날고 있는 기체(상태 `Flying`·`Returning`)에 올리지 않는 규칙이 화면에만 있다. 서버는 비행 여부를 보지 않는다(코드: `frontend/src/plan/use_plan_upload.ts:110` `isAirborne`, `vehicle_missions.py` `upload_vehicle_mission`).
  - 보관함에서 불러와 고친 계획은 화면만 막는다(코드: `frontend/src/plan/plan_provenance.ts`). 서버는 `mission_id`만 받고 그 순간의 현재 revision을 부모로 삼으므로 실제로 올린 내용과 계보의 revision이 다를 수 있다(코드: `docs/core/contracts.md` 부모는 서버가 찾는다).
  - 업로드 기록(대조·재개·지도 항적에 쓰는 wire 항목)이 메모리에만 있어 GCS를 다시 켜면 사라진다(코드: `backend/missions/uploaded_mission_log.py:44`).
  - 업로드 기록 저장 실패를 로그로만 남긴다(코드: `vehicle_missions.py` `record_upload`).
  - 오류가 문자열 코드와 `validationErrors` 문장 목록이다.
- 개선:
  - 요청을 `{library_key, revision, lane_id}`로 바꾼다. 서버가 그 revision을 읽어 구간을 펼친다. 계보가 정확해지고 화면의 출처 판정 코드가 줄어든다. 저장 안 한 계획은 지금처럼 올리기 전에 저장하게 한다.
  - 서버가 비행 중 업로드를 거부한다(`vehicle_airborne`). 비행 중 판정은 기체 actor의 공용 판정 하나를 쓴다(부록 A 1의 armed이고 alt > 1 m, 3 s 신선도는 부록 A 2). 시동 걸린 채 땅에 있는 기체는 지금처럼 막지 않는다. 화면의 `isAirborne`은 표시용으로만 남긴다.
  - 업로드 기록은 wire 항목까지 `gcs.db`에 저장한다. 기록을 못 쓰면 업로드 응답에 `record_failed`를 실어 화면이 알린다(원칙: PRODUCT.md 3 상태는 정직하게).
  - 같은 기체의 업로드·대조·지우기·재개는 기체 actor의 임무 거래 하나로 묶는다. 중복은 기다리지 않고 `mission_busy`로 거절한다(구조: 실시간 코어, 부록 A-17 결정).
  - 부록 C 관문 넷은 그대로 조립 코드에 두고 하나하나 시험 이름으로 만든다. 카메라를 알 수 없으면 막지 않는 규칙도 그대로다.
  - 업로드 창의 이격·구간 기체·복귀 고도 확인, 실패한 한 대만 다시 올리기, 여러 대 이착륙 순서 등록은 그대로 옮긴다.
- 안전: 부록 A 1, 2, 7, 15, 16, 17, 24. 부록 C 전부

#### MIS-23 올린 임무 조회
- 제품·위치: GCS > 운용 지도 임무 항적, 업로드 결과. 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `GET /api/v1/vehicles/{vehicle_id}/mission`이 마지막으로 올린 임무(revision, 펌웨어, 항목, home 항목 표시)를 준다. 없으면 404 `no_uploaded_mission`. 근거 `vehicle_missions.py`, `frontend/src/fleet/use_vehicle_mission_track.ts`, `PlanUploadResult.tsx`.
- 문제: 메모리 기록이라 GCS 재시작 뒤에는 기체에 임무가 있어도 지도에 항적이 사라진다(코드: `uploaded_mission_log.py:44`).
- 개선: MIS-22의 영속 기록에서 읽는다. 응답에 업로드 시각과 마지막 대조 결과(MIS-24)를 같이 실어 "올렸음"과 "확인됨"을 구분해 보이게 한다.

#### MIS-24 기체 임무 대조·읽어 오기
- 제품·위치: GCS > 계획 > 업로드 결과, 운용 > 기체 카드. 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `GET .../missions/verify`가 기체에서 임무를 다시 받아 올린 기록과 항목별로 비교한다. 되받지 못하면 실패가 아니라 미확인이다. `GET .../missions/download`는 기체 임무를 받아 펌웨어 코덱으로 풀고, 못 풀면 원시 항목을 준다. 화면은 download를 부르지 않는다(코드: `frontend/src/` 검색 결과 호출자 없음).
- 문제:
  - GCS 재시작 뒤에는 대조 기준이 없어 verify가 404다(MIS-22의 메모리 기록 문제).
  - 기체에 실제로 무엇이 실려 있는지 볼 화면이 없다. 재개(MIS-26)가 기록 없는 경우 "FC 임무를 그대로 믿기" 확인을 받는데, 운용자는 그 임무를 볼 수 없다(코드: `mission_resume.py` `confirm_unverified`).
  - 임무 항목 하나가 유실되면 전체 실패이고 재전송이 없다는 지적이 있었다(이슈 #77).
- 개선:
  - 두 연산을 기능 하나로 합친다. 읽어 오기 결과를 지도에 겹쳐 보여 주고, 기록이 있으면 차이를 표시한다.
  - 대조 기준은 영속 기록을 쓴다.
  - 임무 받기 프로토콜의 항목 재요청·시간 초과 규칙은 Rust 링크 태스크에서 SITL 왕복 시나리오(`tests/e2e/test_mission_roundtrip.py`, `test_mission_busy.py`)로 확인한다(구조: 동등성 확인).
- 안전: 부록 A 17, 24

#### MIS-25 기체 임무 지우기
- 제품·위치: GCS > 계획 > 업로드 결과 메뉴, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `DELETE /api/v1/vehicles/{vehicle_id}/missions`가 기체 임무를 지우고 업로드 기록을 잊는다. 도우미는 이 경로를 쓸 수 없다(코드: `backend/assistant/assistant_forbidden_routes.py:25`).
- 문제: 비행 여부를 보지 않는다. 임무 비행 중에도 지울 수 있다(코드: `vehicle_missions.py` `clear_vehicle_mission`).
- 개선:
  - 비행 중(MIS-22와 같은 정의)이면 서버가 거부한다. 지상에서는 확인 창을 받는다.
  - 지운 사실을 감사와 업로드 기록에 남기고 기록을 지우지 않는다(무엇이 언제 지워졌는지 답할 수 있게).
- 안전: 부록 A 17

#### MIS-26 임무 재개
- 제품·위치: GCS > 운용 > 기체 카드 > 임무 재개 창, 영역 crate `ops-mission`(명령은 `ops-vehicle` actor)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `GET .../mission/resume`이 기체 임무를 받아 올린 기록과 대조하고 재개 항목·막힌 이유를 판정한다(끝난 임무 막음, 다른 비행 기체와 재개 직선 이격, 기록 없으면 확인 필요). `POST`가 운용자가 본 항목과 다시 판정한 항목이 같을 때만 set_current → 필요하면 MISSION 모드 → arm → mission_start를 명령 디스패처로 보낸다. 한 단계라도 거절되면 멈추고 되돌리지 않는다. PX4만 된다. 근거 `backend/api/routers/mission_resume.py`, `frontend/src/fleet/MissionResumeDialog.tsx`, 결정서 `docs/decisions/2026-10-27_operation_records_and_mission_resume.md`.
- 문제:
  - 겹친 재개를 라우터 안 집합으로 막고, arm 확인을 50 ms 폴링으로 기다린다(코드: `mission_resume.py` `in_flight`, `wait_armed`).
  - 업로드 기록이 메모리라 재시작 뒤에는 늘 미확인 확인이 필요하다(MIS-22).
  - ArduPilot 재개는 SITL로 확인하지 않아 막혀 있다(코드: `mission_resume.py` R13 주석).
  - 다른 기체가 날고 있는데 그 기체 임무 기록이 없으면 판정할 수 없어 막는다(`resume_neighbour_unknown`). 재시작 뒤에는 이것도 늘 걸린다.
- 개선:
  - 재개 순서를 기체 actor의 시퀀서로 옮긴다. 겹침은 actor 하나가 막고, arm 확인은 `watch::changed()`로 기다린다(구조: 실시간 코어).
  - 영속 업로드 기록으로 재시작 뒤에도 대조와 이웃 판정이 된다.
  - 판정 규칙(운용자가 본 값과 다르면 보내지 않음, 끝난 임무 막음, 이웃 경로 모르면 막음, 실패 시 되돌리지 않음)은 그대로 두고 시험으로 고정한다.
  - ArduPilot 재개는 SITL 시나리오로 GUIDED·arm·이륙·시작 순서를 확인한 뒤 P2로 연다.
- 안전: 부록 A 7, 11, 17, 22

### 지형

#### MIS-27 지형 표고 조회
- 제품·위치: GCS > 계획 고도 그래프, 시뮬 Home 고도, 운용 지도 점 표고. 영역 crate `ops-mission`(래스터 읽기 `simi-geo`)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `GET /api/v1/terrain/elevation`(한 점)과 `POST /api/v1/terrain/elevations`(최대 500점, 한 점이라도 못 덮으면 전체 오류)가 표고와 자료 정보(dataset, DEM/DSM, 수직 datum, 해상도)를 준다. 받은 타일이 없으면 Copernicus GLO-30을 내려받는다. 못 덮으면 0으로 채우지 않고 오류다. 근거 `backend/api/routers/missions.py`, `backend/missions/terrain/`, `docs/core/contracts.md` 한 점 표고.
- 문제:
  - 인터넷 없는 곳에서 GLO-30 내려받기를 60초쯤 기다린 뒤 실패했다(이슈 #639).
  - 같은 타일을 동시에 받다 `.part` 파일이 부딪혔다(이슈 #533).
  - 오프라인 지형 패키지 내보내기·들여오기 코드가 있으나 부르는 곳이 시험뿐이다(코드: `backend/missions/terrain/terrain_package.py`, 시험: `tests/missions/test_terrain_package.py`). 현장에서 지형을 미리 넣을 길이 없다(원칙: PRODUCT.md 5 현장에서 혼자 끝남).
- 개선:
  - 타일 내려받기는 타일별 단일 비행으로 한다. 같은 타일을 기다리는 요청은 한 결과를 나눠 받는다.
  - 원천 순서: 들여온 월드 패키지 지형(MIS-29) → 받아 둔 타일 → 온라인 GLO-30. 온라인 시도는 짧은 상한을 두고, 오프라인이면 바로 `terrain_offline`을 돌려준다.
  - GLO-30 온라인 폴백 유지 여부는 아키텍처 열린 질문이다. 유지하더라도 설정에서 끌 수 있게 한다.
  - 0으로 채우지 않는 규칙과 DEM/DSM·datum을 섞지 않는 규칙은 그대로 둔다(코드: `terrain_catalog.py` 주석).

#### MIS-28 지형 표면 격자
- 제품·위치: GCS > 계획 > 3D 보기, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 유지
- 우선순위: P1
- 현재: `GET /api/v1/terrain/grid`가 위경도 범위 하나(한 변 0.25° 이하, 격자 2~192)를 DSM 격자로 준다. nodata는 `null`. 새 타일 수집은 8초까지 기다린다. 근거 `backend/api/routers/terrain_grid.py`.
- 문제: 없음
- 개선: 그대로. MIS-27과 같은 원천 순서와 단일 비행 내려받기를 쓴다. 소티 3D 표면(REC 담당)과 같은 격자 함수를 `simi-geo`에서 같이 쓴다.

#### MIS-29 지형·월드 패키지 들여오기
- 제품·위치: GCS > 설정 > 지도·지형, 영역 crate `ops-mission`(형식은 `world-api`)
- 사용자: 관리자
- 구분: 신규
- 우선순위: P1
- 현재: 없음. 지형 패키지 코드(manifest·체크섬 검사, 하나라도 어긋나면 전체 거부)는 있으나 화면·API가 없다(코드: `terrain_package.py`).
- 문제: 현장 PC가 오프라인이면 처음 가는 지역의 지형을 얻을 길이 없다. 그러면 지형 추종 계획, 고도 그래프 지면선, 3D 표면이 모두 빈다(원칙: PRODUCT.md 5 현장에서 혼자 끝남).
- 개선:
  - Studio World가 만든 `WorldPackage`(지형 래스터, 장애물 형상, 도로 층)를 파일로 들여온다. USB로 옮길 수 있다(구조: 제품 사이의 흐름, 영역과 소유 데이터 월드).
  - 들여올 때 manifest·체크섬을 검사하고 어긋나면 전체를 거부한다(지금 지형 패키지 규칙).
  - 들여온 지형은 MIS-27·28의 첫 원천, 장애물은 MIS-07 3D와 MIS-04 검사(경로가 장애물 높이보다 낮은지)의 입력, 도로 층은 MIS-13의 입력이 된다.
  - 패키지 목록·범위·용량 표시와 지우기를 둔다.

### 배경지도

#### MIS-30 배경지도 상태와 타일
- 제품·위치: GCS > 모든 지도(운용, 계획, 검토 3D), 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `GET /api/v1/basemap`이 받아 둔 타일 상태·지역·줌 범위와 VWorld 온라인 레이어(기본, 야간, 위성) 주소를 준다. `GET /api/v1/basemap/tiles/{z}/{x}/{y}`는 `basemap.mbtiles`에서 타일을 로그인 없이 준다. 없는 타일은 404(빈 이미지로 바다와 헷갈리지 않게). 화면은 받아 둔 타일 위에 온라인 타일을 겹치고 받아 둔 범위 밖이면 알린다. 근거 `backend/api/routers/basemap.py`, `frontend/src/api/basemap_api.ts`, `frontend/src/map/use_basemap_layer.ts`, `BasemapNotice`.
- 문제: 타일만 로그인 없이 열려 있다(코드: `basemap.py` 머리 주석). 지금 로그인은 Bearer 토큰이라 지도 이미지 요청에 싣기 어렵다(추정). 새 구조는 같은 출처 쿠키 하나로 인증하므로 이 예외를 둘 이유가 없다(구조: 프로세스와 배포).
- 개선:
  - 타일 요청도 세션 쿠키로 인증한다. 데스크톱 셸과 브라우저 모두 같은 출처라 화면 변경이 없다.
  - MBTiles 형식과 `gcs_regions` 표는 그대로 보존한다(코드: `docs/research/findings.md` 보존할 파일 형식).
  - 오프라인일 때 온라인 레이어가 실패하면 받아 둔 타일만 쓰고 그 사실을 지도에 적는다(원칙: PRODUCT.md 3 상태는 정직하게).

#### MIS-31 지도 내려받기
- 제품·위치: GCS > 지도 내려받기 창, 설정 > 지도. 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `POST /api/v1/basemap/download`가 화면에 보이는 사각형을 줌 16 이상, 최대 4000장으로 받아 이름 붙은 지역으로 저장한다. 한 번에 하나(`busy` 409), 용량 초과 507. `GET`이 진행을 준다. 근거 `basemap.py`, `backend/spatial/basemap_downloader.py`, `frontend/src/map/MapDownloadModal.tsx`, `tile_estimate.ts`.
- 문제:
  - 내려받는 원천이 야간(midnight) 레이어 하나다. 위성 지도는 오프라인으로 쓸 수 없다(코드: `backend/platform/vworld_api_key.py:51`). 측량 구역을 고르는 운용자는 위성 지도를 본다(코드: `fleet_survey.py` 위성 스냅샷).
  - 내려받기를 취소할 수 없다. 받는 동안 지역 지우기도 409로 막힌다(코드: `basemap_downloader.py`에 취소 없음, `basemap.py` `delete_region`).
- 개선:
  - 내려받을 레이어(기본, 위성)를 고르게 하고 레이어별로 저장한다.
  - 취소 연산을 더한다. 취소하면 받은 타일까지는 남기고 지역에 "일부"로 표시한다.
  - 진행은 폴링 대신 WS 메시지로 보낸다.
  - 지역은 모든 타일이 있거나 VWorld 서비스 영역 밖일 때만 "완료"다. 타일 하나가 재시도 뒤에도 실패하면 "일부"다. 시간 초과, 연결 끊김, 잘린 본문과 PNG의 IEND 또는 JPEG의 끝 표시가 없는 본문도 실패다. 실패가 연달아 20장 나오면 받기를 끝낸다. 모든 타일이 서비스 영역 밖이면 "완료"가 아니라 "비어 있음"으로 알린다(주소나 영역이 틀렸을 수 있다).
  - 취소는 재시도 대기와 요청 중에도 바로 듣는다.

#### MIS-32 내려받은 지역 관리
- 제품·위치: GCS > 설정 > 지도, 영역 crate `ops-mission`
- 사용자: 관리자
- 구분: 유지
- 우선순위: P1
- 현재: `GET /api/v1/basemap/regions`가 파일 용량·상한·경로·마지막 내려받은 시각과 지역별 타일 수·용량을 준다. `DELETE .../regions/{region_id}`가 지역을 지운다(내려받는 중이면 409). 근거 `basemap.py`, `frontend/src/setup/SettingsMapPage.tsx`, 매뉴얼 캡처 `docs/assets/user_manual/32_settings_map.jpg`.
- 문제: 없음
- 개선: 그대로. 지역이 겹칠 때 지운 지역의 타일 중 다른 지역이 쓰는 타일은 남기는지 시험으로 확인한다.

### 임무 판정

#### MIS-33 임무 비행 시간·배터리 판정
- 제품·위치: GCS > 계획 > 검사 줄, 업로드 창. 영역 crate `ops-mission`(기체 설계 값은 `design-api`)
- 사용자: 운용자
- 구분: 신규
- 우선순위: P2
- 현재: 자동 측량만 배터리 분 입력으로 비행 시간을 검사한다(`battery_minutes`, 코드: `fleet_survey.py` `engine_request`). 손으로 만든 계획은 거리·시간 합계만 보이고 속도를 모르면 비운다(코드: `frontend/src/plan/plan_route_totals.ts`).
- 문제: 운용자가 이륙 전에 이 기체·배터리로 임무를 끝낼 수 있는지 알 수 없다(이슈 #414, 시뮬 고도화 계획으로 합쳐짐).
- 개선:
  - 기체가 `VehicleDesignRef`를 가지면 설계의 질량·추진계 동작점으로 호버·순항 전력을 얻고, 계획 경로와 배터리 용량으로 끝까지 날 수 있는지와 착륙 예상 잔량을 낸다(구조: 영역과 소유 데이터 기체 설계).
  - 설계가 없거나 값이 비면 판정하지 않고 "판정 못 함"으로 적는다. 추정치를 지어내지 않는다(원칙: PRODUCT.md 3 상태는 정직하게).
  - 처음에는 경고만 하고 업로드를 막지 않는다. 비행 기록으로 보정이 검증되면 확인 받기로 올릴지 따로 정한다.

### 비행 안전

#### MIS-35 지형 추종 고도
- 제품·위치: GCS > 계획 > 명령·측량·회랑·순찰의 고도 기준, 고도 그래프. 영역 crate `ops-mission`(표고는 MIS-27)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 지형을 고도에 쓰는 곳은 측량 계획기뿐이다. 구역 둘레 지형 창을 한 번 읽고 둘레 셀 넷 중 최고를 쓰며, 창 밖은 0으로 채우지 않는다(코드: `backend/missions/mission_planning/survey_terrain.py`). 손으로 넣은 경유점과 회랑은 home 상대 고도뿐이다(코드: `corridor_survey_planner.py` 머리 "고도는 home 상대(frame 3)"). 새 계획 문서는 항목마다 고도 기준(home 상대, AMSL, 지형)을 적지만 home 상대만 검사를 지난다(simi-gcs `crates/ops-mission/src/validate.rs` `AltitudeFrameUnsupported`, G4-01).
- 문제:
  - 경사지에서 home 상대 고도는 지면 여유가 구간마다 다르다. 이륙점보다 높은 언덕 쪽으로 가면 여유가 줄고, 낮은 쪽에서는 GSD가 커진다.
  - 경유점 두 끝의 표고만 보면 그 사이 능선을 놓친다.
- 개선:
  - 지형·AMSL 고도는 업로드 전에 GCS가 home 상대 고도로 펼친다. 기체는 home 상대 항목만 받는다. ArduPilot 지형 프레임(기체 지형 자료와 TERRAIN_REQUEST)과 PX4의 지형 프레임 지원 차이를 피하고, 두 펌웨어가 같은 경로를 난다.
  - 펼친 경로는 구간마다 지형 ceiling(구간이 지나는 격자 칸의 최고 표고점, MIS-27 경로 표본) 위 여유를 지킨다. 구간이 지형을 못 따르면 점을 더 넣는다. 항목 상한을 넘으면 거부한다.
  - 지형을 모르는 표본이 하나라도 있으면 펼치지 않고 `terrain_unknown { reason, point }`로 거부한다. 0 m로 채우지 않는다(원칙: PRODUCT.md 3 상태는 정직하게).
  - 수직 datum. 지형 원천 GLO-30은 표면(DSM)이고 EGM2008 지오이드 높이다. 계획의 AMSL 고도도 EGM2008로 읽는다. home 상대 고도는 목표 AMSL에서 home 지면 표고(같은 원천)와 home의 지면 위 높이를 뺀 값이다. 같은 원천끼리 빼므로 datum이 지워진다.
  - 기체가 보고하는 AMSL(GPS 수신기의 지오이드, 흔히 EGM96)은 계산에 넣지 않는다. home 지면 표고와 문턱(기본 10 m)보다 다르면 `home_amsl_disagrees` 경고로 보인다. 옥상 이륙, GPS 고도 오차, datum 차이 중 하나다.
  - home은 업로드 때 기체가 보고한 신선한 HOME_POSITION이다. 없으면 `home_unknown`으로 거부한다. 계획 때 미리보기는 계획의 이륙점을 home으로 두고 그 가정을 적는다. 옥상처럼 지면 위에서 뜨면 운용자가 지면 위 높이를 넣는다(기본 0).
  - DSM이라 나무와 건물 위를 잰다. 여유는 이것을 전제로 정한다.
- 안전: 부록 C-7

#### MIS-36 공역 자료 받아 두기
- 제품·위치: GCS > 설정 > 지도·공역, 계획·운용 지도 층. 영역 crate `ops-mission`
- 사용자: 관리자(받기), 운용자(보기)
- 구분: 신규
- 우선순위: P0
- 현재: 없음. 옛 GCS는 V-World를 배경지도 WMTS(코드: `backend/platform/vworld_api_key.py`)와 2D 데이터 API `GetFeature`(코드: `backend/spatial/vworld_features.py`, `https://api.vworld.kr/req/data`, 쪽마다 1000건, 5쪽까지)로 썼다. 받는 층은 도로뿐이었다(`LT_C_UPISUQ151`, `LT_L_MOCTLINK`, 코드: `backend/missions/survey_assistant/road_data_zones.py`). 공역은 보지 않았다.
- 문제: 비행금지구역이나 관제권 안으로 계획해도 GCS가 알려 주지 않는다. 운용자가 다른 도구로 따로 확인해야 한다(추정).
- 개선:
  - V-World 2D 데이터 API 2.0 `GetFeature`로 비행 제한 층을 받는다. 층 ID는 V-World 개발자 센터 2D 데이터 목록에서 확인했다(2026-12-09).
    - 막는 층. 비행금지구역 `LT_C_AISPRHC`, 비행제한구역 `LT_C_AISRESC`, 관제권 `LT_C_AISCTRC`, 위험구역 `LT_C_AISDNGC`.
    - 알리는 층. 경계구역 `LT_C_AISALTC`, (UA)초경량비행장치공역 `LT_C_AISUAC`, 비행장교통구역 `LT_C_AISATZC`, 군작전구역 `LT_C_AISMOAC`, 비행금지구역 사전협의구역 `LT_C_AISPCA`, 경량항공기이착륙장 `LT_C_AISFLDC`, 헬기장 `LT_P_AISHCSTRIP`.
  - 층과 분류(막음·알림)는 코드의 상수 표 하나다. 같은 받기 장치가 건물 층(MIS-39)과 도로 층(MIS-13)도 받는다.
  - 관리자가 지역(사각형)을 골라 받는다. 요청 상자는 V-World 상한(한 요청 2 km²)에 맞춰 나누고 쪽마다 1000건씩 받는다. 도형은 지역, 층, 받은 시각과 함께 `gcs.db`에 두어 오프라인에서 쓴다. 인증키는 지도 키(PLT, 설정의 지도 절)와 같다.
  - 층마다 받은 시각과, 응답이 알려 주면 원천 갱신일을 적는다. 받은 지 정한 날수(기본 28일, 항공 정보 주기)가 지나면 오래된 자료다.
  - V-World에 닿지 않으면 마지막 자료를 쓰고 그 날짜를 보인다.
  - 지도 층으로 보인다(이름, 분류, 받은 날짜).
- 안전: 부록 C-6

#### MIS-37 공역 검사와 업로드 거부
- 제품·위치: GCS > 계획 > 검사 줄, 업로드 창. 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 신규
- 우선순위: P0
- 현재: 없음.
- 문제: 금지 공역 안 임무를 기체에 올려도 아무것도 막지 않는다.
- 개선:
  - 계획 검사(MIS-04)에 공역 판정을 더한다. 펼친 경로의 점과 구간이 막는 층 도형 안이거나 지나면 `airspace_prohibited { layer, zone }`, 알리는 층이면 `airspace_advisory { layer, zone }`이다.
  - 계획 영역을 덮는 자료가 없거나, 층 하나라도 빠졌거나, 오래됐으면 `airspace_unverified { reason }`이다. 조용히 통과하지 않는다.
  - 업로드는 같은 판정을 서버에서 다시 한다. 막는 층에 걸리면 409 `airspace_prohibited`로 거부한다. 운용자가 비행 승인 번호를 적어 다시 보내면 올리고, 번호를 감사와 업로드 기록에 남긴다. 승인 번호는 운용자 누구나 넣는다. 관리자 권한을 요구하지 않는다. 감사 기록에 누가 어떤 번호로 풀었는지 남는다(사용자 결정 2026-12-09). 자료를 확인하지 못했으면 409 `airspace_unverified`이고, 운용자가 확인 못 함을 알고 올린다고 명시해야 올린다. 이것도 감사와 업로드 기록에 남긴다. 알리는 층은 막지 않고 업로드 기록에 남긴다.
  - 판정은 수평 도형 교차다. 층 속성에 고도 한계가 있어도 처음에는 지면부터 무한으로 본다. 속성을 확정하면 고도로 좁힌다.
- 안전: 부록 C-6

#### MIS-38 임무 안전 설정
- 제품·위치: GCS > 계획 > 안전 탭, 업로드 창. 영역 crate `ops-mission`(파라미터 쓰기는 `fleet-setup`, 펜스는 `ops-vehicle`)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 옛 임무 문서에 `SafetyConstraints`(펜스 id, 고도 한계, 링크 손실 RTL과 5 s, 펜스 침범 중단)가 있으나 기체로 가는 것은 고도 한계를 계획기에 넘기는 것뿐이다(코드: `backend/missions/mission_definition/ordered_mission_schema.py:26-37`, `mission_application/mission_service.py:393`). 업로드 창은 기체 RTL 고도를 읽어 이동 층과 맞는지만 확인한다(코드: `frontend/src/plan/plan_return_altitude.ts`). 새 계획 문서는 빈 `SafetyProfile {}` 자리만 두었다(G4-01).
- 문제: 복귀 고도, 링크 손실·배터리 부족 때 동작, 집결점이 기체마다 그때그때다. 이 임무가 어떤 안전 설정으로 날았는지 기록이 없다.
- 개선:
  - `SafetyProfile`을 채운다. 복귀 고도(home 상대), 집결점(rally), 링크 손실 기한, 배터리 최소 잔량과 그때 동작(RTL·착륙), 계획 펜스의 침범 동작. 칸마다 비우면 기체 값을 그대로 둔다.
  - 링크 손실 동작은 정해져 있다(사용자 결정 2026-12-09). GCS 링크만 끊기면 임무를 계속한다. RC가 끊기면, 혼자든 GCS 링크와 함께든, RTL이다. ArduPilot은 `FS_OPTIONS` bit1 켬·bit0 끔, `FS_THR_ENABLE`=RTL, `FS_GCS_ENABLE` 켬이다. PX4는 `COM_DLL_EXCEPT`에 mission 포함, `NAV_RCL_ACT`=RTL, `COM_RCL_EXCEPT`에 mission 제외다. 비트 마스크는 정한 비트만 바꾼다. 업로드 뒤 다시 읽어 대조하는 값에 이것도 들어간다.
  - 업로드와 한 묶음으로 올린다. 순서는 안전 파라미터 → 집결점 → 온보드 펜스 → 임무다. 이미 같은 값이면 쓰지 않는다. 끝나면 모두 다시 읽어 대조하고, 하나라도 다르면 업로드 실패 `safety_not_verified { item, wanted, read }`다.
  - 업로드 기록에 실제로 적용된 값을 남긴다. 비운 칸도 그때 읽은 기체 값을 적는다.
  - 펌웨어별 파라미터 표를 하나 둔다. 예를 들어 복귀 고도는 ArduPilot `RTL_ALT`(cm) 또는 `RTL_ALT_M`, PX4 `RTL_RETURN_ALT`다. 배터리 잔량은 PX4 `BAT_LOW_THR`, ArduPilot은 `BATT_CAPACITY`로 환산한 `BATT_LOW_MAH`다. 용량을 모르면 거부한다.
  - 복귀 경로 검사. 각 경유점과 집결점에서 home으로 가는 직선이 복귀 고도로 지형 ceiling 위 여유를 지키지 못하면 `rtl_below_terrain`이다.
  - 안전 파라미터 쓰기는 시동 상태 차단을 지난다(부록 B `MissionSafetyPush`). 안전 설정이 있는 업로드는 시동 중이거나 시동 상태를 모르면 거부한다.
  - 고도 상한 펜스는 만들지 않는다(계획에서 정한 것 16). 최대 고도는 계획 검사가 본다.
  - 임무 고도에 코드로 고정한 상한이 없다(사용자 결정 2026-12-09. 고객 항우연은 고고도 승인을 받을 수 있다). 상한은 설정 값(기본 지면 위 150 m, 관리자만 바꾸고 감사)이다. 표본의 지형을 모르면 home 상대 임무도 `terrain_unknown`으로 거부하고 0 m로 채우지 않는다. 펼친 경로가 상한을 넘으면 `altitude_above_limit { point, agl_m, limit_m }`이다. 업로드는 409로 거부하고, 운용자가 승인 번호를 적어 다시 보내면 올린다. 번호는 운용자 누구나 넣고 감사와 업로드 기록에 남는다. 공역 차단 풀기와 같은 규칙이다.
- 안전: 부록 B `MissionSafetyPush`, 부록 C-8, C-9

### 순찰

#### MIS-40 순찰 경로
- 제품·위치: GCS > 계획 > 순찰, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 신규
- 우선순위: P1
- 현재: 경유점 편집(MIS-02)과 점프 명령은 있다. 같은 경로를 되풀이해 나는 순찰과 그 회차라는 개념은 없다.
- 문제: 같은 현장을 정기적으로 도는 운용에서 지점마다 무엇을 찍었는지 회차끼리 맞출 길이 없다.
- 개선:
  - 순찰 경로는 계획 의도(`MissionIntent::Patrol`)다. 점마다 id, 위치, 고도, 머무는 시간, 동작(사진, 영상 시작·정지, 짐벌 각, 기수)을 둔다. 점 id는 회차 비교의 열쇠라 저장 뒤 바뀌지 않는다.
  - 반복 횟수는 펼칠 때 풀어 쓴다. PX4는 DO_JUMP를 받지 않기 때문이다(MIS-05). 항목 상한을 넘으면 ArduPilot은 DO_JUMP 반복으로 줄이고 PX4는 거부한다.
  - 멈출 때까지 도는 반복은 ArduPilot만 된다. 안전 설정(MIS-38)에 배터리 부족 동작이 있어야 한다. 없으면 `patrol_loop_needs_battery_action`이다.
  - 경로는 보관함 임무로 저장한다(MIS-18). 업로드 기록에 wire 항목 번호와 점 id·회차 번호의 짝을 남겨 회차 기록(MIS-42)이 쓴다.
  - 예약 실행은 명세에 없다. 운용자가 순찰을 시작한다.
  - 지형 추종(MIS-35), 공역 검사(MIS-37), 안전 설정(MIS-38)은 다른 임무와 같다.
- 안전: 부록 C 전부(다른 임무와 같다)

#### MIS-41 회랑 임무
- 제품·위치: GCS > 계획 > 회랑, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P1
- 현재: 회랑 계획기가 중심선에 평행한 등간격 패스를 만들어 왕복으로 잇는다. 고도는 home 상대이고, 오프셋 붕괴·무효 중심선·상한 초과는 오류다(코드: `backend/missions/mission_planning/corridor_survey_planner.py`, 시험: `tests/missions/test_corridor.py`). 화면 호출자가 없다(MIS-09).
- 문제: 송전선, 도로, 하천, 관로처럼 긴 시설을 순찰하거나 찍을 길이 화면에 없다.
- 개선:
  - 계획기를 옮기고 옛 출력 fixture와 비교한다. 입력은 중심선, 폭, 카메라와 겹침 또는 패스 수, 고도다. 중심선은 파일 들여오기(MIS-43)로도 받는다.
  - 계획 의도 `MissionIntent::Corridor`로 문서에 싣는다. 고도는 지형 추종(MIS-35)을 쓸 수 있다.
  - 오류는 닫힌 enum(`corridor_centerline_invalid`, `corridor_offset_collapsed` 등)이다.
- 안전: 부록 C(다른 측량과 같다)

#### MIS-42 순찰 회차 기록과 비교
- 제품·위치: GCS > 검토 > 순찰 이력, 영역 crate `ops-records`(회차 묶음), `ops-mission`(경로)
- 사용자: 운용자
- 구분: 신규
- 우선순위: P1
- 현재: 없음. 소티는 기체별·날짜별로만 묶인다(REC-01).
- 문제: 같은 경로를 여러 번 돌아도 지난 회차와 이번 회차를 나란히 볼 수 없다.
- 개선:
  - 회차는 순찰 경로(보관함 키)의 업로드 기록 하나와 그 비행 소티다. 경로마다 회차 목록을 보인다.
  - 회차마다 다녀간 점, 빠진 점, 걸린 시간, 점마다 찍힌 사진을 보인다. 다녀감은 MISSION_ITEM_REACHED와 업로드 기록의 점 id 짝으로 판정한다.
  - 두 회차를 고르면 점 id로 사진을 짝지어 나란히 보인다. 변화 자동 탐지는 하지 않는다.

### 들여오기와 리허설

#### MIS-43 경계·선 파일 들여오기
- 제품·위치: GCS > 계획 > 파일에서 도형 가져오기, 영역 crate `ops-mission`(좌표 변환 `simi-geo`)
- 사용자: 운용자
- 구분: 신규
- 우선순위: P1
- 현재: 없음. 측량 구역, 펜스, 경로는 지도에서 손으로 그린다(MIS-03). 파일 가져오기는 저장 임무 JSON과 QGC `.plan`뿐이다(MIS-21).
- 문제: 고객이 주는 사업 구역, 시설 선형, 도면을 다시 그려야 한다.
- 개선:
  - KML, KMZ, SHP(zip 안의 `.shp`·`.shx`·`.dbf`·`.prj`), GeoJSON, DXF를 읽어 도형 목록(다각형, 선, 점, 이름과 속성)을 준다. 화면이 측량 구역, 펜스, 회랑 중심선, 순찰 점으로 쓴다. 서버는 저장하지 않는다.
  - 좌표계. KML과 GeoJSON은 WGS84다. SHP는 `.prj`를 읽는다. DXF와 `.prj` 없는 SHP는 운용자가 좌표계를 고른다. 지원 좌표계는 WGS84와 한국 좌표계(EPSG 5179, 5185~5188)다. 모르면 `crs_required`, 지원 밖이면 `crs_unsupported`다.
  - 크기에 상한을 둔다. 파일 20 MiB, 압축을 푼 합 100 MiB, 압축 항목 64개, 도형 5000개, 도형마다 꼭짓점 20000개. 넘으면 닫힌 거부 코드(`file_too_large`, `archive_too_large`, `too_many_features`, `too_many_vertices`)다. 깨진 도형은 `invalid_geometry { index }`다. 높이 좌표는 버리고 버렸다고 알린다.

#### MIS-44 비행 전 시뮬 리허설
- 제품·위치: GCS·Studio > GCS 계획 업로드 창 리허설, Studio Sim. 영역 crate `ops-mission`, `sim-api`(Studio 쪽 `sim-core`)
- 사용자: 운용자
- 구분: 신규
- 우선순위: P1
- 현재: 없음. Studio 시나리오가 임무 파일을 받아 무인으로 날리는 길은 계획돼 있다(STU-26).
- 문제: 지형 추종, 구조물 고리, 반복 순찰처럼 경로가 복잡해질수록 실기체에 올리기 전에 끝까지 날려 볼 곳이 없다.
- 개선:
  - 업로드 전에 짝지은 Studio(PLT-09)에 리허설을 요청한다. 보내는 것은 기체에 갈 wire 항목 그대로, 안전 설정, 펌웨어, 기체 설계 참조, 현장 월드(들여온 월드 패키지, 없으면 공개 자료 바탕 월드), home, 바람(기본 무풍)이다.
  - Studio는 같은 펌웨어 SITL로 무인 실행하고 결과를 돌려준다. 끝까지 날았는지, 지형·구조물 최소 여유, 펜스·공역 침범, 착륙 때 배터리 잔량, 걸린 시간, 실패 사건.
  - GCS는 결과를 보관함 revision, 구간, 기체 기준으로 저장하고 업로드 창에 "리허설 안 함·통과·실패"로 보인다. Studio가 없는 현장에서도 업로드는 된다. 실패한 리허설 뒤의 업로드는 확인을 받는다.

### 나중

#### MIS-45 경유점 템플릿
- 제품·위치: GCS > 계획 > 템플릿, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 신규
- 우선순위: P2
- 현재: 없음. 옛 서버 템플릿(`waypoint_route`, `takeoff_route_*`)은 부르는 곳이 없어 폐기했다(MIS-09).
- 문제: 현장마다 같은 동작 묶음(점검점 접근, 짐벌 내림, 사진, 복귀)을 다시 넣는다.
- 개선: 명령 묶음을 이름 붙여 저장하고 다른 계획에 기준점만 바꿔 넣는다. 넣으면 보통 명령으로 풀려 계획 검사를 그대로 지난다. 보관함 임무와 표를 따로 둔다.

#### MIS-46 여러 기체 4D 충돌 회피
- 제품·위치: GCS > 계획 > 이격 표시, 업로드 창. 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 신규
- 우선순위: P2
- 현재: 구간 이격(MIS-11)은 공간 최소 거리와 자동 측량 경계의 시간 이격 예외만 본다.
- 문제: 공간으로는 가깝지만 시간으로는 떨어진 경로, 또는 그 반대를 가르지 못한다.
- 개선: 여러 기체의 계획을 속도와 머무는 시간으로 시간까지 펼쳐, 같은 시각에 정한 거리보다 가까워지는 구간을 찾는다. 출발 시각 차나 고도 층을 제안한다. 비행 중 실시간 회피는 하지 않는다.

### 영역 요약
- 계획 문서를 서버 타입 하나로 정의한다. 지금 화면과 서버에 두 벌씩 있는 검사, 구간 펼치기, 이격 경로 뽑기, QGC 내보내기를 `ops-mission` 한 곳으로 모으고 생성 클라이언트로 화면에 준다.
- 업로드 기록을 wire 항목까지 SQLite에 남긴다. 그러면 대조, 재개, 운용 지도 항적이 GCS 재시작 뒤에도 정직하게 동작한다. 업로드는 보관함 revision을 가리켜 계보를 정확히 한다.
- 화면에만 있던 안전 규칙(비행 중 업로드 금지)을 서버로 내리고 지우기에도 같은 규칙을 건다. 같은 기체의 임무 거래는 기체 actor가 줄 세운다. 부록 A·C 규칙은 그대로 시험이 된다.
- LLM을 부르는 측량 도우미는 `assistant` crate로 옮기고, 자동 측량 아래 있던 AI 연결 경로는 폐기한다.
- 오프라인 현장을 위해 `WorldPackage` 들여오기로 지형·장애물·도로를 넣고, 위성 지도도 내려받게 한다. SQLite 하나로 보관함의 localStorage·DB 없음 모드를 없앤다.
- 주 사업 셋(사용자, 2026-12-09)을 임무 종류로 둔다. sim-to-real 월드를 만드는 3D 촬영(MIS-34, MIS-39), 순찰(MIS-40~42), 측량(MIS-09~12)이다. 기체는 멀티로터만 받는다.
- 업로드 전 안전을 서버가 지킨다. 지형 추종 고도(MIS-35), V-World 공역 자료와 검사(MIS-36, MIS-37), 임무 안전 설정의 올리기와 대조(MIS-38)다. 모르는 지형과 확인 못 한 공역은 조용히 통과하지 않는다.
