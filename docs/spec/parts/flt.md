## 플릿·기체 설정 (flt)

- 범위: 기체 등록·페어링, 등록부, 팀, 플릿 준비 상태, 다기체 이착륙 순서, 탑재 장비, 기체 설계 연결, 현장·RTK 프로필, 설정 Push와 일괄 적용, MAVLink 서명, 동반 컴퓨터 설정, 파라미터, 보정, 설정 마법사.
- 기존 연산 78개 전부를 아래 기능에 하나씩 묶었다. 대조표는 `parity/feature_map/flt.tsv`.
- 기존 경로 표기: 옛 코드는 `old/dx-sky_gcs/` 아래 상대 경로. `routers/`는 `backend/api/routers/`, `fleet/`는 `backend/fleet/`, `fe/`는 `frontend/src/`.

### 기체 등록·페어링

#### FLT-01 등록 후보 찾기
- 제품·위치: GCS > 기체 관리 > 등록 받은 편지함, 영역 crate `fleet-registry`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 비컨으로 보인 기체를 목록으로 보여 준다. 기체마다 에이전트 신원(페어링 여부, 이 GCS와 페어링됐는지), 펌웨어, 기체 종류, RTK fix, sysid 충돌을 붙인다. 신원 조회는 동시 8개, 건당 2 s, 5 s 캐시. `GET /api/v1/enrollment/candidates`(`routers/vehicle_enrollment.py:220`), 화면 `fe/fleet/VehicleManagementModal.tsx`, `fe/enrollment/use_enrollment_candidates.ts`
- 문제:
  - 기체 관리 창이 열려 있으면 어느 화면에 있든 2 s마다 목록을 다시 받는다. 훅 주석은 검색 단계에서만 받는다고 적혀 있다. (코드: `fe/fleet/VehicleManagementModal.tsx:153`, `fe/enrollment/use_enrollment_candidates.ts:1`)
  - 후보 숨김이 화면 메모리에만 있어 창을 다시 열면 되살아난다. (코드: `fe/fleet/VehicleManagementModal.tsx:175`)
  - 요청마다 꺼진 기체까지 신원을 다시 묻는다. 목록 응답 시간이 가장 느린 기체에 묶인다. (코드: `routers/vehicle_enrollment.py:226`)
- 개선:
  - 비컨 수신기와 신원 조회를 백그라운드 태스크로 돌리고, 후보가 바뀔 때만 플릿 WS로 보낸다. 화면 폴링을 없앤다. (구조: 실시간 코어, 기술 스택 WS 계약)
  - 숨긴 후보를 `gcs.db`에 기기 ID 기준으로 저장한다. 숨긴 기체가 다시 신호를 보내면 숨김 목록에서 개수만 보인다.
  - 신뢰망 자동 수락은 넣지 않는다. 명시적 페어링만 둔다. (이슈 #416, 계획 안 함으로 닫힘)
- 안전: A15(sysid 충돌 표시를 후보 행에 그대로 둔다)

#### FLT-02 주소로 에이전트 진단
- 제품·위치: GCS > 기체 관리 > 기체 등록 마법사 > 준비, 영역 crate `fleet-agent`
- 사용자: 관리자
- 구분: 유지
- 우선순위: P0
- 현재: 주소와 포트로 TCP 연결, 에이전트 신원, 비컨, 하트비트를 차례로 확인해 어디서 막혔는지 보여 준다. `GET /api/v1/enrollment/probe`(`routers/vehicle_enrollment.py:316`), 화면 `fe/enrollment/EnrollmentPrepareStep.tsx`, `DronePrepGuide.tsx`
- 문제: 없음
- 개선:
  - 그대로 둔다. 실패 사유(`agent_unreachable`, `gcs_identity_missing`, 페어링 실패 코드)를 생성 클라이언트의 닫힌 오류 enum으로 낸다. (구조: 기술 스택 API 계약)

#### FLT-03 페어링 코드로 기체 등록
- 제품·위치: GCS > 기체 관리 > 기체 등록 마법사, 영역 crate `fleet-registry`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 드론에서 받은 10분짜리 페어링 코드, 이름, 현장 프로필, 하드웨어 항목으로 페어링하고 등록부에 넣는다. 서버가 sysid를 고르면(60 s 비컨 관측 뒤, 재사용 안 함) 선언값과 나란히 알려 준다. 응답에 준비 상태와 설정 미리보기(dry run)가 붙는다. `POST /api/v1/enrollment`(`routers/vehicle_enrollment.py:260`), `fleet/vehicle_enrollment_service.py`, `fleet/sysid_allocation.py`, 화면 `fe/enrollment/EnrollmentWizard.tsx`(준비→페어링→사양→감지→영상→확인→결과)
- 문제:
  - 하드웨어 입력 폼이 세 벌이다. 등록 마법사, 기체 정보 탭, 수동 등록 폼. (코드: `fe/enrollment/EnrollmentSpecStep.tsx`, `fe/fleet/VehicleInformationPanel.tsx`, `fe/fleet/vehicle_registration_form.tsx`)
  - 오류 코드 18개를 문자열 표로 상태 번호에 맞춘다. OpenAPI에는 일반 4XX/5XX만 나와 화면이 문자열로 분기한다. (코드: `routers/vehicle_enrollment.py:37`, 구조: 기술 스택 API 계약)
  - 저장소가 없는 모드(501 `storage_disabled`)를 위한 분기가 남아 있다. (코드: `routers/vehicle_enrollment.py:38`)
  - 해제한 장치의 sysid 배정이 남아 같은 시뮬 기체를 다시 페어링할 수 없던 결함이 있었다. 지금은 고쳐졌지만 시험으로 고정해야 한다. (이슈 #435)
- 개선:
  - 하드웨어 항목 폼을 하나로 합친다. 기체 설계(FLT-16)가 연결돼 있으면 설계 사본에서 채우고 사람이 다른 값만 고친다.
  - 등록을 기기 ID 기준으로 멱등하게 만든다. 페어링 claim은 되돌릴 수 없으므로 뒤 단계가 실패하면 같은 요청을 다시 보내 이어 가게 한다(지금 503 뒤 재등록 규칙을 API 계약으로 명시).
  - SQLite가 늘 있으므로 저장소 없음 분기를 지운다. (구조: 저장소)
  - 오류를 닫힌 enum으로 낸다. `device_identity_mismatch`(중간 장치 의심)는 오타와 다른 경고 화면으로 보인다. (원칙: PRODUCT.md 2)
  - 해제한 장치의 sysid 회수, 같은 보드의 번호 되돌려 받기, 251~255 금지를 `fleet-registry` 시험으로 둔다. (이슈 #435)
- 안전: A15

#### FLT-04 페어링 해제
- 제품·위치: GCS > 기체 관리 > 기체 상세, GCS > 기체 설정 > 연결, 영역 crate `fleet-registry`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 기체의 장치 페어링을 풀고 에이전트에 알린다. 그 전에 그 기체의 AI 배포 작업을 닫는다. `DELETE /api/v1/vehicles/{sysid}/pairing`(`routers/vehicle_enrollment.py:369`), 화면 `fe/fleet/vehicle_device_pairing.tsx`
- 문제:
  - AI 작업을 먼저 닫고 해제를 시도한다. 해제가 실패해도 작업은 이미 닫혀 있다. (코드: `routers/vehicle_enrollment.py:371`)
  - 시동 상태를 보지 않는다. 비행 중 해제하면 동반 컴퓨터 collect stream(두 번째 텔레메트리 원천)과 AI 작업이 한꺼번에 끊긴다. 서빙 기체는 MAVLink 디코더 출력이 막혀 있어 폴백이 없다. (코드: `routers/vehicle_enrollment.py:369`, findings.md 실시간 코어. 비행 중 실제 영향은 추정)
  - 컴패니언 신원이 바뀌었는데 화면이 계속 페어링됨으로 보인 결함이 있었다. (이슈 #434)
- 개선:
  - `ArmedGuard`로 시동 중이거나 시동 상태를 모르는 기체의 해제를 막는다. 막은 이유와 기체 번호를 보여 준다. (원칙: PRODUCT.md 2)
  - 해제, sysid 배정 해제, AI 작업 닫기를 한 작업으로 묶는다. 해제가 성공한 뒤에만 작업을 닫는다.
  - 페어링 상태는 저장값이 아니라 마지막 신원 확인 결과로 보인다. 신원이 다르면 다시 페어링하라는 사유를 보인다. (이슈 #434, 원칙: PRODUCT.md 3)
- 안전: 부록 B(새 적용 위치로 추가 제안)

#### FLT-05 기체 등록부 목록·수정
- 제품·위치: GCS > 기체 관리 > 등록부, GCS > 기체 설정 > 정보, 영역 crate `fleet-registry`
- 사용자: 운용자(읽기), 관리자(쓰기)
- 구분: 개선
- 우선순위: P0
- 현재: 등록한 기체(sysid, 이름, 색, 표시 여부, 하드웨어 자유 입력 항목, 현장 프로필, 장치 ID, 등록 시각, 시뮬 설정)를 읽고 저장한다. 수동 등록도 같은 PUT이다. `GET /api/v1/vehicle-registry`, `PUT /api/v1/vehicle-registry/{sysid}`(`routers/vehicle_registry.py:147`), 화면 `fe/fleet/fleet_console_table.tsx`, `fleet_console_vehicle_detail.tsx`, `VehicleInformationPanel.tsx`, CSV 내보내기
- 문제:
  - 기체 색 고르기가 화면 메모리만 바꾸고 등록부의 `color_id`를 쓰지 않는다. 다시 열면 원래 색이다. (코드: `fe/fleet/FleetVehicleList.tsx:376`, `fe/telemetry/vehicle_store.ts:191`)
  - 화면 경로는 기체 수 기준 순번으로 색을 정해 지운 뒤 새로 만들면 색이 겹쳤다. 서버 페어링 경로만 빈 색을 고른다. (이슈 #484)
  - 하드웨어 항목(FC, GPS, 프로펠러, 팔 길이 등)이 자유 입력이라 기체 설계 사양과 따로 논다. (코드: `routers/vehicle_registry.py:46`)
  - 정보 탭은 역할을 보지 않고 저장 버튼을 켠다. 운용자가 누르면 서버 403을 받는다. (코드: `fe/fleet/VehicleInformationPanel.tsx:360`)
  - 읽기 실패 세 가지를 같은 문구로 보인다. (코드: `fe/fleet/VehicleInformationPanel.tsx:116`)
- 개선:
  - 색은 늘 서버가 빈 색부터 고르고, 색 고르기는 등록부에 저장한다.
  - 기체 설계가 연결되면 하드웨어 항목은 설계 사본에서 읽기 전용으로 보이고, 실물에서 다른 점만 메모로 남긴다. (구조: 영역과 소유 데이터)
  - 생성 클라이언트가 응답에 쓰기 권한을 실어 화면이 버튼을 미리 잠그고 이유를 보인다.
  - 읽기 실패를 닫힌 오류 enum으로 나눠 보인다. (이슈 #562와 같은 원칙)
  - 시뮬 설정 필드(`sim`)는 FLT-07의 출처 표시로 옮긴다.

#### FLT-06 기체 등록 삭제
- 제품·위치: GCS > 기체 관리 > 기체 상세 > 등록 해제, 영역 crate `fleet-registry`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 등록 행을 지우고 그 번호의 페어링을 풀고 AI 작업을 닫는다. 시뮬이 쓰는 중이면 409. 해제 결과를 화면에 따로 보인다. `DELETE /api/v1/vehicle-registry/{sysid}`(`routers/vehicle_registry.py:200`), 화면 `fe/fleet/VehicleManagementModal.tsx:899`
- 문제:
  - 시동 상태를 보지 않는다. (코드: `routers/vehicle_registry.py:200`)
  - 등록 삭제와 페어링 해제가 따로 돈다. 해제가 실패하면 경고 로그만 남고 기체 관리에서 다시 풀라고 한다. (코드: `routers/vehicle_registry.py:229`)
- 개선:
  - `ArmedGuard`로 막는다.
  - 등록 삭제, 페어링 해제, sysid 배정 해제(장부 행은 남김), 장착 해제(이력 보존), AI 작업 닫기를 한 SQLite 트랜잭션과 한 결과로 묶는다. 에이전트 알림만 실패하면 결과에 그렇게 적는다.
  - 지우기 전 확인 창에 이 기체에 걸린 것(팀, 탑재 장비, 현장 프로필, 진행 중 작업)을 보인다.
- 안전: 부록 B(새 적용 위치로 추가 제안)

#### FLT-07 Studio 시뮬 기체 받아들이기
- 제품·위치: GCS > 기체 관리(시뮬 표시), 영역 crate `fleet-registry`(조립은 `apps/simi-gcs`)
- 사용자: 엔지니어(Studio가 서비스 토큰으로 호출), 운용자(결과를 봄)
- 구분: 신규
- 우선순위: P1
- 현재: 시뮬 기체는 GCS 안의 SITL 서비스가 등록부(`sim` 필드), 페어링, 탑재 장비를 직접 쓴다. (코드: `fleet/sitl_instance_service.py`, `routers/vehicle_registry.py:37`)
- 문제:
  - 시뮬이 페어링·등록부·탑재 장비 내부를 직접 써서 플릿 경계가 없다. (구조: 왜 다시 나누는가)
  - 시뮬 컴패니언 신원·sysid·카메라 등록에서 결함이 반복됐다. (이슈 #434, #435, #487)
- 개선:
  - `sim-api` 호스트 포트의 플릿 쪽을 구현한다. sysid 배정과 라이브 링크 충돌 검사, 시뮬 동반 컴퓨터 페어링, 시뮬 카메라 장착, 끝날 때 등록부 정리.
  - 등록부 행에 출처(`real` 또는 `sim { studio_instance_id }`)를 두고 모든 화면에 시뮬 표시를 붙인다. 시뮬 기록은 지켜야 할 기록이 아니므로 풀린 시뮬 번호를 넘겨받는 지금 예외를 유지한다. (코드: `fleet/sysid_allocation.py:4`)
  - 호출은 GCS 관리자가 발급한 서비스 토큰만 받는다. (구조: 프로세스와 배포)
- 안전: A15

#### FLT-08 등록부 브라우저 저장 모드
- 제품·위치: GCS > 기체 관리, 영역 crate `fleet-registry`
- 사용자: 관리자
- 구분: 폐기
- 우선순위: P0
- 현재: DB 주소가 없으면 등록부·탑재 장비·프로필이 501 `storage_disabled`를 내고 등록은 그 브라우저에만 저장된다. (코드: `routers/vehicle_registry.py:151`, `routers/payload_registry.py`, `routers/rtk_profile_registry.py`)
- 문제: PostgreSQL이 없을 때만 필요한 이중 모드다. 기록이 브라우저마다 갈린다. (findings.md 저장소)
- 개선: 지운다. 내장 SQLite가 늘 있으므로 저장소 없음 상태가 생기지 않는다. 화면의 이중 경로도 지운다. (구조: 저장소)

### 팀·다기체

#### FLT-09 기체 팀
- 제품·위치: GCS > 기체 관리 > 팀, 영역 crate `fleet-registry`
- 사용자: 운용자(읽기), 관리자(쓰기)
- 구분: 개선
- 우선순위: P0
- 현재: 이름·색이 있는 팀을 만들고 기체를 넣는다. 한 기체는 한 팀에만 속한다. AI 배포 마법사가 팀 단위로 대상을 고른다. `GET/POST /api/v1/fleet/teams`, `PUT/DELETE /api/v1/fleet/teams/{team_id}`, `PUT /api/v1/fleet/teams/{team_id}/members`(`routers/vehicle_teams.py`), 화면 `fe/ai/deploy_wizard/TeamEditDialog.tsx`
- 문제:
  - 팀 편집이 AI 배포 화면 안에만 있다. 기체 관리에는 팀이 없다. (코드: `fe/ai/deploy_wizard/TeamEditDialog.tsx`)
  - 삭제가 확인 없이 바로 나간다. (코드: `fe/ai/deploy_wizard/TeamEditDialog.tsx:165`)
  - 저장이 이름·색 PUT과 구성원 PUT 두 번이라 중간에 실패하면 반쯤 저장된다. (코드: `fe/ai/use_ai_deploy.ts:237`)
  - 팀 변경은 감사 기록을 남기지 않는다. 다른 플릿 저장소는 남긴다. (코드: `fleet/adapters/postgres_vehicle_team_store.py`에 `record_audit_event` 없음)
  - 팀 색 팔레트가 기체 색과 따로 있다. (코드: `fe/ai/deploy_wizard/TeamEditDialog.tsx:14`)
- 개선:
  - 팀 편집을 기체 관리로 옮기고 AI 배포는 고르기만 한다.
  - 이름·색·구성원을 한 요청, 한 트랜잭션으로 저장한다.
  - 삭제 확인 창에 구성원 수를 보인다. 생성·수정·삭제를 감사에 남긴다.
  - 색은 공용 디자인 토큰 팔레트 하나를 쓴다.

#### FLT-10 플릿 준비 상태
- 제품·위치: GCS > 운용 > 기체 목록 배지, GCS > 기체 관리, 영역 crate `apps/simi-gcs`(조립)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 등록한 기체마다 등록, 신원, sysid 충돌, 링크, 링크 서명, 하트비트, 동반 컴퓨터, 설정, 영상, RTK 검사를 모아 상태 하나를 낸다. 판정 불가 검사가 하나라도 있으면 준비됨을 주지 않는다. 요청마다 계산한다. `GET /api/v1/fleet/readiness`(`routers/vehicle_readiness.py:36`, `backend/api/vehicle_readiness.py`), 화면 `fe/fleet/use_fleet_readiness.ts`, `readiness_badge.tsx`, `readiness_checklist.tsx`
- 문제:
  - 화면이 3 s마다 부르고, 서버는 그때마다 동반 컴퓨터까지 묻는다. (코드: `backend/api/vehicle_readiness.py:1`, `fe/fleet/use_fleet_readiness.ts`)
  - 같은 쿼리 정의가 두 번 있다. (코드: `fe/fleet/use_fleet_readiness.ts:9`, `:29`)
- 개선:
  - 판정 함수(`evaluate_readiness`)는 순수 함수 그대로 옮기고 Python fixture로 비교한다. (구조: 동등성 확인)
  - 사실 수집을 기체 actor 스냅샷과 플릿 상태 변경 구독으로 바꾸고, 결과가 바뀔 때만 플릿 WS로 보낸다. 동반 컴퓨터 탐침은 주기 태스크 하나가 캐시한다.
  - 판정 불가는 실패와 다른 색과 문구로 보인다. (원칙: PRODUCT.md 3)
- 안전: A15, A16

#### FLT-11 다기체 이착륙 순서
- 제품·위치: GCS > 운용 > 대기 기체 띠, GCS > 계획 > 업로드, 영역 crate `ops-vehicle`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 함께 뜨는 기체를 층 고도와 함께 등록하면 높은 층이 먼저 떠나고 낮은 층이 먼저 내리도록 GCS가 멈추고 잇는다. 임무 업로드 뒤 패드가 둘 이상이면 화면이 등록한다. 대기 중인 기체를 3 s마다 읽는다. `POST /api/v1/fleet/pad-order`, `GET /api/v1/fleet/pad-order/holds`(`routers/vehicle_commands.py:205`), 화면 `fe/plan/use_plan_upload.ts`, `fe/fleet/pad_order_hold_strip.tsx`
- 문제:
  - 등록이 실패해도 경고 토스트만 뜨고 업로드는 성공으로 끝난다. 운용자는 순서 보호 없이 띄울 수 있다. (코드: `fe/plan/use_plan_upload.ts:426`)
  - 등록 내용은 메모리에만 있고 읽어 볼 API가 없다. 지금 무엇이 묶여 있는지 화면이 모른다. (코드: `routers/vehicle_commands.py:205`)
  - 플릿 경로 아래 있지만 실제 주인은 명령 시퀀서다. (코드: `backend/commands/pad_order_sequencer.py`)
- 개선:
  - 시퀀서를 `ops-vehicle`로 옮기고 `watch::changed()`로 기다린다. API도 운용 영역으로 옮긴다. (구조: 실시간 코어)
  - 등록 결과를 임무 업로드 결과에 넣는다. 등록이 실패하면 업로드 화면이 순서 보호 없음 상태를 보이고 확인을 받는다. (원칙: PRODUCT.md 2)
  - 지금 묶인 기체와 층을 읽는 조회와 대기 상태를 운용 WS로 보낸다.
- 안전: A22

### 탑재 장비·기체 설계

#### FLT-12 탑재 장비 모델 조회
- 제품·위치: GCS > 설정 > 탑재 장비, 영역 crate `catalog`(GCS는 읽기)
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 부품 카탈로그의 카메라·짐벌 부품을 탑재 장비 모델로 보여 준다(카메라 사양, 시뮬 사양). `GET /api/v1/payload-registry/models`(`routers/payload_registry.py:171`)
- 문제: 탑재 장비 저장소가 부품 표를 직접 조인한다. (구조: 왜 다시 나누는가)
- 개선:
  - `catalog-api`의 부품 조회를 쓴다. GCS 바이너리에는 카탈로그 읽기만 담고, 새 부품은 Studio에서 만든 카탈로그 스냅샷 파일로 들여온다. (구조: 영역 사이의 공개 인터페이스)
  - 실물 장비는 `PartRef { part_id, version }`으로 가리킨다.

#### FLT-13 탑재 장비 개체 관리
- 제품·위치: GCS > 설정 > 탑재 장비, GCS > 기체 설정 > 탑재 장비, 영역 crate `fleet-registry`
- 사용자: 운용자(읽기), 관리자(쓰기)
- 구분: 개선
- 우선순위: P0
- 현재: 실물 장비 한 대(부품, 짐벌에 따로 단 카메라 부품, 시리얼, 라벨, 메모)를 등록한다. 짐벌·카메라 조합 검사 결과를 붙인다. 시리얼은 감사에 기재 여부만 남긴다. `GET/POST /api/v1/payload-registry/units`, `PUT/DELETE /api/v1/payload-registry/units/{unit_id}`(`routers/payload_registry.py:180`), 화면 `fe/fleet/PayloadUnitRegisterDialog.tsx`, `fe/setup/SettingsPayloadsPage.tsx`
- 문제: 수정 화면이 없다. PUT 클라이언트는 있지만 아무도 부르지 않는다. (코드: `fe/api/payload_registry_api.ts:475`)
- 개선:
  - 수정 화면을 둔다. 장착 중인 장비의 부품을 바꾸면 그 기체의 `payload.camera` 설정 차이를 함께 보인다.
  - 조합 검사는 `catalog-api` 함수로 부른다.

#### FLT-14 장착·탈거
- 제품·위치: GCS > 기체 설정 > 탑재 장비, 영역 crate `fleet-registry`
- 사용자: 운용자(읽기), 관리자(쓰기)
- 구분: 개선
- 우선순위: P0
- 현재: 기체의 자리(primary, secondary)에 장비를 달고 뗀다. MAVLink 컴포넌트 번호(기본 100, 0은 거부)를 정한다. 떼면 행을 지우지 않고 남긴다. 사양이 기대하는 장비와 다르면 `mismatch`로 알린다. 전체 장착 목록도 있다. `GET /api/v1/vehicle-registry/{sysid}/payloads`, `PUT/DELETE /api/v1/vehicle-registry/{sysid}/payloads/{station}`, `GET /api/v1/payload-registry/mounts`(`routers/payload_registry.py:220`), 화면 `fe/fleet/VehiclePayloadPanel.tsx`
- 문제:
  - 자리가 화면에 primary, secondary로 박혀 있다. (코드: `fe/fleet/VehiclePayloadPanel.tsx:59`)
  - 장착이 바뀌면 드론에 보낼 `payload.camera`와 임무 업로드 관문의 카메라 대조가 바뀌는데, 장착 화면에서 그 결과를 바로 보이지 않는다. (코드: `fleet/vehicle_config_push.py:1046`, 구조: 부록 C)
- 개선:
  - 자리 목록을 기체 설계의 장착 위치에서 받는다. 설계가 없으면 지금 두 자리를 기본으로 둔다.
  - 장착·탈거 응답에 설정 차이(`payload.camera`)와 적용 버튼을 붙인다. `payload.camera.`는 비행 중 적용 예외라 그 규칙을 그대로 쓴다.
  - 기체별 목록과 전체 목록을 한 조회(기체 필터 선택)로 합친다.
- 안전: C(`survey_camera_mismatch`), 부록 B(`payload.camera.` 예외)

#### FLT-15 장착 이력 조회
- 제품·위치: GCS > 기체 설정 > 탑재 장비 > 이력, 영역 crate `fleet-registry`
- 사용자: 운용자, 관리자
- 구분: 신규
- 우선순위: P1
- 현재: 탈거는 soft delete라 행과 보정 정보가 남지만 읽는 API가 없다. (코드: `routers/payload_registry.py:253`)
- 문제: 어느 비행에 어떤 카메라가 달려 있었는지 답할 수 없다. 장착 이력은 실물 기체의 사실이라 플릿이 가진다고 정했다. (구조: 영역과 소유 데이터)
- 개선:
  - 기체별, 장비별 장착 이력(달고 뗀 시각, 자리, 부품 판, 누가)을 보인다.
  - 시각으로 조회하는 함수를 `fleet` 공개 인터페이스에 둬서 소티 판정의 카메라 입력이 그 비행 시각의 장착을 쓰게 한다. 조립은 `apps/simi-gcs`.

#### FLT-16 기체 설계 연결
- 제품·위치: GCS > 기체 관리 > 기체 상세 > 사양, 영역 crate `fleet-registry`(형식은 `design-api`)
- 사용자: 운용자(읽기), 관리자(쓰기)
- 구분: 개선
- 우선순위: P1
- 현재: 기체에 사양 판을 지정한다. 지정하면 사양의 카메라·짐벌로 빈 자리를 채우고 결과(`mounted`, `already_matches`, `kept_different`, `no_payload`, `unavailable`)를 알린다. `GET/PUT /api/v1/vehicle-registry/{sysid}/spec-version`(`routers/vehicle_spec_registry.py:222`)
- 문제:
  - 사양 저장소가 GCS DB 안에 있어 현장 GCS가 설계 계산까지 짊어진다. (구조: 왜 다시 나누는가)
  - 화면에 같은 API 클라이언트가 두 벌, 캐시도 두 벌이다. (코드: `fe/api/vehicle_spec_assignment_api.ts:91`, `fe/vehicle_spec/vehicle_spec_api.ts:275`)
- 개선:
  - GCS는 Studio가 내보낸 `VehicleDesign` 파일(내용 해시가 ID)을 들여오고, 기체는 `VehicleDesignRef`와 그 시점 사본을 가진다. 설계 편집은 Studio에서만 한다. (구조: 영역과 소유 데이터)
  - 다른 자리는 건드리지 않고 알리는 지금 장착 맞추기 규칙을 유지한다.
  - 연결된 설계는 FLT-05 하드웨어 항목, FLT-14 자리 목록, FLT-36 파라미터 비교의 원천이 된다.

### 현장·RTK 프로필

#### FLT-17 현장 프로필
- 제품·위치: GCS > 설정 > 현장 프로필, 영역 crate `fleet-config`
- 사용자: 운용자(읽기), 관리자(쓰기)
- 구분: 개선
- 우선순위: P0
- 현재: 현장 단위로 RTK 필수 여부, RTK 프로필, 영상 사용, 기내 녹화, 기체 이름 규칙(`{n}`), 메모를 저장하고 기본 현장 하나를 정한다. 기체 설정의 영상·RTK 값이 여기서 나온다. `GET/POST /api/v1/site-profiles`, `PUT/DELETE /api/v1/site-profiles/{profile_id}`, `POST /api/v1/site-profiles/{profile_id}/default`(`routers/site_profile_registry.py`), 화면 `fe/setup/SettingsSiteProfilesPage.tsx`
- 문제:
  - 쓰는 중인 현장 프로필을 지우면 기체의 `site_profile_id`가 조용히 NULL이 된다. 그 기체들은 영상·RTK를 GCS가 더는 맞추지 않는데 알리지 않는다. (코드: `backend/platform/storage/tables/fleet.py:69`, `fleet/vehicle_desired_config.py:168`)
  - 관리자 잠금 이유와 일부 문구가 번역되지 않은 한국어 고정 문자열이다. (코드: `fe/setup/SettingsSiteProfilesPage.tsx:97`)
- 개선:
  - 삭제 전에 이 프로필을 쓰는 기체 목록을 보이고, 다른 현장으로 옮기거나 현장 없음으로 둘지 고르게 한다. 옮기면 FLT-20 일괄 적용 미리보기로 이어진다. (원칙: PRODUCT.md 2, 3)
  - 기본 현장은 SQLite partial unique index로 하나만 허용한다.
  - 모든 문구를 i18n 카탈로그로 옮긴다.

#### FLT-18 RTK 프로필
- 제품·위치: GCS > 설정 > RTK, 영역 crate `fleet-config`
- 사용자: 운용자(읽기), 관리자(쓰기)
- 구분: 개선
- 우선순위: P0
- 현재: NTRIP caster, 포트, mountpoint, 계정 이름, 쓰기 전용 비밀번호(유지·변경·삭제)를 저장한다. 비밀번호는 비밀 저장소에만 있고 응답에는 있음 여부와 판만 나간다. `user:pass@host` 형태는 거부한다. `GET/POST /api/v1/rtk-profiles`, `PUT/DELETE /api/v1/rtk-profiles/{profile_id}`(`routers/rtk_profile_registry.py`), 화면 `fe/setup/SettingsRtkPage.tsx`
- 문제:
  - 현장 프로필이 쓰는 RTK 프로필을 지우면 현장의 `rtk_profile_id`가 조용히 NULL이 된다. RTK 필수 현장도 그대로 지워진다. (코드: `backend/platform/storage/tables/fleet.py:417`)
  - 잠금 이유가 고정 문자열이다. (코드: `fe/setup/SettingsRtkPage.tsx:112`)
- 개선:
  - 쓰는 현장이 있으면 그 목록을 보이고 확인을 받는다. RTK 필수 현장에서 빠지면 준비 상태(FLT-10)에 바로 드러난다.
  - 비밀번호는 지금처럼 DB가 아니라 비밀 파일에 두고, 백업 번들의 키·비밀에 함께 담는다. (구조: 저장소)

#### FLT-19 NTRIP 연결 시험
- 제품·위치: GCS > 설정 > RTK > 연결 시험, 영역 crate `fleet-setup`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P1
- 현재: 기체가 보낼 것과 같은 NTRIP 요청을 GCS가 한 번 보내 보정 데이터가 오는지 보고, 운용자 조치별로 결과를 나눈다. 비밀번호는 헤더에만 싣는다. `POST /api/v1/rtk-profiles/{profile_id}/test`(`routers/rtk_profile_registry.py:170`, `fleet/ntrip_caster_probe.py`)
- 문제: 시험은 GCS의 망에서 나간다. 기체는 LTE 등 다른 망을 쓰므로 GCS에서 통과해도 기체에서 실패할 수 있다. (코드: `fleet/ntrip_caster_probe.py:3`. 실제 차이는 추정)
- 개선:
  - 결과에 GCS에서 시험했다고 적는다.
  - 같은 화면에 그 프로필을 쓰는 기체들의 실제 RTK fix(준비 상태의 RTK 검사)를 나란히 보인다. (원칙: PRODUCT.md 3)

#### FLT-20 프로필 일괄 적용
- 제품·위치: GCS > 설정 > 현장 프로필·RTK > 기체에 적용, 영역 crate `fleet-config`
- 사용자: 운용자(미리보기), 관리자(적용)
- 구분: 개선
- 우선순위: P0
- 현재: 프로필을 쓰는 기체 전체에 설정을 민다. 미리보기가 대상과 제외 사유를 보이고 `plan_id`(10분)를 준다. 적용은 대상 수가 미리보기와 같아야 시작하고(`plan_stale`), 한 대씩 순차로 돌며 첫 실패에서 멈춘다. 재기동 뒤에는 결과를 모르는 job을 다시 묻기만 한다. 취소는 안 민 기체만 멈춘다. `POST /api/v1/site-profiles/{profile_id}/push/preview`, `POST /api/v1/site-profiles/{profile_id}/push`, `POST /api/v1/rtk-profiles/{profile_id}/push/preview`, `POST /api/v1/rtk-profiles/{profile_id}/push`, `GET /api/v1/config-push/runs`, `GET /api/v1/config-push/runs/{run_id}`, `POST /api/v1/config-push/runs/{run_id}/cancel`(`routers/vehicle_config.py:189`, `fleet/vehicle_config_fanout.py`), 화면 `fe/setup/profile_push_panel.tsx`
- 문제:
  - 실행 기록이 메모리에만 있고 30분 뒤 지워진다. 어제 무엇을 밀었는지 볼 수 없다. (코드: `fleet/vehicle_config_fanout.py:48`, `:236`)
  - 화면이 2 s마다 실행 상태를 묻는다. (코드: `fe/setup/profile_push_panel.tsx`)
  - 현장 단위 서명 강제(FLT-24)가 같은 미리보기→확정 모양을 따로 구현한다. (코드: `fleet/mavlink_signing_operations.py`)
- 개선:
  - 실행과 기체별 결과를 `gcs.db`에 저장하고 프로필 화면에 이력으로 보인다. 재기동 뒤 다시 밀지 않는 규칙은 유지한다. (구조: 저장소)
  - 진행은 플릿 WS로 보낸다.
  - 미리보기→`plan_id`→순차 적용→첫 실패 정지를 공용 실행 모델 하나로 만들고 서명 강제도 그것을 쓴다.
- 안전: 부록 B(설정 Push와 fan-out)

### 설정 동기화·링크 서명

#### FLT-21 기체 설정 상태와 적용
- 제품·위치: GCS > 기체 설정 > 연결, GCS > 운용 > 기체 상세, 영역 crate `fleet-config`
- 사용자: 운용자, 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 조회할 때마다 기체에서 실제 설정을 읽고, GCS 소유 필드(이름, sysid, GCS 주소, 영상, RTK, AI 작업 프로필, MAVLink 서명, 카메라)로 원하는 설정을 합성해 차이, 없는 비밀, 재시작할 서비스를 보인다. 적용은 202와 job 주소를 돌려주고 화면이 job을 폴링한다. 시동 중에는 `ai.`, `payload.camera.`만 바뀐 문서 외에는 거부한다. 오류 코드 32개. `GET /api/v1/vehicles/{sysid}/config`, `POST /api/v1/vehicles/{sysid}/config/push`, `GET /api/v1/vehicles/{sysid}/config/jobs/{job_id}`(`routers/vehicle_config.py:120`, `fleet/vehicle_config_push.py`, `fleet/vehicle_desired_config.py`), 화면 `fe/fleet/vehicle_config_push.tsx`, `vehicle_companion_config_cards.tsx`, `vehicle_config_panel.tsx`
- 문제:
  - 화면은 늘 `restart: true`로 보내고 dry run을 쓰지 않으며 확인 없이 시작한다. 재시작할 서비스는 미리 보이지만 누르는 순간 확인이 없다. (코드: `fe/fleet/vehicle_config_push.tsx:320`)
  - `not_allowed` 오류에서 서버 메시지 문장을 문구 표의 키로 쓴다. (코드: `fe/fleet/config_push_copy.ts:365`)
  - job 상태를 2 s 폴링한다. (코드: `fe/fleet/vehicle_config_push.tsx`)
  - AI 작업 프로필을 할당해도 기체에 가지 않았는데 적용 버튼이 다른 탭에 있었고, 적용 뒤에도 AI가 옛 구성으로 돌았다. (이슈 #603, #604)
- 개선:
  - 오류를 닫힌 enum으로 내고 화면은 코드로만 분기한다. (구조: 기술 스택 API 계약)
  - 적용 전 확인 창에 차이, 재시작할 서비스, 비행 중 적용 가능 여부를 보인다. 재시작 없는 적용은 서버가 그 차이로 판단해 고르게 한다.
  - job 진행은 플릿 WS로 보낸다. 적용 결과는 기체가 보고한 새 digest로 확인한다.
  - 설정을 소유한 화면(AI 작업 프로필, 탑재 장비, 현장)마다 같은 적용 컴포넌트를 둔다. 할당과 기체 보고가 다르면 그 자리에 상태와 적용 버튼이 보인다. (이슈 #603)
  - config digest는 pydantic dump 모양에 묶여 있으므로 `simi-wire`의 계약 벡터로 고정한다. (구조: 드론 wire 계약)
- 안전: 부록 B(설정 Push, `ai.`·`payload.camera.` 예외)

#### FLT-22 설정 적용 승인
- 제품·위치: GCS > 기체 설정 > 연결, 영역 crate `fleet-config`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 운용자가 적용하려면 관리자가 그 원하는 설정의 digest에 묶인 토큰을 승인해야 한다. 원하는 설정이 바뀌면 승인은 무효다(`approval_stale`). `POST /api/v1/vehicles/{sysid}/config/approval`(`routers/vehicle_config.py:148`)
- 문제:
  - 승인 판단 로직이 화면 두 곳에 복제돼 있다. (코드: `fe/fleet/vehicle_config_panel.tsx:71`, `fe/fleet/vehicle_companion_config_cards.tsx:84`)
  - 승인과 기체 한 대 적용은 감사에 남지 않는다. 감사 호출은 일괄 적용과 서명 조작에만 있다. (코드: `fleet/vehicle_config_fanout.py:635`, `fleet/mavlink_signing_operations.py:312`)
- 개선:
  - 승인 규칙은 그대로 둔다. 서버가 응답에 승인 필요 여부와 상태를 실어 화면 판단을 없앤다.
  - 승인(누가, 어떤 digest)과 기체 한 대 적용을 감사에 남긴다.

#### FLT-23 기체 MAVLink 서명
- 제품·위치: GCS > 기체 관리 > 기체 상세 > 링크 서명, 영역 crate `fleet-config`
- 사용자: 운용자(읽기), 관리자(조작)
- 구분: 개선
- 우선순위: P0
- 현재: 기체별 서명 이행 단계(unsigned→key_delivered→fc_signing→enforced), 키 판, 링크 카운터, 경보를 보인다. 관리자는 수신 강제를 켜고 끄고 키를 교체한다. 모든 조작은 지상·disarm에서만. 키 값은 응답에 없다. `GET /api/v1/vehicles/{sysid}/link-signing`, `POST /api/v1/vehicles/{sysid}/link-signing/enforce`, `POST /api/v1/vehicles/{sysid}/link-signing/rotate`(`routers/vehicle_link_signing.py`, `fleet/mavlink_signing_stage.py`, `fleet/mavlink_signing_operations.py`), 화면 `fe/fleet/link_signing_admin_controls.tsx`
- 문제:
  - 운용자에게는 조작 칸이 아무 설명 없이 사라진다. (코드: `fe/fleet/link_signing_admin_controls.tsx:59`)
  - 화면이 3 s마다 묻는다. (코드: `fe/fleet/vehicle_link_signing.ts`)
  - 서명이 없던 때 SiK 라디오로 공중 disarm 주입이 가능했다. 서명은 필수 안전 기능이다. (이슈 #66)
- 개선:
  - 이행 단계 판정(순수 함수)을 그대로 옮기고 시험으로 고정한다.
  - 운용자에게는 상태를 읽기 전용으로 보이고 조작은 관리자만 할 수 있다고 적는다.
  - 단계 변화는 플릿 WS로 보낸다. 서명 키링과 재생 창은 `simi-mavlink`로 옮긴다. (구조: 기술 스택 MAVLink)
- 안전: A16, 부록 B(MAVLink 서명 키 적용과 강제)

#### FLT-24 현장 단위 서명 강제
- 제품·위치: GCS > 설정 > 현장 프로필 > 링크 서명, 영역 crate `fleet-config`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P1
- 현재: 현장의 기체 전체에 수신 강제를 켜거나 끈다. 미리보기가 대상 sysid를 보이고, 확정은 그 목록(`expected_sysids`)과 같을 때만 한다. `POST /api/v1/site-profiles/{profile_id}/link-signing/enforce/preview`, `POST /api/v1/site-profiles/{profile_id}/link-signing/enforce`(`routers/vehicle_link_signing.py:66`), 화면 `fe/fleet/site_link_signing_panel.tsx`
- 문제: 운용자에게 칸이 설명 없이 숨는다. (코드: `fe/fleet/site_link_signing_panel.tsx:55`)
- 개선: FLT-20 공용 실행 모델로 옮겨 이력을 남긴다. 기체마다 disarm 확인은 `ArmedGuard`로 한다.
- 안전: 부록 B(MAVLink 서명 키 적용과 강제)

### 동반 컴퓨터

#### FLT-25 연결 설정 마법사
- 제품·위치: GCS > 기체 설정 > 연결, 영역 crate `fleet-setup`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P1
- 현재: 목표, 처음 연결 방법, 오토파일럿, 통합 방식(MAVLink, MAVROS, DDS), 통신 수단, 망 구성, 동반 컴퓨터 같은 질문에 답하면 비밀을 뺀 설정 계획을 결정적으로 만든다. 기체가 온라인일 필요가 없다. `GET /api/v1/vehicles/{vehicle_id}/connection-wizard`, `POST /api/v1/vehicles/{vehicle_id}/connection-wizard/preview`(`routers/connection_setup_wizard.py`, `fleet/connection_setup_wizard_service.py`), 화면 `fe/fleet/ConnectionSetupWizard.tsx`
- 문제:
  - GET은 화면이 부르지 않는다. 빈 답의 preview와 같다. (코드: `routers/connection_setup_wizard.py:19`)
  - 마법사가 링크 목록을 1 s마다 받는다. (코드: `fe/fleet/ConnectionSetupWizard.tsx:46`)
- 개선:
  - 연산을 preview 하나로 줄인다.
  - 계획의 결과가 FLT-26 프로비저닝 요청과 RTK·현장 프로필 선택으로 바로 이어지게 한다. (원칙: PRODUCT.md 4)
  - 링크 상태는 운용 WS 구독으로 받는다.

#### FLT-26 동반 컴퓨터 프로비저닝
- 제품·위치: GCS > 기체 설정 > 연결, 영역 crate `fleet-agent`
- 사용자: 운용자(미리보기), 관리자(적용)
- 구분: 개선
- 우선순위: P1
- 현재: 동반 컴퓨터 능력을 읽고, Wi-Fi·LTE APN·VPN 프로필 참조와 서비스(link, ntrip)를 미리보기·적용한다. 시동 중이거나 시동 상태를 모르면 미리보기와 적용을 거절한다. job은 1 s 폴링. `GET /api/v1/vehicles/{vehicle_id}/companion-agent/capabilities`, `POST /api/v1/vehicles/{vehicle_id}/companion-agent/preview`, `POST /api/v1/vehicles/{vehicle_id}/companion-agent/jobs`, `GET /api/v1/vehicles/{vehicle_id}/companion-agent/jobs/{job_id}`(`routers/companion_provisioning.py`)
- 문제:
  - 화면의 서비스 목록이 link, ntrip으로 박혀 있다. 드론이 그 밖의 값을 422로 거부한다는 주석뿐이다. (코드: `fe/fleet/ConnectionSetupWizard.tsx:168`)
  - 실패를 모두 503 또는 502 하나로 낸다. (코드: `routers/companion_provisioning.py:69`)
- 개선:
  - 서비스 목록을 능력 응답에서 받는다.
  - 실패를 닫힌 enum으로 나눈다(닿지 않음, 위조 응답, 거부, 능력 없음).
  - job 진행을 플릿 WS로 보낸다. `request_id` 멱등은 유지한다.
- 안전: 부록 B(동반 컴퓨터 프로비저닝)

#### FLT-27 방금 찍은 사진
- 제품·위치: GCS > 운용 > 촬영 카드, 영역 crate `fleet-agent`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P1
- 현재: 기체 에이전트의 캡처 폴더 목록(최대 200)과 사진 바이트를 GCS가 중계한다. 사진은 `<img>`가 쿠키로 받는다. `GET /api/v1/vehicles/{vehicle_id}/companion-agent/captures`, `GET /api/v1/vehicles/{vehicle_id}/companion-agent/captures/{name}`(`routers/companion_captures.py`), 화면 `fe/fleet/DraggableCaptureCard.tsx`
- 문제: 화면이 404를 모두 캡처 미구성으로 읽는다. 닿지 않음, 못 읽음, 미구성이 섞인다. (코드: `fe/api/companion_capture_api.ts:22`, 이슈 #562와 같은 문제)
- 개선: 오류를 닫힌 enum으로 나눠 이유를 한 줄로 보인다. 사진 경로는 서버가 주는 URL을 계속 쓴다.

### 오토파일럿 설정

#### FLT-28 파라미터 목록과 다시 받기
- 제품·위치: GCS > 기체 설정 > 파라미터, 영역 crate `fleet-setup`
- 사용자: 운용자(읽기), 관리자(다시 받기)
- 구분: 개선
- 우선순위: P0
- 현재: 받아 둔 파라미터 목록을 보인다. 받기 전과 빈 목록을 나눠 말하고, 해석하지 못한 이름은 따로 보인다. 연결되면 자동으로 받는다. 다시 받기는 HTTP 요청 하나가 끝날 때까지 기다린다. `GET /api/v1/vehicles/{vehicle_id}/parameters`, `POST /api/v1/vehicles/{vehicle_id}/parameters/refresh`(`routers/vehicle_parameters.py:75`, `fleet/vehicle_parameters/vehicle_parameter_service.py`), 화면 `fe/fleet/VehicleParameterModal.tsx`(`ParameterBody`)
- 문제:
  - 다시 받기가 실기체에서 분 단위로 걸리는데 진행 표시 없이 요청 하나로 기다린다. (코드: `routers/vehicle_parameters.py:85`, `fe/api/vehicle_parameter_api.ts:64`)
  - 받는 동안 화면이 2 s마다 목록을 묻는다. (코드: `fe/fleet/VehicleParameterModal.tsx`)
  - 목록이 말없이 300줄에서 잘린다. (코드: `fe/fleet/VehicleParameterModal.tsx:39`, `:120`)
- 개선:
  - 받기를 기체 actor의 작업으로 바꾸고 받은 수/전체 수를 운용 WS로 보낸다. 끝나면 목록이 바뀌었다는 이벤트를 보낸다. (구조: 실시간 코어)
  - 전체 목록을 가상 스크롤과 검색으로 보인다. 자르지 않는다.
  - PX4 정수 파라미터 비트캐스트 인코딩은 Python fixture로 비교한다. (이슈 #104)
- 안전: A17(`(sys, param)` 단일 비행)

#### FLT-29 파라미터 설명과 묶음 화면
- 제품·위치: GCS > 기체 설정 > 센서·조종기·안전·전원·기체 탭, 영역 crate `fleet-setup`
- 사용자: 운용자
- 구분: 유지
- 우선순위: P0
- 현재: 펌웨어별 파라미터 설명(단위, 범위, 값 이름)과, 탭마다 보여 줄 파라미터 묶음을 준다. 펌웨어를 모르면 묶음만 못 세우고 목록은 그대로 쓴다. `GET /api/v1/vehicles/{vehicle_id}/parameters/metadata`, `GET /api/v1/vehicles/{vehicle_id}/parameters/sections`(`routers/vehicle_parameters.py:91`), 화면 `fe/fleet/CuratedSetupBody.tsx`, `use_curated_setup.ts`
- 문제: 없음
- 개선: 그대로. 정적 메타데이터(7파일, 6.7 MB)를 압축해 바이너리에 넣고 펌웨어 판별로 고른다. (findings.md 정적 데이터)

#### FLT-30 파라미터 쓰기
- 제품·위치: GCS > 기체 설정 > 파라미터와 묶음 탭, 영역 crate `fleet-setup`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 받아 둔 목록에 있는 이름만, 그 타입으로 인코딩해 한 개씩 쓴다. 기체 에코가 다르면 실패이고, 클램프됐으면 그 한 개를 다시 읽는다. 결과는 로그에만 남는다. `PUT /api/v1/vehicles/{vehicle_id}/parameters/{name}`(`routers/vehicle_parameters.py:105`, `fleet/vehicle_parameters/vehicle_parameter_service.py:165`), 화면 `fe/fleet/VehicleParameterModal.tsx`, `ParameterValueRow.tsx`, `use_curated_setup.ts`
- 문제:
  - 시동 상태를 서버도 화면도 보지 않는다. 비행 중에도 파라미터를 쓸 수 있다. 부록 B는 파라미터 쓰기를 시동 상태 차단 대상으로 정했다. (코드: `fleet/vehicle_parameters/vehicle_parameter_service.py:165`, 구조: 부록 B)
  - 설명의 범위를 넘는 값도 쓰기 버튼 문구만 바뀌고 그대로 쓴다. 서버 검사는 타입 범위뿐이다. (코드: `fe/fleet/VehicleParameterModal.tsx:390`, `:466`)
  - 묶음 탭의 적용은 한 개씩 쓰다 첫 실패에서 멈춰 반쯤 쓴 상태로 남는다. 되돌릴 방법이 없다. (코드: `fe/fleet/use_curated_setup.ts:164`)
  - 기체 형상을 바꾸는 쓰기인데 감사 기록이 없다. 로그(`VehicleParameterWritten`)에만 남는다. (코드: `fleet/vehicle_parameters/vehicle_parameter_service.py:184`)
- 개선:
  - 모든 쓰기 앞에 `ArmedGuard`를 둔다. 막은 이유를 그 줄에 보인다. 이 위치를 부록 B 전수 목록 시험에 넣는다.
  - 범위를 넘는 값은 별도 확인을 받고 감사에 그 사실을 남긴다.
  - 여러 개 쓰기는 설정 마법사처럼 변경 목록과 `plan_digest`를 먼저 만들고 확인 뒤 쓴다. 쓰기 전 값을 저장해 두고, 중간에 멈추면 쓴 줄과 못 쓴 줄을 보이며 이전 값으로 되돌리는 버튼을 준다.
  - 파라미터 쓰기를 감사에 남긴다(이름, 이전 값, 새 값, 수락 여부). 이 키들을 감사 허용 목록에 더한다.
- 안전: 부록 B(파라미터 쓰기), A17

#### FLT-31 센서·조종기 보정
- 제품·위치: GCS > 기체 설정 > 센서, 조종기, 영역 crate `fleet-setup`
- 사용자: 운용자(읽기), 관리자(조작)
- 구분: 개선
- 우선순위: P0
- 현재: 자이로, 수평, 나침반, 가속도(6자세), 조종기 보정을 시작하고 기체가 하는 말을 옮겨 적는다. 보정값은 기체가 계산한다. 조종기는 `RC_CHANNELS`를 보며 중립을 잡고 적용한다. 취소는 늘 있고, 진행 중인 세션은 지우지 않는다. 두 관제석이 동시에 보정하지 못하게 막는다. `GET/POST/DELETE /api/v1/vehicles/{vehicle_id}/calibration`, `POST .../calibration/position`, `.../neutral`, `.../apply`, `.../cancel`(`routers/vehicle_calibration.py`, `fleet/vehicle_calibration/vehicle_calibration_service.py`), 화면 `fe/fleet/vehicle_calibration_procedure.tsx`
- 문제:
  - 시작할 때 `armed is True`만 막는다. 시동 상태를 모르거나 오래된 값이면 그대로 시작한다. (코드: `fleet/vehicle_calibration/vehicle_calibration_service.py:145`)
  - 보정이 없을 때도 화면이 1 s마다 세션을 묻는다. (코드: `fe/fleet/vehicle_calibration_procedure.tsx:63`, `:85`)
  - 보정 결과가 감사에 남지 않는다. (코드: `routers/vehicle_calibration.py`)
- 개선:
  - 시작과 조종기 적용 앞에 `ArmedGuard`를 둔다.
  - 세션을 기체 actor가 MAVLink 수신으로 갱신하고 변화만 운용 WS로 보낸다. 마감 규칙(기체가 끝났다고 말하지 않음)은 그대로 둔다.
  - 끝난 세션의 종류, 결과, 시각을 감사와 FLT-37 기체 이력에 남긴다.
- 안전: 부록 B(보정 시작은 새 적용 위치로 추가 제안), A17

#### FLT-32 오토파일럿 재부팅
- 제품·위치: GCS > 기체 설정 > 개요·센서, 영역 crate `fleet-setup`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 오토파일럿을 재부팅하고 받아 둔 파라미터와 보정 세션을 버린다. 자동으로는 부르지 않는다. `POST /api/v1/vehicles/{vehicle_id}/calibration/reboot`(`routers/vehicle_calibration.py:99`)
- 문제:
  - 서버는 `armed is True`만 막는다. 시동 상태를 모르면 재부팅을 보낸다. 부록 B는 보정 재부팅을 시동 상태 모름까지 거부하라고 정했다. (코드: `fleet/vehicle_calibration/vehicle_calibration_service.py:292`, 구조: 부록 B)
  - 화면 버튼은 한 번 누르면 확인 없이 나간다. (코드: `fe/fleet/vehicle_calibration_procedure.tsx:309`)
- 개선:
  - `ArmedGuard`를 부른다.
  - 링크가 몇 초 끊긴다는 확인 창을 둔다.
  - 기체가 돌아오면 actor가 파라미터를 다시 받는다.
  - 재부팅을 보정 경로가 아니라 기체 유지보수 연산으로 둔다.
- 안전: 부록 B(보정 재부팅)

#### FLT-33 ESC 보정
- 제품·위치: GCS > 기체 설정 > 모터, 영역 crate `fleet-setup`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P1
- 현재: 전용 API가 없다. 화면이 `ESC_CALIBRATION`을 3으로 쓰고 파라미터를 다시 받는다. FLT-30의 PUT을 쓴다. 화면 `fe/fleet/EscCalibrationPanel.tsx`
- 문제:
  - ArduPilot 값으로 박혀 있고, 파라미터가 없으면 패널이 말없이 사라진다. (코드: `fe/fleet/EscCalibrationPanel.tsx:21`, `:33`)
  - 다음 부팅에 모터를 돌리는 설정인데 시동 상태 차단 없이 파라미터 쓰기로 나간다. (코드: `fe/fleet/EscCalibrationPanel.tsx`, FLT-30)
- 개선:
  - `fleet-setup`에 전용 절차를 둔다. 펌웨어 프로필로 지원 여부를 판정하고, 없으면 이유를 보인다.
  - 프로펠러 제거 확인과 `ArmedGuard`를 거친 뒤에만 쓴다. (원칙: PRODUCT.md 2)
- 안전: 부록 B(파라미터 쓰기)

#### FLT-34 설정 마법사
- 제품·위치: GCS > 기체 설정 > 마법사, GCS > 기체 설정 > 전원, GCS > 기체 등록 마법사 > 결과, 영역 crate `fleet-setup`
- 사용자: 운용자(미리보기), 관리자(적용)
- 구분: 개선
- 우선순위: P0
- 현재: 설정 방식, 기체 종류, 배터리, 실내 비행, 조종기, GCS 링크 같은 질문에 답하면 기체 값을 읽어 미리 채우고 작은 파라미터 변경 목록을 만든다. 적용은 확인한 `plan_digest`와 같아야 하고, 시동 중이거나 시동 상태를 모르거나 링크가 끊겼으면 거부한다. 멈춘 적용은 어디까지 썼는지 알린다. `GET /api/v1/vehicles/{vehicle_id}/setup-wizard`, `POST /api/v1/vehicles/{vehicle_id}/setup-wizard/preview`, `POST /api/v1/vehicles/{vehicle_id}/setup-wizard/apply`(`routers/vehicle_setup_wizard.py`, `fleet/vehicle_setup_wizard/`), 화면 `fe/fleet/vehicle_setup_wizard_pane.tsx`, `VehicleSetupWizard.tsx`
- 문제:
  - 마법사 화면이 두 벌이다(전체판, 배터리 전용 축약판). (코드: `fe/fleet/VehicleSetupWizard.tsx`, `fe/fleet/vehicle_setup_wizard_pane.tsx`)
  - 전원 탭이 배터리 전압 하나를 읽으려고 preview POST를 2 s마다 부른다. (코드: `fe/fleet/vehicle_setup_power_values.tsx:30`)
  - 멈춘 적용의 쓴 줄 정보가 오류 메시지 문장에만 있다. (코드: `routers/vehicle_setup_wizard.py:51`)
  - GET은 화면이 부르지 않는다. (코드: `routers/vehicle_setup_wizard.py:54`)
- 개선:
  - 화면을 하나로 합치고 배터리만 묻는 진입점은 질문 묶음 필터로 둔다.
  - 실시간 값은 기체 스냅샷 WS에서 읽는다.
  - 멈춘 적용은 구조화된 결과(쓴 줄, 못 쓴 줄, 이전 값)로 내고 FLT-30과 같은 되돌리기를 준다.
  - 연산은 preview와 apply 둘로 줄인다.
  - 시동 상태 차단은 지금 판정(링크 끊김, 시동 관측이 오래됨 포함)을 `ArmedGuard`로 옮긴다. 질문 표와 안전 파라미터 규칙은 데이터 그대로 옮기고 Python fixture로 변경 목록을 비교한다.
- 안전: 부록 B(파라미터·설정 마법사 쓰기)

#### FLT-35 기준 기체 설정 복제
- 제품·위치: GCS > 기체 설정 > 마법사 > 복제, 영역 crate `fleet-setup`
- 사용자: 운용자(보기), 관리자(적용)
- 구분: 개선
- 우선순위: P1
- 현재: 기체와 맞는 airframe 기준 설정(20 KB 정적 데이터)을 찾아 근거와 함께 보이고 적용한다. 안전 항목이 들어간 기준은 거부한다. `GET /api/v1/vehicles/{vehicle_id}/setup-wizard/baselines`, `POST /api/v1/vehicles/{vehicle_id}/setup-wizard/baselines/{baseline_id}/apply`(`routers/vehicle_setup_wizard.py:69`, `backend/contracts/airframe_baselines.py`)
- 문제: 두 연산 모두 화면이 부르지 않는다. 적용은 도우미 승인 카드에서만 쓰인다. 화면에서는 기준이 선택지 제목으로만 보인다. (코드: `fe/assistant/assistant_card_routes.ts:16`, `fe/fleet/vehicle_setup_wizard_pane.tsx:106`)
- 개선:
  - 마법사의 복제 단계에서 맞는 기준과 근거, 변경 목록을 보이고 같은 `plan_digest` 확인으로 적용한다.
  - 안전 항목 거부 규칙은 유지한다. 도우미는 같은 서비스 함수를 부른다. (구조: 영역과 소유 데이터)
- 안전: 부록 B(파라미터·설정 마법사 쓰기)

#### FLT-36 설계 대비 파라미터 비교
- 제품·위치: GCS > 기체 설정 > 파라미터 > 설계와 비교, 영역 crate `fleet-setup`(설계는 `design-api`)
- 사용자: 관리자, 엔지니어
- 구분: 신규
- 우선순위: P2
- 현재: 없음. Studio의 기체 설계는 PX4 airframe·파라미터를 만든다. 실물 기체는 설계 사본을 가진다. (구조: 영역과 소유 데이터)
- 문제: 실물 FC 값이 설계가 의도한 값과 다른지 볼 길이 없다. 현장에서는 기준 복제(FLT-35)만 있다.
- 개선:
  - 연결된 `VehicleDesign`의 파라미터와 받아 둔 기체 값을 나란히 보이고 다른 줄만 고른다.
  - 고른 줄은 FLT-30의 변경 목록으로 넘긴다. 안전 파라미터 규칙에 걸리는 줄은 넘기지 않는다.
- 안전: 부록 B(파라미터 쓰기)

### 공통

#### FLT-37 기체 이력
- 제품·위치: GCS > 기체 관리 > 기체 상세 > 이력, 영역 crate `fleet-registry`(감사 읽기는 공용)
- 사용자: 운용자, 관리자
- 구분: 신규
- 우선순위: P1
- 현재: 등록, 장치, sysid 배정, 탑재 장비, 프로필, 일괄 적용, 서명 조작은 감사 기록을 남기지만 기체 상세에서 볼 수 없다. 파라미터 쓰기, 보정, 팀 변경, 기체 한 대 설정 적용과 승인은 남기지 않는다. (코드: `backend/platform/storage/audit_log.py`, `fleet/adapters/` 중 `record_audit_event` 호출 파일)
- 문제: 기체에 무엇을 언제 누가 바꿨는지 한 곳에서 볼 수 없다. 현장에서 사고 원인을 찾을 때 로그 파일을 뒤져야 한다. (원칙: PRODUCT.md 3, 5)
- 개선:
  - 플릿 쓰기 연산 전부(FLT-03~06, 09, 13~14, 16~18, 20~24, 26, 30~35)가 감사에 대상 기체 sysid를 남긴다.
  - 기체 상세에 시각순 이력(페어링, 설정 적용, 파라미터 변경, 보정, 장착, 서명 단계)을 보인다.
  - 감사 저장과 조회 API는 플랫폼(`plt`)의 것을 쓰고, 여기서는 기체 필터와 화면만 정한다.

### 영역 요약
- 시동 상태 차단을 `ops-api::ArmedGuard` 하나로 모은다. 지금 빠져 있는 파라미터 쓰기와 ESC 보정, 모름을 통과시키는 보정 시작·재부팅을 막고, 페어링 해제와 등록 삭제에도 같은 규칙을 더한다.
- 폴링(후보 2 s, 준비 상태 3 s, 서명 3 s, job 1~2 s, 보정 1 s, 파라미터 2 s)을 플릿·운용 WS 생성 타입 이벤트로 바꾸고, 오래 걸리는 받기·적용은 진행이 보이는 작업으로 만든다.
- 여러 단계 쓰기(등록 삭제, 팀 저장, 묶음 파라미터 쓰기, 일괄 적용 기록)를 한 트랜잭션이나 `plan_digest` 확인과 되돌리기로 묶는다. 적용 실행 이력은 SQLite에 남긴다.
- 저장소 없음 이중 모드를 지우고, 기체 설계와 카탈로그는 Studio가 만든 파일을 들여와 읽기만 한다. 시뮬 기체는 `sim-api` 호스트 포트로만 받는다.
- 오류 코드를 기능별 닫힌 enum으로 내고, 감사를 플릿 쓰기 전부로 넓혀 기체 이력 한 화면으로 보인다.
