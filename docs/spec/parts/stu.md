## Studio (부품 카탈로그·기체 설계·월드·시뮬·검증)

- 경로 표기: 기존 저장소 `dx-sky_gcs` 기준 상대 경로. 드론 저장소는 `dx-sky_drone/`으로 시작한다.
- 이 영역의 기준: 기체와 월드의 정의는 Simi 데이터(`VehicleDesign`, `WorldPackage`)에 있고, 엔진(Gazebo, 이후 Isaac Sim)은 그것을 받아 그리고 실행만 한다 (구조: 영역과 소유 데이터).

### 부품 카탈로그

#### STU-01 부품 종류와 입력 항목표
- 제품·위치: Studio > Vehicle > 부품 (GCS는 읽기), 영역 crate `catalog`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 부품 종류 9개(motor, propeller, frame, battery, esc, misc_payload, camera, gimbal, gimbal_camera)와 종류별 항목 이름·형식·범위·선택지를 준다. 화면이 이 표로 입력 칸을 그린다. `GET /api/v1/part-kinds`, `backend/fleet/part_registry/part_fields.py`, `frontend/src/fleet/parts_registry/part_kind_view.ts`
- 문제:
  - 서버 표를 받으면서도 화면이 사본을 따로 둔다. 사양 항목 범위, 프레임 로터 배치가 그렇다 (코드: `frontend/src/vehicle_spec/vehicle_spec_items.ts:3`, `frontend/src/fleet/parts_registry/frame_rotor_layout.ts:2`)
  - 표에 단위·표시 이름이 없어 화면이 문구 체계 두 벌로 붙인다 (코드: `frontend/src/vehicle_spec/vehicle_spec_copy.ts` 774줄과 `useTranslate` 카탈로그를 한 화면에서 함께 씀)
  - `mesh_asset_id` 칸은 받아 두기만 하고 아무도 안 쓴다. 3D 조립 화면은 메시가 없어 단순 도형으로 그린다 (코드: `part_fields.py` `_MESH` 주석, `frontend/src/vehicle_spec/part_assembly_scene.ts:3`)
- 개선:
  - 항목표를 Rust 타입 하나에서 만들고 단위, 표시 이름 키, 설명 키, 근거 필요 여부까지 싣는다. 화면 사본(범위, 로터 배치, 선택지)은 지운다 (구조: 기술 스택 API 계약)
  - 부품 종류와 항목을 닫힌 enum으로 OpenAPI에 낸다. 생성 클라이언트가 종류별 입력 타입을 가진다
  - `mesh_asset_id`에 glTF 외형 파일을 실제로 붙인다. 3D 조립 화면과 엔진 출력기의 시각 메시로만 쓰고, 질량·관성·충돌은 지금처럼 치수 값으로 계산한다

#### STU-02 부품 목록과 상세
- 제품·위치: Studio > Vehicle > 부품, 영역 crate `catalog`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 종류·출처(catalog/user)로 거르고 최신 버전 값, 물리 검사, 사진 요약을 함께 준다. 상세 조회는 화면 호출자가 없다. `GET /api/v1/parts`, `GET /api/v1/parts/{part_id}`, `frontend/src/fleet/parts_registry/part_list.tsx`
- 문제:
  - 사양 화면이 옛 부품 버전 이름을 붙이려고 부품마다 버전 목록을 다시 부른다(N+1) (코드: `frontend/src/vehicle_spec/vehicle_spec_queries.ts:106`)
  - 목록을 줄 때마다 모든 부품의 물리 검사를 다시 계산한다 (코드: `backend/api/routers/part_registry.py:111`)
  - 지워진 부품 버전을 가리키는 사양은 이전 부품이라는 일반 이름으로만 보인다 (코드: `frontend/src/vehicle_spec/vehicle_spec_detail.tsx:214`)
- 개선:
  - `PartRef { id, revision }` 여러 개를 한 번에 풀어 주는 조회를 둔다. 사양 화면과 GCS 탑재 장비 화면은 이것만 부른다 (구조: 영역과 소유 데이터)
  - 물리 검사 결과는 버전을 저장할 때 한 번 계산해 같이 저장한다. 버전이 불변이라 결과도 불변이다
  - 상세 조회는 Studio 부품 주소(딥 링크)와 VehicleDesign 부품표에서 쓴다
  - 참조된 부품 버전은 지우지 않으므로(STU-03) 이름이 늘 풀린다

#### STU-03 사용자 부품 등록·이름 변경·삭제
- 제품·위치: Studio > Vehicle > 부품, 영역 crate `catalog`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 관리자가 종류·제조사·모델명과 항목 값(값마다 근거 등급과 근거 정보)을 넣어 부품을 만든다. 사용자 부품만 지운다. 카탈로그 부품은 복제해서 고친다. `POST /api/v1/parts`, `DELETE /api/v1/parts/{part_id}`, `frontend/src/fleet/parts_registry/part_detail.tsx`
- 문제:
  - 이미 만든 부품의 제조사·모델명 칸이 편집되는데 저장 요청에 이름이 없어 바뀌지 않는다 (코드: `frontend/src/fleet/parts_registry/part_detail.tsx:285-295`, `backend/api/routers/part_registry.py:71-78`)
  - 삭제가 행을 바로 지운다. 탑재 장비 개체와 장착 이력이 부품을 가리키고, 임무 업로드 관문이 그 카메라 사양을 읽는다 (구조: 영역과 소유 데이터, 부록 C) (코드: `backend/fleet/adapters/postgres_part_registry_store.py:168`)
- 개선:
  - 이름 변경을 별도 연산으로 둔다. 이름은 버전과 무관한 부품 속성이다. 충돌은 `part_name_taken`
  - 어디서든 참조된 부품은 지우지 않고 보관 상태로 바꾼다. 목록과 고르기에서 빠지고 옛 버전 조회는 된다. 참조가 없을 때만 실제로 지운다
  - 오류 코드는 닫힌 enum(`invalid_part`, `part_name_taken`, `part_catalog_read_only`, `part_not_found`)으로 OpenAPI에 낸다
- 안전: 부록 C(`survey_camera_mismatch`가 장착 이력에서 부품 카메라 사양을 읽는다)

#### STU-04 부품 값 버전과 물리 검사
- 제품·위치: Studio > Vehicle > 부품, 영역 crate `catalog`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 값을 고치면 새 버전이 되고, `base_version`이 최신이 아니면 409 `part_outdated`다. 버전마다 물리 일관성 검사(오류·경고·미확인)와 프로펠러 계수 어림값을 붙인다. `GET /api/v1/parts/{part_id}/versions`, `POST /api/v1/parts/{part_id}/versions`, `backend/fleet/part_registry/physical_consistency_checks.py`
- 문제:
  - 부품 버전 이력 화면이 없다. 버전 목록 API는 사양 화면이 옛 버전 이름을 붙일 때만 쓴다 (코드: `frontend/src/vehicle_spec/vehicle_spec_composition_api.ts:391`)
  - 고친 값은 저장해야 검사된다. 입력 중에는 오류를 못 본다 (코드: `frontend/src/fleet/parts_registry/part_physical_checks.tsx`)
- 개선:
  - 부품 상세에 버전 이력, 두 버전 값 비교, 그 버전을 쓴 사양 버전 역참조를 둔다
  - 저장 없이 검사만 하는 초안 검사 연산을 둔다. 화면은 입력 중에 결과를 보인다 (원칙: 전달력이 먼저)
  - 낙관적 잠금(`base_version`)은 그대로

#### STU-05 카탈로그 적재와 카탈로그로 전환
- 제품·위치: Studio > Vehicle > 부품, 영역 crate `catalog`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 앱에 실린 카탈로그 JSON 12개(4.2 MB)와 사진 168장을 기동 때 등록부에 맞춘다(멱등). 같은 종류·제조사·모델명의 사용자 부품이 있으면 그 카탈로그 항목은 건너뛴다. 전환은 사용자 부품을 지우고 가려진 카탈로그 부품으로 바꾼다. `POST /api/v1/parts/{part_id}/switch-to-catalog`, `backend/fleet/part_catalog/part_catalog_sync.py`, `frontend/src/fleet/parts_registry/part_shadowed_catalog_notice.tsx`
- 문제:
  - 카탈로그가 코드 폴더에 있어 값 하나를 고쳐도 설치본을 다시 만든다 (코드: `backend/fleet/part_catalog/catalog_data/`)
  - 카탈로그에 판이 없어 어느 카탈로그 내용으로 계산한 사양인지 기록되지 않는다 (이슈 #824: 기준 데이터 해시·모델 버전 기록)
  - 이름만 같으면 사용자 부품이 카탈로그 항목을 가리고, 그 사실은 부품 상세를 열어야 보인다 (코드: `backend/api/routers/part_registry.py:121-126`)
- 개선:
  - 카탈로그를 판 번호와 내용 해시가 있는 데이터 묶음으로 바꾼다. 앱에 기본 판이 들어 있고 Studio는 새 판을 들여온다. 부품 버전은 어느 카탈로그 판에서 왔는지 적는다
  - 가려진 카탈로그는 적재 요약과 목록 필터로 바로 보인다
  - 전환 뒤 옛 사용자 부품은 참조가 있으면 STU-03 규칙대로 보관한다. 사양 버전은 불변이라 옛 부품 버전을 계속 가리킨다

#### STU-06 부품 사진
- 제품·위치: Studio > Vehicle > 부품, 영역 crate `catalog`
- 사용자: 엔지니어
- 구분: 유지
- 우선순위: P0
- 현재: 사용자 부품에 jpeg·png·webp 사진을 최대 8장(장당 10 MB) 올리고, 바꾸고, 지우고, 대표 사진을 정한다. 원본과 썸네일을 내려준다. 카탈로그 부품은 실려 온 사진만 쓴다. `GET/POST /api/v1/parts/{part_id}/photos`, `PUT/DELETE /api/v1/parts/{part_id}/photos/{photo_id}`, `.../file`, `.../thumbnail`, `.../primary`, `backend/api/routers/part_photos.py`, `frontend/src/fleet/parts_registry/part_photo_panel.tsx`
- 문제: 없음
- 개선: 그대로. 메타데이터만 SQLite로 옮기고 파일은 `var/part-photos`에 둔다 (구조: 저장소)

#### STU-07 부품 근거와 신뢰 정보
- 제품·위치: Studio > Vehicle > 부품, 영역 crate `catalog`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 부품 값마다 근거 등급(estimated, datasheet, log_calibrated, test_verified)과 근거 정보(출처·확보 방법·조건·불확실성·상충 출처)를 둔다. 신뢰 프로필은 파라미터·지표마다 모델 상세도, 데이터 신뢰도, 구현 검증, 실측 검증 네 축을 합치지 않고 보인다. `GET /api/v1/parts/{part_id}/credibility-profile`, `backend/fleet/part_credibility/`, `frontend/src/fleet/parts_registry/part_credibility_section.tsx` (이슈 #806, #808)
- 문제:
  - 구현 검증 축을 저장소에 실린 요약 파일에서 읽는다. 엔지니어가 검증을 돌려도 프로필이 바뀌지 않는다 (코드: `backend/fleet/part_credibility/verification_summary.json`, `verification_summary.py`)
  - 모델 상세도 표가 Gazebo 코드 기준 상수라 엔진이 늘면 맞지 않는다 (코드: `backend/fleet/part_credibility/fidelity_components.py`)
  - 실측 검증은 모든 행이 기준 데이터 없음이다 (코드: `docs/references/part_credibility_profile.md`)
- 개선:
  - 구현 검증과 실측 검증 축을 Validation 기록(STU-40)에서 읽는다. 결과가 생기면 프로필이 바로 바뀌고 칸마다 근거 기록으로 이동한다
  - 모델 상세도는 엔진 출력기마다 선언한다. 같은 파라미터의 엔진별 상세도가 보인다
  - 네 축을 합치지 않는 원칙과 기준 없으면 합격 아님 규칙은 그대로 (이슈 #806, #809)

#### STU-08 항공전자·동반 컴퓨터 부품
- 제품·위치: Studio > Vehicle > 부품, 영역 crate `catalog`, `vehicle-model`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 없음. 항공전자 전력은 FC·GPS·텔레메트리·RC·ESC 제어부의 고정 어림값이고 사용자가 넣을 수 없다. 동반 컴퓨터는 부품에도 전력 계산에도 없다 (코드: `backend/fleet/vehicle_spec_composition/non_motor_power.py` 머리말, 카탈로그와 조합 코드에 Jetson·companion 항목 없음)
- 문제:
  - Simi 드론는 `dx-sky_drone`을 Jetson에 올려 쓰는데 그 전력이 호버 전류, 비행시간, 시뮬 배터리 계산에서 빠진다 (원칙: PRODUCT.md Product Purpose). 빠지는 양은 FC 어림값보다 크다(추정)
  - 질량·장착 위치를 `misc_payload`로 따로 넣어야 해서 빠뜨리기 쉽다 (코드: `part_fields.py` misc_payload)
- 개선:
  - `flight_controller`, `gnss`, `radio`, `companion_computer` 종류를 더한다. 항목은 질량, 치수, 장착 위치, 평균·최대 전력
  - 조합에서 고르지 않으면 지금 어림값을 쓰고 어림이라고 표시한다. 고르지 않은 조합의 결과는 지금과 같다

#### STU-09 카탈로그 스냅샷 내보내기·들여오기
- 제품·위치: Studio > Vehicle > 부품, GCS > 기체 관리 > 부품(들여오기), 영역 crate `catalog` (`catalog-api`)
- 사용자: 엔지니어, 관리자
- 구분: 신규
- 우선순위: P0
- 현재: 없음. 지금은 GCS 하나가 부품을 쓰고 읽는다. 새 구조에서 GCS는 카탈로그를 읽기만 한다 (구조: 결정 요약)
- 문제:
  - GCS의 탑재 장비 개체, 임무 업로드 카메라 대조, 소티 판정, 드론 `payload.camera` 설정이 부품 카메라 사양을 읽는다. Studio에서 만든 사용자 부품이 GCS로 갈 길이 필요하다 (구조: 영역과 소유 데이터)
  - Studio가 없는 현장은 새 카메라를 등록할 수 없게 된다. 지금은 GCS 관리자가 등록한다 (코드: `backend/api/routers/part_registry.py:215`) (원칙: 현장에서 혼자 끝난다)
- 개선:
  - 스냅샷 파일 하나에 카탈로그 판, 사용자 부품 전 버전, 사진, 내용 해시를 담는다. USB로도 옮긴다 (구조: 프로세스와 배포)
  - GCS 들여오기는 추가만 한다. 이미 있는 `PartRef { id, revision }`의 값은 바꾸지 않고 새 버전만 더한다. 장착 이력이 가리키는 버전이 그대로라 들여오기가 임무 업로드 관문 결과를 몰래 바꾸지 않는다
  - 들여오기 전에 새 부품, 새 버전, 이름 충돌을 미리 보인다
  - 열린 질문: Studio 없는 현장을 위해 GCS에 탑재 장비 종류(camera, gimbal, gimbal_camera)만 사용자 등록을 남길지. 남기면 GCS에서 만든 부품도 스냅샷으로 Studio에 돌아가야 한다
- 안전: 부록 C

#### STU-10 저장소 없음 상태
- 제품·위치: Studio > Vehicle > 부품·기체 설계, 영역 crate `catalog`, `vehicle-model`
- 사용자: 관리자
- 구분: 폐기
- 우선순위: P0
- 현재: DB 주소가 없으면 부품·사양 목록이 `storage: disabled`를 내고 화면이 안내만 보인다 (코드: `backend/api/routers/part_registry.py:45,207-208`, `frontend/src/fleet/parts_registry/PartsRegistryScreen.tsx:65`)
- 문제: 사양 고르기 목록은 이 상태를 빈 목록으로 보여 사양이 없는 것처럼 보인다 (코드: `frontend/src/api/vehicle_spec_assignment_api.ts:75`) (원칙: 상태는 정직하게)
- 개선: 없앤다. 내장 SQLite는 늘 있다 (구조: 저장소). DB를 못 열면 기동 실패로 다룬다

### 기체 설계

#### STU-11 기체 사양 목록과 상세
- 제품·위치: Studio > Vehicle > 기체 설계, 영역 crate `vehicle-model`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 사양 이름, 최신 버전, 프레임, 질량을 준다. 상세 조회는 화면 호출자가 없고 화면은 목록과 버전 이력을 따로 부른다. `GET /api/v1/vehicle-specs`, `GET /api/v1/vehicle-specs/{spec_id}`, `frontend/src/vehicle_spec/VehicleSpecScreen.tsx`
- 문제:
  - 사양마다 버전 목록을 다시 부른다(N+1) (코드: `frontend/src/api/vehicle_spec_assignment_api.ts:77-85`)
  - 같은 데이터에 캐시 키가 다른 질의 묶음이 둘이다 (코드: `frontend/src/vehicle_spec/vehicle_spec_api.ts`, `frontend/src/api/vehicle_spec_assignment_api.ts`)
  - 사양 이름 변경과 보관이 없다 (코드: `backend/api/routers/vehicle_spec_registry.py`에 연산 없음)
- 개선:
  - 목록이 최신 버전 요약(출처 값/부품, 시뮬 모델 가능 여부, 마지막 점검 결과)을 한 번에 준다
  - 이름 변경과 보관을 둔다. 실기체 배정, 시뮬 실행, 검증 기록이 참조한 사양은 지우지 않는다
  - 생성 클라이언트 하나로 질의를 합친다

#### STU-12 완성 기체 값 사양과 버전
- 제품·위치: Studio > Vehicle > 기체 설계, 영역 crate `vehicle-model`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 부품 없이 완성 기체 값(프레임 quad/hexa/octo, 팔 길이, 질량, 관성 텐서, 최대 회전수, 추력, 배터리, 기동 제한, 항력, 치수)을 값마다 근거 등급과 함께 넣는다. 고치면 새 버전이고 `base_version` 충돌은 409다. `POST /api/v1/vehicle-specs`, `GET /api/v1/vehicle-specs/{spec_id}/versions`, `POST /api/v1/vehicle-specs/{spec_id}/versions`, `frontend/src/vehicle_spec/SpecValuesForm.tsx`, `backend/fleet/vehicle_spec_registry/vehicle_spec_values.py`
- 문제:
  - 화면이 서버 문장 속 항목 이름을 정규식으로 바꿔 끼우고, 항목 이름 목록이 화면에 둘이다 (코드: `frontend/src/fleet/spec_item_labels.ts`, `frontend/src/vehicle_spec/vehicle_spec_text.ts`)
- 개선:
  - 오류는 `invalid_vehicle_spec { items: [항목 키] }`처럼 구조로만 내고 문장은 화면 i18n이 만든다
  - 저장하면 VehicleDesign 문서(STU-16)가 생긴다
  - 값 사양에 로터 값이 없을 때 x500 상수를 쓰지 않는 규칙은 그대로 (이슈 #729)

#### STU-13 부품 조합 계산 미리보기
- 제품·위치: Studio > Vehicle > 기체 설계(부품 조합), 영역 crate `vehicle-model`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 고른 부품 버전(프레임, 모터, 프로펠러, 배터리, ESC, 로터별 예외, 부속 최대 16개, 카메라·짐벌 탑재, 직접 입력)으로 질량·무게중심·관성 텐서, 로터별 동작점, 호버 모멘트 균형 할당, 호버 전류, 프로펠러 간격·겹침, 탑재 시야 가림, 추정 범위(표본·seed·민감도)를 계산한다. 빈 부품이 있어도 낼 수 있는 값은 낸다. `POST /api/v1/vehicle-spec-compositions/preview`, `backend/fleet/vehicle_spec_composition/composition_calculation.py`, `frontend/src/vehicle_spec/PartAssemblyStatsPanel.tsx`, `PartAssembly3D.tsx`
- 문제:
  - 화면이 서버 값을 다시 계산한다(추력/무게비, 무게중심 비율, 이전 대비). 경고 문턱도 화면에 사본이 있다 (코드: `frontend/src/vehicle_spec/part_assembly_stats.ts:8-10`, `PayloadResultCard.tsx:8-9`, `PartAssemblyStatsPanel.tsx:18`)
  - API는 부속 16개를 받는데 화면은 첫 번째 하나만 보낸다 (코드: `frontend/src/vehicle_spec/part_assembly_state.ts:171`)
  - 공기 밀도가 상수라 고도·기온에 따른 차이가 없다 (이슈 #811)
  - 지면 효과·로터 간섭이 없어 저고도 전류와 좁은 간격 조합의 효율이 틀린다 (이슈 #826, #827)
  - 동반 컴퓨터 전력이 빠진다 (STU-08)
- 개선:
  - 계산은 `vehicle-model` 순수 crate 하나가 정본이다. 응답이 화면에 보일 모든 값(문턱 판정, 이전 버전 대비 차이 포함)을 싣고 화면은 계산하지 않는다
  - 환경 조건(STU-25)을 입력으로 받는다. 기본값은 지금 결과와 같다 (이슈 #811)
  - 부속을 여러 개 고른다
  - 같은 crate가 엔진 출력기(STU-17)에 값을 넘겨 계산과 시뮬이 같은 식을 쓴다 (이슈 #814)
  - 계산 결과는 Python fixture와 허용오차로 비교해 동등성을 확인한다 (구조: 동등성 확인)

#### STU-14 부품 조합으로 사양 저장
- 제품·위치: Studio > Vehicle > 기체 설계(부품 조합), 영역 crate `vehicle-model`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 프레임과 모터가 있으면 저장된다. 고른 부품 버전과 로터별 계산값을 버전에 같이 적어 부품이 나중에 바뀌어도 그 버전은 같은 기체다. `POST /api/v1/vehicle-specs/from-parts`, `POST /api/v1/vehicle-specs/{spec_id}/versions/from-parts`, `backend/fleet/vehicle_spec_registry/spec_composition.py`
- 문제:
  - 부품 조합 모드의 저장 충돌(409)은 내 선택 버리기밖에 없다. 값 모드는 병합이 된다 (코드: `frontend/src/vehicle_spec/VehicleSpecEditor.tsx:295,303`)
- 개선:
  - 충돌 때 상대 버전과 내 선택을 부품 슬롯별로 나란히 보이고 슬롯 단위로 고른다. 선택은 슬롯 몇 개라 병합이 쉽다
  - 저장하면 VehicleDesign 문서(STU-16)가 생긴다

#### STU-15 사양 신뢰 정보
- 제품·위치: Studio > Vehicle > 기체 설계(신뢰 탭), 영역 crate `vehicle-model`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 사양 버전에 쓰인 부품마다 신뢰 프로필을 따로 보이고 조합·응용 단위 결과(GSD, 호버 전류)는 따로 모은다. `GET /api/v1/vehicle-specs/{spec_id}/credibility-profiles`, `frontend/src/vehicle_spec/SpecCredibilityPane.tsx`
- 문제:
  - 조합 단위 결과가 개발 스크립트 결과의 정적 요약이라 사양 버전마다 다르지 않다 (코드: `dev/scripts/check_spec_sim_hover.py`, `backend/fleet/part_credibility/verification_summary.json`)
- 개선:
  - 그 사양 버전으로 실제로 돌린 Validation 기록(점검, 설계 대비 평가)을 보인다. 기록 없는 칸은 미실행으로 보인다 (원칙: 상태는 정직하게)

#### STU-16 VehicleDesign 문서
- 제품·위치: Studio > Vehicle > 기체 설계, 영역 crate `vehicle-model` (`design-api`)
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 없음. 사양 버전이 DB 행이고 시뮬과 실기체 배정이 그 ID를 가리킨다 (코드: `backend/api/routers/vehicle_spec_registry.py:222-236`)
- 문제:
  - 두 제품으로 나뉘면 기체 정의를 파일로 옮길 길이 필요하다 (구조: 결정 요약, 프로세스와 배포)
  - 시뮬 결과가 어느 기체 정의에서 나왔는지 재현할 기록이 약하다 (이슈 #662, #824)
- 개선:
  - 내용: 사양 값과 근거 등급, 부품표(`PartRef`와 그때 값 사본), 로터별 계산값, 환경 기준값, 계산 코드 판, 카탈로그 판. 정규 JSON의 해시가 ID다
  - 불변이다. 사양 새 버전은 새 문서다
  - 파일로 내보내고 들여온다. GCS 실기체 배정은 `VehicleDesignRef`와 그때 사본을 가진다(배정 연산은 `flt`)
  - 시뮬과 검증은 이 문서만 읽는다 (구조: 영역과 소유 데이터)

#### STU-17 엔진 출력기: Gazebo SDF와 PX4 airframe
- 제품·위치: Studio > Vehicle > 기체 설계(시뮬 모델 탭), 영역 crate `vehicle-model` (feature `gazebo`)
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 사양에서 Gazebo `model.sdf`(SDF 1.9)와 PX4 airframe(`param set-default`)을 만든다. 본체 질량·관성·무게중심, 로터별 위치·방향·추력 상수·모멘트 상수·시정수, 호버 추력, 기동 제한, 몸체 항력, 배터리 파라미터, 짐벌 카메라 화각이 들어간다. 시뮬 시작과 비행 점검이 부른다. `backend/fleet/sim_vehicle_model/`, (시험: `tests/fleet/test_sim_model_consistency.py`)
- 문제:
  - 화면이 반영된 값·경고 코드·미반영 묶음 목록을 따로 들고 있다 (코드: `frontend/src/fleet/sim_model_reflection.ts`)
  - 센서 세트와 노이즈가 사양과 무관한 고정값이다 (코드: `backend/fleet/sim_vehicle_model/gazebo_multicopter_sdf.py:41-52`) (이슈 #828)
  - 자세 이득을 x500 대비 비례로 어림한다 (코드: `backend/fleet/sim_vehicle_model/multicopter_sim_model.py:72-79`) (이슈 #728)
  - 출력이 Gazebo 전용 함수에 바로 묶여 다른 엔진을 더할 자리가 없다 (구조: 왜 다시 나누는가)
- 개선:
  - 엔진 중립 중간 모델 `SimModel`(강체, 로터, 센서, 제한, 배터리, 탑재물, 값마다 출처: 설계/어림/엔진 기본)을 먼저 만들고 엔진별 출력기는 이것만 읽는다. Gazebo 출력기를 먼저 두고 Isaac Sim 출력기를 더한다(STU-38)
  - 반영 표(값, 출처, 미반영 사유)를 데이터로 내고 생성물(SDF, airframe, 파라미터 목록)을 내려받게 한다. 화면 사본은 지운다
  - 생성물이 Python fixture와 일치해야 단계 8이 끝난다 (구조: 단계)
  - 고정익·VTOL 형상은 근거가 없어 넣지 않는다. 지금처럼 멀티콥터 X형(quad, hexa, octo)이다 (코드: `part_fields.py` `FRAME_CONFIGURATIONS`)

#### STU-18 공력·지면 효과·로터 간섭·유입류 모델
- 제품·위치: Studio > Vehicle > 기체 설계, 영역 crate `vehicle-model`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 몸체 항력은 축별 `-½ρCdA·v|v|`이고 공력 중심을 무게중심과 같게 본다. 지면 효과, 로터 간섭, 바람에 따른 로터 유입류는 없다 (이슈 #813, #826, #827, #814)
- 문제:
  - 바람이 들어오면 공력 중심 차이에서 생기는 외란 토크가 빠진다 (이슈 #813)
  - 이착륙·저고도 호버의 명령과 전류가 실제와 다르다 (이슈 #826)
  - 프롭 간격이 좁은 조합의 효율을 크게 본다 (이슈 #827)
- 개선:
  - 방향별 투영 면적·항력 계수·공력 중심을 부품 조합에서 추정하고 추정이라고 표시한다 (이슈 #813)
  - 로터별 지면 높이(월드 지형)로 지면 효과식(Cheeseman-Bennett)을 적용한다 (이슈 #826)
  - 이웃 로터 간격·겹침에 따른 손실 계수를 넣는다. 겹침 없는 배치는 지금과 같은 결과다 (이슈 #827)
  - 상대 공기속도에 따른 추력·토크·전류 (이슈 #814)
  - 같은 식을 설계 계산과 엔진 출력기가 함께 쓴다. 엔진이 직접 못 하는 효과는 시뮬 쪽 플러그인이나 사이드카가 힘으로 넣는다 (이슈 #812)
  - 모델마다 해석식 대비 구현 검증을 검증 기록으로 남긴다 (이슈 #816)

#### STU-19 보정 프로필
- 제품·위치: Studio > Vehicle > 기체 설계, 영역 crate `vehicle-model`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 없음 (이슈 #819)
- 문제: 실기체 개체마다 다른 물리 값(실측 질량, 모터 시정수, 배터리 내부 저항)을 시뮬에 넣을 층이 없다. 사양을 고치면 설계 자체가 바뀐다 (이슈 #819)
- 개선:
  - 층: 카탈로그 → VehicleDesign → 보정 프로필(실기체·탑재 장비 개체별) → 시뮬 모델 (이슈 #819)
  - 프로필: 대상, 바꾸는 파라미터와 값, 근거(데이터·방법·기간), 적용 범위, 버전
  - 시뮬 모델 반영 표에 어느 값이 보정됐는지 적는다
  - 보정에 쓴 데이터는 독립 검증에 못 쓰도록 기록한다 (이슈 #819)

#### STU-20 설계 값을 실기체 설정 제안으로
- 제품·위치: Studio > Vehicle > 기체 설계(내보내기), GCS > 기체 관리 > 설정 마법사(적용), 영역 crate `vehicle-model`, 적용은 `fleet-setup`
- 사용자: 엔지니어, 관리자
- 구분: 신규
- 우선순위: P0
- 현재: 없음. 설계에서 계산한 PX4 값(로터 기하 `CA_ROTORn_*`, 호버 추력, 배터리 셀 수·용량, 기동 제한)은 시뮬에만 쓴다 (코드: `backend/fleet/sim_vehicle_model/px4_multicopter_airframe.py`)
- 문제: 실기체 설정 마법사는 기체 기본값에서 시작해 사람이 같은 값을 다시 넣는다 (코드: `docs/decisions/2026-10-31_vehicle_setup_auto_detection_and_baselines.md`) (원칙: 어려운 설정은 GCS가 대신)
- 개선:
  - VehicleDesign에서 실기체에 뜻이 있는 값만 파라미터 제안 묶음으로 낸다. 시뮬 전용 값(`SIM_*`)과 시뮬 이득 보정은 뺀다
  - GCS 설정 마법사가 제안을 현재 FC 값과 나란히 보이고 사람이 고른 것만 쓴다. 자동으로 쓰지 않는다
- 안전: 부록 B(파라미터 쓰기는 시동 상태 차단)

### 월드

#### STU-21 월드 목록과 기본 월드
- 제품·위치: Studio > World, 영역 crate `world`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 월드 카탈로그는 id, ko/en 이름, 펌웨어, 필요한 모델, 탐지 대상 여부를 가진다. 함께 오는 월드는 빈 공간(`empty`) 하나다. 기본 월드는 부트스트랩 설정에 저장하고, 없거나 자산이 빠지면 `empty`로 돌아가며 이유를 알린다. `PUT /api/v1/sim/default-world`, `backend/fleet/sitl_world_catalog.py`, `frontend/src/fleet/SimIndependentWorldStep.tsx:54`
- 문제:
  - 월드 목록이 프로세스 전역 가변 dict다 (코드: `backend/fleet/sitl_world_catalog.py:124`)
  - 기본 월드는 시작 창에서만 바꾼다. 설정의 월드 화면에는 없다 (코드: `frontend/src/setup/SettingsSimWorldsPage.tsx`)
  - 월드에 판이 없어 같은 id로 다시 올리면 지난 결과가 어느 월드에서 나왔는지 모른다 (이슈 #824)
- 개선:
  - 월드는 SQLite의 버전 있는 개체다. 시뮬 실행과 검증 기록은 월드 버전을 가리킨다
  - 기본 월드는 World 작업 공간 목록에서 정한다
  - 월드 목록 조회는 world 영역 API로 옮긴다. 지금은 `GET /sim/catalog` 안에 있다

#### STU-22 SDF 월드 올리기·삭제
- 제품·위치: Studio > World(고급: SDF 가져오기), 영역 crate `world`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 관리자가 `.world` XML(16 MiB 이하)을 올린다. DOCTYPE·엔티티·여러 world를 거절하고, heightmap 충돌 pos를 보정하고, `model://` 참조를 이미지 모델 목록과 대조해 `requires_models`를 기록한다. 펌웨어는 px4로 고정한다. 실행 중이면 삭제는 409다. `PUT /api/v1/sim/worlds/{world_id}`, `DELETE /api/v1/sim/worlds/{world_id}`, `backend/fleet/sitl_world_library.py`, `sitl_world_sdf.py`, (시험: `tests/fleet/test_sitl_world_library.py`)
- 문제:
  - 월드 파일 바꾸기는 실행 중 검사가 없다. 삭제와 모델 바꾸기는 있다 (코드: `backend/api/routers/vehicle_sim.py:174-213`)
  - 이미지 안 모델 이름 36개를 코드에 손으로 둔다 (코드: `backend/fleet/sitl_world_model_check.py:14-53`)
  - 월드 제작 문서가 옛 Gazebo Classic 9 기준인데 코드는 Jetty다 (코드: `docs/references/simulation_worlds.md`, `docs/references/px4_sitl_custom_world_spec.md`)
  - 현장 월드는 사용자가 SDF를 직접 만들어 올려야 한다 (코드: `docs/references/simulation_worlds.md`) (원칙: 어려운 설정은 GCS가 대신)
  - 설치본에서 Docker가 올린 월드 파일을 못 읽은 결함 이력 (이슈 #478)
- 개선:
  - 올린 SDF는 새 월드 버전이 된다. 실행 중 시뮬은 자기 버전을 계속 쓰므로 실행 중 충돌이 생기지 않는다
  - 이미지 모델 목록은 이미지 판과 함께 오는 목록 파일에서 읽는다
  - SDF 가져오기는 고급 경로로 남기고 기본 경로는 지역으로 만들기(STU-24)다
  - 오류는 누락 모델 이름을 구조로 낸다(`invalid_world { missing: [...] }`)

#### STU-23 월드 모델 묶음
- 제품·위치: Studio > World(고급: SDF 가져오기), 영역 crate `world`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 월드가 부르는 모델 폴더 zip(512 MiB, 풀면 2 GiB 이하)을 올린다. 경로 탈출을 거절하고 모든 `model://` 참조가 풀려야 한다. 실행 중이면 409다. `PUT /api/v1/sim/worlds/{world_id}/models`, `backend/fleet/sitl_world_model_check.py`
- 문제:
  - 월드 파일과 모델 zip을 따로 올려 화면이 두 번 부르고, 두 번째가 실패하면 월드는 `world_assets_missing` 상태로 남는다 (코드: `frontend/src/setup/SettingsSimWorldsPage.tsx`, `docs/references/simulation_worlds.md`)
- 개선:
  - 월드 파일과 모델 묶음을 한 번의 가져오기, 한 버전으로 받는다. 상한과 경로 검사는 그대로

#### STU-24 촬영으로 월드 만들기
- 제품·위치: Studio > World(새 월드), 영역 crate `world`(지휘), 재구성은 시뮬 PC의 GPU 컨테이너
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 없음. 시뮬은 지형과 건물을 쓰지 않는다. 독립 공간은 Home에 맞춰 월드를 고치지 않아 평평한 빈 공간에서 난다. 현장 월드는 사용자가 외부 도구로 SDF를 만들어 올려야 한다 (코드: `docs/references/simulation_worlds.md`, `backend/missions/terrain/`)
- 문제:
  - 월드가 실제와 다르면 지형 바람, 지면 효과, 카메라 영상, 임무 고도가 모두 틀린다. Sim-to-Real의 바닥이 없다 (구조: `docs/design/sim-to-real.md` 목표)
  - Simi 드론는 RTK 위치와 짐벌 자세가 붙은 사진을 이미 찍는데 이 자료가 시뮬에 쓰이지 않는다 (코드: `backend/flight_records/`, `backend/missions/mission_planning/oblique_camera_footprint.py`)
- 개선:
  - 잘 짠 촬영 한 번(촬영 프로필 조합 MIS-47, 재구성 기준 겹침, 기체 RTK)으로 월드를 만든다. 모자란 자리는 같은 현장 방문 안에 착륙 뒤 분석(REC-29)과 재촬영(MIS-48)으로 메운다. 현장이 바뀌면 다시 찍는다. 반복 비행은 월드가 아니라 기체 보정과 독립 검증(STU-50)에 쓴다
  - 재구성이 놓치는 전선·가는 기둥·유리·수면·움직이는 물체 흔적은 지표 분류에서 표시하고 편집(STU-57)으로 채운다. 촬영 시각을 기록해 그림자가 텍스처에 굳은 것을 결과에 표시한다
  - 입력은 월드 캡처 임무(MIS-34)의 고화질 사진과 소티 아카이브, Simi 드론 소티 영상(채널의 자세 시계열로 프레임에 자세를 붙임), 그 밖의 사진·영상(지상 기준점이나 공개 DEM 정합으로 축척·위치를 맞춤)이다. 입력마다 기대 품질을 다르게 기록한다
  - 장면은 한 번 재구성하고 모든 시뮬레이터 출력은 저장된 재구성을 다시 쓴다(사용자, 2026-12-09). 출력기는 Universal World Package(STU-27)만 읽는다
  - 처리 단계: 들여오기(사진별 촬영 기록 REC-28과 겹침·빈 곳 미리 보기. Studio는 임무 파일을 내지 않는다), COLMAP 4.x 정합, 조밀 재구성·메시·텍스처(OpenMVS), 공통 좌표틀 정렬, 대규모 타일·out-of-core·체크포인트, 지표 분류(땅·건물·식생·물·전선 후보), 시각 층, 공개 DEM 바탕과 이어 붙이기, 정확도 보고서(STU-52), 월드 버전 저장
  - 월드는 물리 층(지형, 형상, 충돌, 지표 거칠기, 원점)과 시각 층(텍스처 메시, Gaussian Splatting)으로 나눈다. 물리 층은 엔진 중립이고 바람 풀이(STU-25)의 입력이다
  - 모든 층이 수평 CRS, 수직 datum, 고도 기준을 싣는 기존 좌표 계약을 따른다. 사진 고도(타원체고)와 DEM(정표고)을 섞지 않는다 (코드: `backend/contracts/geo.py`)
  - 엔진은 품질, 성능, 맞음새로 고른다. 기본은 COLMAP 4.x(SfM), OpenMVS(조밀·메시·텍스처), 3DGRUT(Gaussian, gsplat이 기준선)이다. 처리 모드(STU-58)와 엔진 레지스트리가 기본과 대체를 정한다. 라이선스는 엔진과 패키지 출처에 정보로 싣고 항우연 납품 전에 검토한다(사용자, 2026-12-09)
  - 재구성은 시뮬 PC 자원 스케줄러(STU-37)의 작업이다. 단계별 진행과 실패 코드를 낸다
  - Gazebo 출력기는 메시 지형, 건물 메시, 충돌 형상, 정사영상 텍스처를 만든다. 원점은 `<spherical_coordinates>`로 넣어 공유 월드 규칙(STU-32)과 맞춘다. Isaac Sim 출력기는 기본으로 3DGRUT 산출물을 USD로 싣고 충돌 메시와 함께 낸다. NuRec은 선택 경로다(STU-38)
  - 촬영 범위 밖은 공개 데이터 바탕(STU-53, VWorld 건물과 공개 DEM)으로 채운다

#### STU-58 재구성 처리 모드
- 제품·위치: Studio > World(새 월드, 재구성 진행), 영역 crate `world`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 없음.
- 문제: 같은 촬영도 쓰임에 따라 필요한 품질과 시간이 다르다. 현장 확인용 빠른 결과, 납품용 결과, 최고 품질, 엔진 비교가 한 설정으로는 안 된다.
- 개선:
  - 모드는 넷이다(사용자, 2026-12-09). Preview, Standard, High Fidelity, Benchmark. 모드가 단계, 해상도, 반복 수, 필요한 층, 품질 문턱, 시간 예산을 정한다.
  - Preview는 GCS 현장 분석(REC-29)과 같은 매개변수 표를 쓴다. Gaussian 층이 없다.
  - Benchmark는 seed와 엔진 판을 고정하고 지정 엔진을 모두 돌려 지표를 모은다. 결과는 월드로 올리지 않고 벤치마크 기록이 된다.
  - 엔진은 레지스트리 항목으로만 부른다. 기본 엔진이 품질 문턱을 넘지 못할 때만 대체 엔진으로 가고, 그 결정이 출처에 남는다. 엔진 라이선스는 정보로 싣고 고르기에 쓰지 않는다.

#### STU-59 재촬영 회차와 증분 반영
- 제품·위치: Studio > World(촬영 상세), 영역 crate `world`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P1
- 현재: 없음.
- 문제: 재촬영 사진을 넣을 때마다 전체를 다시 재구성하면 큰 현장에서 며칠이 든다. 회차마다 무엇이 나아졌는지 기록이 없으면 언제 멈출지 모른다.
- 개선:
  - 사무실 분석은 GCS 현장 분석과 같은 구현(`capture-quality`)으로 재촬영 요청을 만들어 짝지은 GCS(MIS-48)에 보낸다. Studio는 비행할 수 있는 임무를 만들지 않는다.
  - 승인되어 날아 온 사진을 기존 모델에 증분으로 붙이고 닿은 타일만 다시 만든다.
  - 회차마다 요청, 승인된 대상, 새 사진, 전후 품질 지표를 기록한다. 현장 회차와 사무실 회차를 한 줄로 잇는다. 회차 상한은 설정(기본 3)이고 이득이 문턱 아래면 다음 요청을 내지 않는다.

#### STU-25 환경 조건과 바람
- 제품·위치: Studio > World(시나리오), 영역 crate `world`, `simi-aero`(런타임 힘 계산), `vehicle-model`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 공기 밀도가 상수(`AIR_DENSITY_KG_M3`)이고 기온·기압·바람을 넣는 길이 없다 (이슈 #811) (코드: `backend/fleet/part_registry/__init__.py`). Gazebo 기본 `WindEffects`는 세계 전체 균일 바람과 간단한 배율뿐이다
- 문제:
  - 같은 기체를 바람 속에서 시험할 수 없다 (이슈 #812)
  - 시연에서 어느 조건의 결과인지 말할 수 없다는 지적을 받았다 (이슈 #662)
  - 재현 비행(STU-50)에는 그날 기체가 겪은 바람이 필요하다. 현장 풍속계는 두지 않는다 (구조: `docs/design/sim-to-real.md` 바람과 환경)
- 개선:
  - 환경 조건: 기온, 기압(또는 고도와 ISA), 습도, 바람. 공기 밀도는 여기서 계산하고 설계 계산(STU-13)과 시뮬이 같은 값을 쓴다 (이슈 #811)
  - 바람 단계: A1 매개변수 바람(균일풍, 고도별 로그 분포, 돌풍 1-cosine, Dryden 난류. 거칠기는 월드 지표 분류에서), A2 실비행 FC 로그의 기체 바람 추정 시계열 재생. 실행 기록에 단계와 난류 seed를 남긴다 (이슈 #812, #824)
  - 원천: 실비행 FC 로그의 바람 추정, 기상청 지상 관측(AWS), 사람이 넣는 값. 기상청 원자료는 약관과 키를 정하기 전에는 파일 들여오기만 한다 (이슈 #821)
  - 지형·건물이 만드는 국지 바람(CFD 수준)은 넣지 않는다. 필요한 정밀도가 그만큼 높지 않다
  - 런타임은 Rust `simi-aero`(C ABI)가 기체·로터 위치의 바람, 항력, 공력 중심 토크, 지면 효과를 계산한다. Gazebo 시스템 플러그인은 이것을 부르는 얇은 C++ 껍데기다. 설계 계산과 Isaac Sim도 같은 라이브러리를 쓴다 (이슈 #814)
  - 해석식 대비 구현 검증 fixture를 둔다. C++ 껍데기도 같은 fixture를 지난다 (이슈 #816)
  - 실행 중 바람 바꾸기는 시나리오 이벤트(STU-26)로 한다
  - PX4 기본 로그 설정에 바람 추정 주제가 들어 있는지 확인한다. 없으면 드론 저장소의 로그 설정에 넣는다

#### STU-26 시나리오
- 제품·위치: Studio > World(시나리오), 영역 crate `world`(정의), `sim-core`(실행)
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 시작 때 공간, 월드, 출발점, 동반 여부, GPU만 고른다. 고장 주입, 임무, 시간 이벤트가 없다. 드론 저장소 벤치는 실기에서 측정된 탑재 장비 고장(SD 못 읽음, 사진 뒤 제어 멈춤, 셔터 유실)을 환경변수로 켠다 (코드: `frontend/src/fleet/SimWorldStartDialog.tsx`, `dx-sky_drone/sitl/README.md` 고장을 만들어 보기)
- 문제:
  - 통신 지연·손실, 센서 오차, 바람 변화를 시험에 넣을 수 없다 (이슈 #662, #828)
  - 탐지 대상은 월드의 켬/끔 표시 하나다. 사람이 땅에 묻힌 배치 결함 이력이 있다 (코드: `backend/fleet/sitl_world_catalog.py` `detection_targets`) (이슈 #556)
- 개선:
  - 시나리오 = 월드 버전 + 기체 슬롯(VehicleDesign, 출발점, 기수) + 환경 조건 + 시간 이벤트 목록 + 합격 기준 참조
  - 링크 이벤트는 슬롯마다 도는 Rust 링크 에뮬레이터(옛 mavp2p 사이드카 자리)가 건다. 거리 기반 모드에서는 월드의 GCS 안테나 위치와 지형 가시선, 거리로 손실을 정한다
  - 이벤트 종류는 닫힌 enum이다: 바람 변경, 링크 지연·손실·끊김, GNSS 오차·끊김, 탑재 장비 고장(드론 벤치의 측정 고장), 배터리 상태, 탐지 대상 배치·이동
  - 사람이 몰지 않는 실행은 시나리오의 임무(Ordered Mission Schema 0.2 파일)를 올려 실행한다. 사람이 몰 때는 GCS가 몬다 (구조: 영역과 소유 데이터 시뮬 행)
  - Studio에는 손으로 조종하는 화면을 두지 않는다 (구조: 프로세스와 배포)

#### STU-27 WorldPackage 내보내기
- 제품·위치: Studio > World, GCS > 계획(들여오기는 `mis`), 영역 crate `world` (`world-api`)
- 사용자: 엔지니어, 관리자
- 구분: 신규
- 우선순위: P0
- 현재: 없음
- 문제: 현장 GCS가 Studio에서 만든 지형·장애물을 임무 계획에 쓸 길이 필요하다 (구조: 영역과 소유 데이터)
- 개선:
  - 내용 해시가 ID인 불변 파일이다. Universal World Package 판 1이다. 재구성 한 번의 모든 산출물(촬영 기록, 보정, SfM 모델, 정렬, DTM, DSM, 정사영상, 센서 메시, 충돌 메시, Gaussian 층, 지표 분류, 거칠기, 의미 층, 장애물과 편집, 건물·도로, 타일 색인, 정확도·충실도·벤치마크 보고서, 시나리오, 출처)을 판, 해시, 의존과 함께 싣는다. USB로도 옮긴다
  - 프로필은 셋이다. 전부(`Full`), GCS용(`Gcs`. EGM2008 지형, 장애물, 건물, 도로, 정사영상), 엔진용(`Engine`. 출력기가 선언한 층). 모든 출력기와 GCS는 이 패키지만 읽는다
  - 실린 엔진과 가중치의 라이선스 정보를 모아 싣는다. 거부 규칙은 없다
  - 지형 래스터는 GCS 지형 패키지 형식을 그대로 써서 GCS가 따로 바꾸지 않는다 (구조: 영역과 소유 데이터)

### 시뮬

#### STU-28 시뮬 시작 선택지
- 제품·위치: Studio > Sim, 영역 crate `sim-core`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 펌웨어, PX4 기체형(x500, x500_gimbal), sysid 범위, 월드 목록, 열린 공유 월드와 참여 기체(등록부 이름, 텔레메트리 위치), GPU 사용 가능 여부를 한 번에 준다. 시작 창, 생성 마법사, 설정, 도우미 카드가 쓴다. `GET /api/v1/sim/catalog`, `backend/api/routers/vehicle_sim.py:238-263`
- 문제:
  - 시뮬 응답에 플릿 등록부 이름과 운용 텔레메트리 위치를 섞는다 (코드: `backend/api/routers/vehicle_sim.py:238-263`) (구조: 영역 사이의 공개 인터페이스)
  - 화면이 sysid 범위, 포트, 기본 Home을 따로 하드코딩한다 (코드: `frontend/src/fleet/sim_config_policy.ts`)
  - 응답 타입을 화면이 손으로 적는다 (코드: `frontend/src/api/vehicle_sim_api.ts:98`)
- 개선:
  - 선택지는 Studio 것만 준다: 설계, 월드 버전, 시나리오, 엔진과 판, 펌웨어와 판, GPU 상태, 연결된 GCS
  - 공유 월드 참여 기체 위치는 시뮬 실행의 지상진실(STU-41)에서 온다
  - 기본값은 서버가 정하고 생성 타입으로 받는다

#### STU-29 시뮬 실행 시작·정지
- 제품·위치: Studio > Sim, 영역 crate `sim-core`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 등록된 시뮬 기체(vehicle_id = sysid, 200~219)를 고른 월드·공간·출발점·동반·GPU로 띄운다. 202를 주고 비동기로 이미지 준비, 사이드카·SITL·시뮬 카메라·동반 컨테이너, 링크 추가, HEARTBEAT 대기(PX4 180 s, ArduPilot 90 s), 영상 시작, relay 등록, 페어링을 한다. 최대 4대. 정지는 역순 정리이고 기동 중 정지는 되돌린다. `POST /api/v1/vehicles/{vehicle_id}/sim/start`, `POST /api/v1/vehicles/{vehicle_id}/sim/stop`, `backend/fleet/sitl_instance_service.py`, `frontend/src/fleet/use_sim_toggle.ts`, `frontend/src/assistant/AssistantSimStartCard.tsx`
- 문제:
  - 시뮬 실행이 플릿 등록부 기체와 sysid에 묶여 있다 (코드: `backend/fleet/sitl_instance_service.py:663`)
  - 실행 상태가 메모리에만 있다. 재기동 뒤 라벨로 다시 붙잡지만 Home이 0,0,0이 되고 기체 모델, 영상 시작, 시뮬 카메라 등록을 되살리지 않는다 (코드: `sitl_instance_service.py:372`, `:2030-2040`, `:2091-2118`, `backend/api/routers/vehicle_sim.py:114-124`) (이슈 #545)
  - 진행·실패를 한국어 자유 문장으로 내고 화면이 그 문장을 키로 번역한다 (코드: `frontend/src/fleet/sim_instance_text.ts:16-25,59`, `sitl_instance_service.py:106-118`)
  - 영상 시작, relay, 페어링, CPU 렌더링 실패가 문장에만 묻히고 시뮬 카메라 등록 실패는 서버 로그뿐이다 (코드: `backend/api/routers/vehicle_sim.py:114-124`) (원칙: 상태는 정직하게)
  - 호출마다 `docker` CLI를 띄우고 라벨을 쉼표로 쪼갠다. 이 때문에 난 재입양 결함 기록이 코드에 있다 (코드: `backend/fleet/adapters/docker_cli_runtime.py:35-51`, `backend/fleet/sitl_container_specs.py:46-50`)
  - HEARTBEAT 1 s, 감시 10 s 폴링이다 (코드: `sitl_instance_service.py:1746-1782`)
  - 동반 컨테이너는 `sim_host`가 localhost일 때만 된다 (코드: `sitl_instance_service.py:804`)
- 개선:
  - 실행 단위를 `SimRun`으로 둔다: VehicleDesign 해시, 월드 버전, 시나리오, 엔진·펌웨어 판, 기체 슬롯 N개. SQLite에 저장하고 GCS 등록부와 무관하게 돈다
  - 상태는 닫힌 상태 기계(준비, 이미지, 컨테이너, HEARTBEAT, 실행, 정지 중, 정지, 실패)와 단계별 실패 코드 enum이다. 치명적이지 않은 문제(영상, relay, 페어링, CPU 렌더링, 카메라 등록)는 `degraded` 항목 목록으로 따로 보인다
  - 시작은 run id 기준 멱등이다. 재기동 때 DB와 컨테이너 라벨을 맞춰 실행 전체(Home, 모델, 영상, 카메라 등록)를 되살리거나 정리한다
  - Docker Engine API(Windows named pipe)로 바꾸고 컨테이너 이벤트를 구독한다. 라벨은 구조로 다룬다
  - 엔진 런타임은 엔진 포트(STU-38) 뒤에 둔다
  - 제품 사이 API는 Studio → GCS 하나라서 GCS 도우미의 시뮬 시작·정지 카드는 `simi-gcs`에서 빠진다. `simi-dev`에서만 남긴다 (구조: 결정 요약)

#### STU-30 시뮬 실행 상태와 로그
- 제품·위치: Studio > Sim, 영역 crate `sim-core`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 목록 REST는 화면 호출자가 없고 상태는 운용 WS 기체 스냅샷의 `sim_instances`로 온다. 실행 창은 4단계 진행, 실패 사유, 로그 복사를 보인다. `GET /api/v1/sim/instances`, `frontend/src/telemetry/vehicle_snapshot_adapter.ts:186`, `frontend/src/fleet/SimRunStatusPane.tsx`
- 문제:
  - 시뮬 상태가 운용 스냅샷에 실려 운용 화면이 시뮬을 안다 (코드: `frontend/src/telemetry/vehicle_snapshot_adapter.ts:186`) (구조: 의존 규칙 "운용은 시뮬을 모른다")
  - 로그는 실패 문장 안 400자·6줄 조각뿐이다 (코드: `backend/fleet/sitl_instance_service.py:106-118`)
- 개선:
  - Studio 시뮬 WS가 실행 이벤트(상태 전이, 단계 진행, degraded 항목)를 생성 스키마로 보낸다. REST 목록·상세도 같은 모양이다 (구조: 기술 스택 WS 계약)
  - 컨테이너별 로그를 실행 상세에서 보고 내려받는다. 실행 기록과 함께 보관한다
  - GCS 스냅샷에는 시뮬 상태를 싣지 않는다. GCS는 붙은 기체에 시뮬 표시만 한다(STU-34)

#### STU-31 시뮬 동반 컴퓨터 페어링
- 제품·위치: Studio > Sim, 영역 crate `sim-core` (페어링 자체는 GCS)
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 동반 컨테이너가 안에서 `dxsky_setup pair --json`으로 자동 페어링하고, 실패하면 관리자가 다시 시도한다. 시뮬 호스트가 루프백일 때만 되고 다른 PC면 거절한다. 동반 포트도 루프백에만 연다. `POST /api/v1/vehicles/{vehicle_id}/sim/companion/pair`, `backend/fleet/sim_companion_pairing.py`, `frontend/src/fleet/SimCompanionPairingPane.tsx` (코드: `backend/fleet/sitl_instance_service.py:804`, `backend/fleet/sitl_companion.py:103`)
- 문제:
  - 시뮬 코드가 등록, 장치 저장소, 등록부 내부를 직접 쓴다 (코드: `backend/fleet/sim_companion_pairing.py`) (구조: 왜 다시 나누는가)
  - 신원이 바뀐 동반을 옛 장치로 보이거나, sysid 배정이 남아 다시 페어링 못 한 결함 이력 (이슈 #434, #435)
  - 실패 메시지를 서버 문장 그대로 보인다 (코드: `frontend/src/fleet/SimCompanionPairingPane.tsx`)
  - 시뮬 PC와 GCS PC가 다르면 AI 배포, 기록 받기, 탐지, 짐벌 제어를 시뮬로 시험할 수 없다 (구조: `docs/design/sim-to-real.md` 네트워크)
- 개선:
  - 페어링은 GCS가 한다. Studio는 호스트 포트 `pair_companion`을 부르고 결과 코드만 받는다 (구조: 영역 사이의 공개 인터페이스 `sim-api`)
  - 동반 포트를 슬롯 포트 계획(47101 + 4n)으로 LAN에 열고 GCS 주소를 컨테이너에 넣는다. 드론 wire 계약(서명, 봉투, 고정 TLS)이 그대로라 실기체가 같은 망에 있는 것과 보안 수준이 같다
  - 다시 시도는 멱등이다. 같은 실행의 동반은 같은 장치로 맞추고, 신원이 바뀌었으면 옛 장치를 먼저 해제한다
  - 드론 저장소 커밋에서 동반 이미지를 만드는 일은 sim-core가 계속 한다 (코드: `backend/fleet/sim_companion_commit_images.py`)

#### STU-32 공유 월드(여러 기체 한 월드)
- 제품·위치: Studio > Sim, 영역 crate `sim-core`
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 월드 컨테이너 하나와 기체별 PX4 컨테이너를 같은 `GZ_PARTITION`으로 묶어 서로 보이고 부딪치게 한다. PX4 전용, 간격 3 m 이상, 원점 2 km 이내, 지도에서 출발점, 마지막 기체가 나가면 닫힘, 착지 높이는 lidar로 잰다. 시작 요청의 공간 선택으로 쓴다(전용 연산 없음). `backend/fleet/sim_open_world_sessions.py`, `docs/decisions/2026-10-25_sim_open_world.md`, (시험: `tests/fleet/test_sim_open_world_sessions.py`)
- 문제:
  - 독립 공간과 공유 월드가 다른 길(세션 개체, 재입양 범위)로 갈라져 있다 (코드: `backend/fleet/sim_open_world_sessions.py`, `sitl_instance_service.py` 재입양 판정)
  - 출발점 기하 상수를 화면과 서버가 따로 둔다 (코드: `frontend/src/fleet/sim_open_world_geometry.ts:3`)
  - 모델 생성·삭제 성공을 `gz service` 출력 문자열로 판정한다 (코드: `backend/fleet/sim_open_world_sessions.py:533`)
- 개선:
  - 공간 구분을 없애고 `SimRun` 하나에 기체 슬롯 N개로 둔다. 독립 공간은 기체 하나짜리 실행이다. 실행 중 기체를 더하고 빼는 것은 슬롯 변경이다
  - 출발점 검사는 서버 한 곳에서 하고 화면은 결과만 보인다
  - ArduPilot 제외는 엔진 제약(같은 월드에서 1 ms 물리)이 풀릴 때까지 그대로 (코드: `docs/decisions/2026-10-25_sim_open_world.md` O5)

#### STU-33 시뮬 카메라·짐벌·영상
- 제품·위치: Studio > Sim, GCS > 운용 영상 카드(받는 쪽), 영역 crate `sim-core`, `vehicle-model`
- 사용자: 엔지니어, 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `x500_gimbal`에 등록 카메라의 화각, 짐벌 범위·속도를 넣는다. 시뮬 카메라가 1280×720 RTSP를 내고 동반 relay 또는 MediaMTX로 GCS 영상 카드에 간다. 시작 때 시뮬 카메라를 탑재 장비 등록부에 자동 등록한다. `backend/fleet/sim_camera_payload.py`, `backend/fleet/sim_vehicle_model/gimbal_model_sdf.py`, `backend/fleet/sitl_companion.py:68-127` (이슈 #487, #689)
- 문제:
  - 짐벌은 늘 몸체 바닥 가운데에 달리고 링크 질량 0.1 kg×4 고정, 토크 무제한, 지연 없음이다 (이슈 #802)
  - 카메라는 왜곡 없는 핀홀, 늘 16:9이고 줌·노이즈·모션 블러가 없다 (이슈 #803)
  - SIYI 같은 제조사 프로토콜 경로는 랩 구성에만 있고 확인되지 않았다 (이슈 #804)
  - Studio와 GCS가 다른 PC면 relay 위치가 정해지지 않았다 (구조: 열린 질문)
  - relay가 `host.docker.internal`을 당겨 설치본에서 영상이 안 나온 결함 이력 (이슈 #480)
- 개선:
  - 짐벌 Level 2: 설계의 장착 위치·방향, 등록 무게로 링크 질량·관성, 축별 토크 한계, 2차 응답과 지연 (이슈 #802)
  - 카메라 후처리: 센서 비율, 렌즈 왜곡, 노이즈, 디지털 줌, 모션 블러 (이슈 #803)
  - 제조사 프로토콜 어댑터. 카탈로그 `control_protocol`로 고르고 SIYI가 먼저다 (이슈 #804)
  - 영상은 실기체 동반 relay와 같은 방향으로 GCS가 시뮬 PC의 슬롯 포트(47102 + 4n)에서 RTSP로 당긴다. 경로는 호스트 포트 `register_video_relay`로 알린다. 슬롯마다 해상도와 비트레이트를 고르고, 연결 점검(STU-49)에서 잰 처리량으로 동시 영상 수를 미리 경고한다
  - 시뮬 카메라 등록은 호스트 포트 `mount_sim_camera`로 하고 실패는 degraded 항목으로 보인다

#### STU-34 GCS에 시뮬 기체 붙이기
- 제품·위치: Studio > Sim(연결된 GCS), GCS > 운용(시뮬 표시), 영역 crate `sim-core` (`sim-api` 호스트 포트), GCS 쪽 구현은 `apps/simi-gcs` 조립 코드
- 사용자: 엔지니어, 관리자
- 구분: 신규
- 우선순위: P0
- 현재: 같은 프로세스 안에서 시뮬 서비스가 링크 추가·제거, 등록부, 페어링, 탑재 장비, 영상 relay를 콜백으로 직접 부른다 (코드: `backend/fleet/sitl_instance_service.py` 생성자 의존, `backend/api/routers/vehicle_sim.py`)
- 문제:
  - 두 제품으로 나뉘면 프로세스 안 호출을 쓸 수 없다 (구조: 영역 사이의 공개 인터페이스 `sim-api`)
  - GCS 재기동 때 시뮬 기체를 다시 붙잡지 못한 결함 이력 (이슈 #545)
- 개선:
  - 호스트 포트 연산: sysid 할당과 라이브 링크 충돌 검사, 링크 열기·닫기, 동반 페어링, 시뮬 카메라 등록, 영상 시작 명령, relay 경로 등록, 등록부 정리 (구조: `sim-api`)
  - `simi-studio`는 GCS 관리자가 발급한 서비스 토큰으로 GCS 공개 API를 부른다. GCS 주소는 같은 PC든 다른 PC든 지정한다. `simi-dev`는 프로세스 안 구현을 쓴다
  - 붙이기는 실행 id 기준 멱등이다. GCS가 재기동하면 Studio가 다시 붙이고, Studio가 사라지면 GCS는 링크 침묵 규칙으로 끊긴 것으로 보인다
  - GCS 화면은 시뮬 기체에 시뮬 표시를 늘 보인다. 운용 화면과 안전 규칙은 실기체와 같다 (원칙: 상태는 정직하게)
  - GCS가 없으면 붙이지 않고 시나리오만 돈다
- 안전: 부록 A 15(sysid 충돌이면 붙이지 않는다), A 20(링크 사망은 침묵으로만 판정)

#### STU-35 시뮬 기체 만들기 마법사
- 제품·위치: GCS > 기체 관리 > 등록부(시뮬 만들기), 영역 crate 없음
- 사용자: 관리자
- 구분: 폐기
- 우선순위: P0
- 현재: SYSID·이름·펌웨어·기체형·사양 버전, Home(지도와 지형 고도 조회), 확인의 3단계로 플릿 등록부에 시뮬 기체를 등록하고 사양을 배정한다. 컨테이너는 띄우지 않는다. `frontend/src/fleet/SimCreateWizard.tsx` (부르는 API는 `vehicle-registry`, `flt` 담당)
- 문제: 시뮬 실행이 등록부 항목과 sysid에 묶이는 원인이다 (코드: `backend/fleet/sitl_instance_service.py:663`)
- 개선: 없앤다. Studio에서 설계·월드·출발점으로 실행을 만들고(STU-29), GCS 등록부 항목은 붙일 때 호스트 포트가 만든다(STU-34). Home은 시나리오 출발점이다

#### STU-36 펌웨어 종류·판 고르기
- 제품·위치: Studio > Sim, 영역 crate `sim-core`, `vehicle-model`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 펌웨어 종류만 고르고 판은 이미지 하나로 고정이다(PX4 1.17.0 자체 이미지, ArduPilot 외부 이미지). ArduPilot은 설계 기반 모델이 없고 기본 프레임으로 뜬다 (코드: `backend/fleet/sitl_container_specs.py:84-95`, `backend/fleet/sitl_instance_service.py:999-1000`) (이슈 #713)
- 문제:
  - 실기체와 같은 판으로 시험할 수 없다 (이슈 #713)
  - PX4·ArduPilot 이기종 지원이 제품 차별점인데 설계 기반 시뮬은 PX4만 된다 (원칙: PRODUCT.md Positioning)
- 개선:
  - 이미지 판 목록을 데이터(판, 태그, sha256, 이미지 ID, 패치 목록)로 두고 실행에 판을 기록한다
  - ArduPilot 설계 기반 모델(SITL 파라미터 생성) 출력기를 둔다. PX4·ArduPilot 이기종 지원이 제품 차별점이라 설계 기반 시뮬도 둘 다 된다

#### STU-37 무인 자동 실행
- 제품·위치: Studio > Sim(실행 대기열), 영역 crate `sim-core`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 사람이 몰지 않는 비행은 비행 점검 하나뿐이고 한 번에 하나다. 벤치마크는 개발 스크립트로만 돈다 (코드: `backend/fleet/sim_flight_check/flight_check_service.py`, `dev/scripts/run_sim_benchmark.py`)
- 문제: 설계를 바꿀 때마다 여러 시나리오를 한 번에 돌려 비교할 방법이 제품에 없다 (구조: 프로세스와 배포 "설계 반복, 자동 시험")
- 개선:
  - 시나리오 묶음(설계 × 시나리오 × seed)을 대기열로 돌린다. 동시 실행 수는 PC 자원으로 정한다
  - 시나리오 실행기가 MAVLink로 기체를 몰고 결과를 검증 기록으로 남긴다. 실행 시간 배수와 sim 시각·wall 시각을 함께 적는다 (코드: `dx-sky_drone/sitl/README.md` 두 시계)
  - 이미지가 없으면 거절하지 않고 준비 단계로 넣는다
  - 시뮬 PC의 GPU·CPU 작업(실시간 실행, 무인 실행, 재구성, 바람 풀이, Gaussian Splatting 학습)은 모두 이 대기열 하나를 지난다. GCS에 붙은 실시간 실행이 언제나 먼저이고, 다른 작업은 동시 수를 줄이거나 다음 단계 시작을 미뤄 자원을 양보한다
  - 시작 전에 필요 자원을 어림해 실시간 배수(목표 0.95 이상)를 지키지 못할 조합은 미리 알린다. 실행 중 배수가 0.95 아래로 10 s 넘게 떨어지면 degraded 항목으로 보이고 그 구간을 실행 기록에 표시한다 (구조: `docs/design/sim-to-real.md` 시간)
- 안전: 시나리오 실행기는 자기 실행의 SITL 링크에만 보낸다. 시동을 SITL 이미지로 제한하는 지금 시험 하네스 규칙을 따른다 (시험: `tests/e2e/sitl_loop_harness.py`)

#### STU-38 엔진 포트와 두 엔진(Gazebo 먼저, Isaac Sim 다음)
- 제품·위치: Studio > Sim, 영역 crate `sim-core`(엔진 포트), `vehicle-model`·`world` 출력기 feature(`gazebo`, `isaac`)
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 엔진은 Gazebo(Jetty)뿐이고 시뮬 서비스가 Gazebo와 Docker 세부를 바로 다룬다 (코드: `backend/fleet/sitl_instance_service.py`, `docs/decisions/2026-10-23_px4_gazebo_jetty_migration.md`)
- 문제:
  - Gazebo Jetty(ogre2)는 렌즈 왜곡, 실행 중 줌, 모션 블러, 롤링 셔터를 지원하지 않는다 (이슈 #803)
  - Gazebo는 Gaussian Splatting을 그리지 못한다. 촬영으로 만든 사실적 시각 층(W3), AI 검증(STU-54), 합성 데이터(STU-55)에는 사실적 렌더링 엔진이 있어야 한다 (구조: `docs/design/sim-to-real.md` 엔진)
- 개선:
  - 엔진 포트를 처음부터 두 엔진 전제로 정한다: 설계·월드 싣기, 기체 생성·제거, 시간 진행(lockstep), 센서 출력 경로, 지상진실 스트림, 상태 이벤트, `simi-aero` 힘 연결, 라벨 출력(분할·경계 상자·깊이)
  - Gazebo를 먼저 만든다. 빠른 물리, 대량 무인 실행, 지금 제품과의 연속성을 맡는다
  - Isaac Sim을 다음에 더한다. Gaussian Splatting 월드(3DGRUT USD 산출물을 우리 출력기로 싣는다. NuRec은 선택 경로), 사실적 카메라, 합성 데이터 도구(Replicator)를 맡는다. Ubuntu 시뮬 PC에서 돈다
  - AirSim과 Project AirSim은 뒤의 대상이다. 지금은 출력기 인터페이스만 정한다. Gazebo Gaussian 카메라 렌더러는 별도 R&D 트랙이다
  - PX4와 Isaac Sim을 lockstep으로 잇는 브리지(Pegasus Simulator, rs_isaac_uav_sim 등)는 Isaac Sim 순서에서 근거로 정한다
  - Isaac Sim 소스는 Apache 2.0이지만 Omniverse Kit를 제3자에게 재배포하면 NVIDIA AI Enterprise 라이선스가 필요하다. 그래서 설치본은 Isaac Sim을 싣지 않고, 설치기는 고객이 받은 Isaac Sim 이미지를 가리킨다. 사용자가 법무 검토 없이 진행하기로 했다(2026-12-09)
  - 엔진 동등성 수용 기준을 상시 시험으로 둔다: 같은 VehicleDesign·월드·시나리오·seed에서 두 엔진의 표준 비행 점검 지표가 합격 기준 안, PX4 lockstep 유지, 시뮬 PC에서 기체 2대 이상 실시간 배수 0.95 이상, 시뮬 카메라 GSD 확인 통과. Isaac Sim 전에는 Gazebo 단독 기준으로 돈다 (STU-45)
  - 엔진이 바뀌어도 기체·월드 정의는 우리 데이터에 있다 (구조: 영역과 소유 데이터)

### 검증

#### STU-39 시뮬 비행 점검
- 제품·위치: Studio > Validation(기체 설계에서 바로 실행), 영역 crate `validation`(기준·판정), `sim-core`(실행)
- 사용자: 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 사양 버전마다 PX4 임시 SITL로 이륙 10 m, 호버 30 s, 북쪽 20 m 왕복, 착륙을 돌리고 지표 19개를 기준표로 판정한다(통과·실패 사유, 위반 항목). 한 번에 하나이고 버전마다 마지막 결과 하나를 저장한다. `GET /api/v1/vehicle-spec-versions/{version_id}/sim-flight-check`, `POST /api/v1/vehicle-spec-versions/{version_id}/sim-flight-check`, `backend/fleet/sim_flight_check/`, `frontend/src/fleet/SimFlightCheckPanel.tsx`, (시험: `tests/fleet/test_sim_flight_check.py`)
- 문제:
  - 합격 기준이 SITL로 맞춰 본 적 없는 초기값이다 (코드: `docs/references/sim_flight_check.md:11,81`, `backend/fleet/sim_flight_check/flight_check_criteria.py`) (이슈 #824)
  - 한 번에 하나만 돌고(409 `sim_flight_check_busy`) 컨테이너 이름이 고정이다 (코드: `backend/fleet/sim_flight_check/flight_check_containers.py`)
  - 진행을 서버는 `docker logs` 2 s 폴링, 화면은 GET 2 s 폴링으로 본다 (코드: `backend/fleet/sim_flight_check/flight_check_service.py`, `frontend/src/fleet/sim_flight_check_queries.ts:6,16`)
  - 마지막 결과 하나만 남아 이력 비교가 안 된다 (코드: `flight_check_service.py`)
  - 짐벌, 바람, 배터리 소모, 고장은 보지 않는다 (코드: `docs/references/sim_flight_check.md`)
  - 응답 타입을 화면이 손으로 적는다 (코드: `frontend/src/api/sim_flight_check_api.ts`)
- 개선:
  - 비행 점검을 내장 시나리오 표준 점검으로 바꾼다. 실행은 sim-core 대기열(STU-37), 판정은 validation이 한다
  - 합격 기준은 버전 있는 기준 파일에서 읽고 결과는 기준 id·버전을 적는다 (이슈 #824)
  - 결과를 검증 기록(STU-40)으로 모두 보관하고 버전 간 비교를 보인다
  - 진행은 Studio 시뮬 WS로 받는다
  - 약풍·강풍 점검을 같은 시나리오의 변형으로 둔다 (이슈 #825)

#### STU-40 검증 기록과 합격 기준
- 제품·위치: Studio > Validation, 영역 crate `validation`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 공통 검증 기록 형식(스키마 v2)과 합격 기준 파일은 개발 스크립트에만 있다. 결과는 개발 PC `var/`에 JSON으로 남는다 (코드: `dev/scripts/sim_verification_records.py`, `dev/sim_verification/acceptance_criteria.json`), (시험: `tests/test_sim_verification_records.py`, `tests/test_sim_acceptance_criteria.py`)
- 문제: Studio에서 돌린 시험이 증빙 형식으로 남지 않는다. 시연에서 결과 근거를 말할 수 없다는 지적이 있었다 (이슈 #662, #809)
- 개선:
  - 기록 한 건은 지표 하나의 비교 하나다. 필드는 스키마 v2 그대로(대상 모델 판, 기준 데이터와 해시, 엔진 판, timestep, seed, 기준 id·버전, 검증 유형, 상태, 적용 범위, 한계) (이슈 #824)
  - 기준 데이터가 없으면 `no_reference_data`이고 합격이 아니다. 기준 없이 통과·실패를 만들려 하면 거부한다 (이슈 #809)
  - 기준은 시험 전에 정하고, 바꾸면 이유와 이전 값을 남긴다. 바꾼 기준으로는 다른 데이터로 다시 평가해야 합격이다 (이슈 #824)
  - SQLite에 저장하고 파일로 내보낸다. 부품·사양 신뢰 정보(STU-07, STU-15)가 이것을 읽는다

#### STU-41 지상진실 기록
- 제품·위치: Studio > Validation, 영역 crate `sim-core`(수집), `validation`(사용)
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: GCS 시뮬에는 없다. 드론 저장소 벤치는 물리엔진의 실제 위치·자세·짐벌각을 sim 시각과 wall 시각 둘 다로 기록해 컴패니언·카메라 기록과 대조한다 (코드: `dx-sky_drone/sitl/truth/gztruth`, `dx-sky_drone/sitl/README.md` 지오태그 검증)
- 문제: 시뮬 결과를 기체·서버가 말한 값과 비교할 독립 기준이 Studio에 없다. 실비행에는 이 기준이 없어 시뮬에서만 잡을 수 있는 결함이 있다 (코드: `dx-sky_drone/sitl/README.md`)
- 개선:
  - 엔진 포트가 지상진실 스트림(기체·짐벌·탐지 대상 자세, 두 시계)을 내고 실행 기록에 저장한다
  - 검증 기록의 기준 데이터와 공유 월드 참여 기체 위치(STU-28)로 쓴다

#### STU-42 비행 기록 들여오기
- 제품·위치: Studio > Validation, 영역 crate `validation`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0 (소티 아카이브, ULog, 외부 CSV)
- 현재: 없음 (이슈 #817)
- 문제: 실비행과 GCS로 운용한 시뮬 비행을 설계 대비로 평가할 입력이 없다 (구조: 프로세스와 배포 제품 사이의 흐름)
- 개선:
  - GCS 소티 아카이브(`sortie.json`, `events.jsonl`, `channels/*.jsonl`)를 형식 그대로 들여온다
  - PX4 ULog(실기체·SITL)를 시간축 맞춘 표준 시계열(자세·속도·위치, 액추에이터 출력, 배터리 전압·전류, 짐벌 자세)로 바꾼다 (이슈 #817)
  - 외부 센서 CSV가 있으면 같은 시간축에 붙인다 (이슈 #817)
  - 기록마다 실기체, VehicleDesign, 보정 프로필 참조를 달고 보정용·검증용을 구분한다 (이슈 #819)

#### STU-43 설계 대비 평가 보고서
- 제품·위치: Studio > Validation, 영역 crate `validation`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 호버 추력 합, 반토크, 배터리 소모 속도를 계산값과 비교하는 개발 스크립트만 있다 (코드: `dev/scripts/check_spec_sim_hover.py`, `docs/references/sim_model_consistency.md`)
- 문제: 제품 화면에 없다. Studio 설계 → GCS 비행 → Validation 보고서가 단계 8 끝 조건이다 (구조: 단계)
- 개선:
  - 시뮬 실행이나 들여온 비행 기록을 VehicleDesign 계산값(호버 전류, 비행시간, 호버 명령, 자세 응답)과 비교해 검증 기록과 보고서 파일로 낸다
  - 값마다 어느 설계 해시, 부품 판, 월드 버전, 엔진 판, 기준 판에서 나왔는지 끝까지 따라간다 (이슈 #825)

#### STU-44 벤치마크 세트와 통합 검증 사례
- 제품·위치: Studio > Validation, 영역 crate `validation`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 대표 기체 세트(카탈로그 부품 이름으로 정의)와 SITL 비행 벤치마크가 개발 스크립트로 있고 기준 파일은 비어 있다 (코드: `dev/sim_benchmark/vehicles.json`, `dev/sim_benchmark/baseline.json`, `docs/references/sim_benchmark.md`)
- 문제:
  - 물리 모델이나 PX4 설정을 바꿀 때 기체별 회귀를 제품 안에서 못 본다 (이슈 #756)
  - 바람·공력 검증 사례와 통합 사례가 없다 (이슈 #816, #825)
- 개선:
  - 벤치마크 세트를 Studio 데이터로 들여오고 무인 자동 실행(STU-37)으로 돌린다. 기준은 첫 실제 실행 결과로 채우고 손으로 적지 않는다 (코드: `docs/references/sim_benchmark.md`)
  - 같은 기체를 무풍·약풍·강풍에서 날리는 통합 사례를 내장 시나리오 묶음으로 둔다 (이슈 #825)

#### STU-45 엔진 간 비교
- 제품·위치: Studio > Validation, 영역 crate `validation`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 없음. 엔진이 하나다
- 문제: 고충실도 엔진을 들이면 같은 설계가 엔진마다 다르게 나는지 봐야 한다 (구조: 영역과 소유 데이터 검증 행)
- 개선: 같은 시나리오·설계·seed를 두 엔진에서 돌려 지표별 차이를 검증 기록으로 남긴다. 엔진 동등성 수용 기준(STU-38)을 실행마다 확인하는 데 쓴다

#### STU-46 물리 재현
- 제품·위치: Studio > Validation, 영역 crate `validation`, `sim-core`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 없음 (이슈 #818)
- 문제: 제어기 영향 없이 물리만 실측과 비교할 길이 없다 (이슈 #818)
- 개선: 들여온 비행의 모터 명령(과 측정 바람)을 시뮬 물리에 그대로 넣어 자세·가속도·전류를 실측과 비교한다. 결과는 독립 검증용과 보정용으로 구분해 기록한다 (이슈 #818)

#### STU-47 System Identification
- 제품·위치: Studio > Validation, 영역 crate `validation`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 없음 (이슈 #820)
- 문제: 보정 프로필(STU-19) 값을 사람이 손으로 구해야 한다 (이슈 #820)
- 개선: 들여온 비행 데이터로 관성, 모터 시정수, 항력 계수, 배터리 내부 저항을 최적화로 추정해 보정 프로필 후보로 낸다. 신뢰구간과 식별 가능성 경고를 함께 내고 사람이 확인한 뒤 저장한다 (이슈 #820)

#### STU-48 응용 검증: GSD·촬영 범위·지오태그
- 제품·위치: Studio > Validation, 영역 crate `validation`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 크기 아는 표적으로 GSD·촬영 범위를 공식값과 대조하는 개발 스크립트와, 드론 벤치의 지오태그·영상 지오로케이션 검증이 따로 있다 (코드: `dev/scripts/check_sim_camera_gsd.py`, `dx-sky_drone/sitl/README.md`) (이슈 #690)
- 문제: 제품 안에서 못 돌린다. 카메라 후처리(STU-33)를 넣은 뒤 GSD가 그대로 맞는지 다시 볼 수단이 필요하다 (이슈 #803)
- 개선: 표준 표적 월드와 측량 시나리오를 내장하고 결과를 `application` 유형 검증 기록으로 남긴다

### Sim-to-Real

#### STU-49 시뮬 PC와 GCS 연결·짝짓기·연결 점검
- 제품·위치: Studio > Sim(연결된 GCS), GCS > 설정(시뮬 PC 연결), 영역 crate `sim-core`, GCS 쪽은 `apps/simi-gcs` 조립 코드
- 사용자: 엔지니어, 관리자
- 구분: 신규
- 우선순위: P0
- 현재: 시뮬이 GCS 프로세스 안에 있다. 다른 PC 시뮬은 MAVLink만 되고(`sim_host` 설정) 동반은 거절한다. 영상 수신 주소는 손으로 설정한다 (코드: `backend/config.py:95`, `backend/fleet/sitl_instance_service.py:588`, `:804`, `backend/fleet/sitl_container_specs.py:107-110`)
- 문제:
  - 시뮬은 자원이 커서 전용 시뮬 PC에서 돌고 GCS는 다른 PC에서 같은 Wi-Fi로 붙는다. 이 구성이 기본이 된다 (구조: `docs/design/sim-to-real.md` 배치)
  - 서비스 토큰 복사, IP 변경, 공유기 클라이언트 격리, Windows 공용 네트워크, 방화벽은 사용자가 원인을 알기 어렵다 (원칙: 어려운 설정은 GCS가 대신)
- 개선:
  - 원칙: 시뮬 기체는 네트워크에서 실기체와 똑같이 보인다. GCS는 실기체에 쓰는 같은 코드로 링크를 열고, 페어링하고, 영상을 당긴다. 시뮬 전용 통신 코드를 두지 않는다
  - 짝짓기: GCS 관리자가 GCS에서 일회용 10자 코드(Crockford base32, `XXXXX-XXXXX`)를 띄우고, Studio가 mDNS로 GCS를 찾아 코드를 넣는다. 서로 인증서를 고정하고 서비스 토큰을 발급한다. 저장 기준은 IP가 아니라 GCS 인증서 지문이다. mDNS가 막힌 망은 주소를 직접 넣는다
  - 슬롯 포트 계획: 슬롯 n의 MAVLink(UDP) 47100 + 4n, 동반 47101 + 4n, 영상 47102 + 4n. 설치기가 시뮬 PC에 이 범위의 개인 네트워크 방화벽 규칙을 넣는다
  - MAVLink는 UDP다. 실제 IP 무선 링크처럼 손실이 GCS에 보여야 링크 두절과 페일세이프가 실제처럼 시험된다
  - 연결 점검: 짝지을 때와 실행 시작 전에 연결마다 양쪽에서 확인한다(GCS가 HEARTBEAT 수신을 API로 되돌려 줌). 막히면 클라이언트 격리, 공용 네트워크, 방화벽 규칙 없음처럼 원인별로 알린다
  - Wi-Fi 기본 손실·지연·처리량을 재서 실행 기록에 남긴다. 시나리오가 넣는 손실은 이 위에 더해진다
  - 시계: 붙일 때와 1분마다 API 왕복으로 두 PC의 시계 차이를 재서 실행 기록에 남긴다. GCS 소티와 지상진실을 같은 시간축에 놓기 위해서다
  - GCS의 "Studio 열기"는 짝지은 시뮬 PC의 Studio 화면 주소로 가는 링크다. Studio 화면은 웹이라 GCS PC에 따로 설치하지 않는다
- 안전: 부록 A 15(sysid 충돌이면 붙이지 않는다), A 20(링크 사망은 침묵으로만 판정)

#### STU-50 실측 재현 비행
- 제품·위치: Studio > Validation(소티에서 재현), 영역 crate `validation`, `sim-core`, `world`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 없음. 실비행과 시뮬을 같은 조건으로 맞춰 비교할 길이 없다 (이슈 #817, #818)
- 문제: 시뮬 결과를 실비행 예측에 쓰려면 같은 월드, 같은 날 바람, 같은 임무, 같은 기체로 돌린 차이를 재야 한다. 이것이 Sim-to-Real의 중심이다 (구조: `docs/design/sim-to-real.md` 재현 비행)
- 개선:
  - 들여온 소티(STU-42) 하나에서 재현 시나리오를 자동으로 만든다: 그 현장의 월드 버전, 그 비행 FC 로그의 기체 바람 추정 재생(A2), 같은 임무와 출발점, 배정된 VehicleDesign과 보정 프로필
  - 무인으로 seed만 바꿔 여러 번 돌려 난류 분산을 본다
  - 기체 바람 추정은 재현의 입력으로만 쓰고 바람 정확도의 정답으로 쓰지 않는다
  - 위치·자세 궤적, 모터 출력, 전류·전압, 비행 시간, 바람 추정을 비교해 검증 기록으로 남긴다
  - 차이가 체계적이면 System Identification(STU-47)으로 보정 후보를 낸다. 보정에 쓴 비행은 독립 검증에 쓰지 않는다 (이슈 #819)
  - 결과는 충실도 조합(월드·바람·기체·통신·센서 단계)과 함께 신뢰 범위 표로 낸다. 실시간 배수가 떨어진 구간은 비교에서 빼고 표시한다

#### STU-51 실행 보기
- 제품·위치: Studio > Sim(실행 상세), 영역 crate `sim-core`, 화면 `packages/scene3d`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 없음. Gazebo는 화면 없이 컨테이너 안에서 돌고, 시뮬을 눈으로 보는 수단은 GCS 지도와 영상 카드뿐이다 (코드: `backend/fleet/sitl_container_specs.py`)
- 문제:
  - 무인 실행은 GCS 없이 돌아 기체가 어떻게 날았는지 볼 곳이 없다
  - GCS는 기체가 보고한 값만 보여서 바람·고장 시나리오에서 물리엔진의 실제 움직임과 비교할 수 없다
- 개선:
  - 3D 장면에 월드 지형·건물과 기체를 그린다. 위치·자세는 지상진실 스트림(STU-41)에서 온다
  - 기체가 보고한 위치를 겹쳐 그려 차이가 보이게 한다
  - 시뮬 카메라 영상, 바람장 단면, 시나리오 이벤트 시간표를 같은 화면에 둔다
  - 끝난 실행은 같은 화면에서 다시 재생한다
  - 엔진 화면을 띄우지 않고 공용 three.js 장면을 쓴다. 엔진이 바뀌어도 화면은 같다

#### STU-52 월드 정확도 보고서
- 제품·위치: Studio > World(월드 상세), 영역 crate `world`, `validation`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 없음. 월드가 실제와 얼마나 같은지 재는 길이 없다
- 문제: 월드가 실제와 다르면 비행도 영상도 맞지 않는다. 월드 품질을 모른 채 낸 Sim-to-Real 결과는 근거가 약하다 (구조: `docs/design/sim-to-real.md` 정확도 보고서)
- 개선:
  - 기준은 있는 것 중 가장 좋은 것을 쓰고 등급으로 적는다: 1) 재구성에 쓰지 않은 RTK 검사점(선택), 2) 기체 RTK 위치와 재구성된 카메라 위치의 차이, 3) 공개 DEM·VWorld 건물 높이와의 차이 지도
  - 촬영 범위, 빈 곳, 해상도, 편집한 영역(STU-57), 층마다 출처를 함께 낸다
  - 월드 버전에 붙고 검증 기록(STU-40)으로 남는다
  - 검사점이 없다고 월드를 막지 않는다. 등급이 낮게 적히고 그 월드로 낸 결과에 등급이 따라간다

#### STU-53 공개 데이터 바탕 지형·건물
- 제품·위치: Studio > World, 영역 crate `world`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 없음. GCS 임무 계획은 지형 패키지와 VWorld 건물을 쓰지만 시뮬은 쓰지 않는다 (코드: `backend/missions/terrain/`, `backend/spatial/vworld_features.py`)
- 문제: 촬영 범위 밖과 촬영 전 리허설에 쓸 바탕이 필요하다
- 개선:
  - 지도에서 범위를 고르면 공개 DEM(국토지리정보원 공개 DEM, GLO-30)과 VWorld 건물 윤곽·높이로 W1 월드를 만든다
  - 촬영 월드(STU-24)의 경계를 이 바탕에 맞춘다
  - 오프라인에서는 이미 받은 지형 패키지와 건물 캐시로 만든다. 지형 래스터는 GCS 지형 패키지 형식을 그대로 쓴다

#### STU-54 AI 모델 시뮬 검증
- 제품·위치: Studio > Validation(AI 검증), GCS > AI > 모델 상세 > 승인(증빙 들여오기는 DEP-04), 영역 crate `validation`, `sim-core`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 모델 승인 증빙은 사람이 적는 벤치·현장 기록뿐이다. 시뮬로 탐지 성능을 재는 길이 없다 (코드: GCS `POST /ai/models/{digest}/validations`, `ModelApprovalPanel.tsx`)
- 문제:
  - 승인하는 사람이 어느 조건에서 모델이 무너지는지 모른 채 정한다
  - 현장에서 정답 라벨을 모으기 어렵다. 시뮬에는 지상진실(STU-41)이 있어 라벨 없이 정확도를 잴 수 있다
- 개선:
  - 모델 패키지는 GCS에서 내려받은 파일(DEP-06)을 같은 digest로 들여온다. 서명·모양 검사는 GCS 등록 검사와 같다
  - 시뮬 기체의 동반 컴퓨터에서 실기체와 똑같이 돌린다. 검증 경로와 운용 경로가 같다. 무인 실행은 Studio가 동반 컨테이너 시작 때 패키지를 설치 상태로 넣고, GCS가 붙은 실행은 GCS 배포 경로로 보낸다. 드론 쪽 설치 진입점은 드론 저장소와 맞춰 확인한다
  - 시나리오 묶음(STU-37)으로 시간대, 조명, 날씨, 고도, 짐벌 각, 바람, 대상 배치를 바꿔 돌린다
  - 지표: 정밀도, 재현율, 위치 오차(지상 좌표), 추론 지연, 조건별 분해. 충실도 조합(월드·센서 단계)과 함께 검증 기록으로 남긴다
  - 결과를 서명된 검증 기록 파일로 내보낸다. GCS 승인 화면이 증빙으로 들여온다
  - 실비행 탐지 기록이 있으면 같은 조건의 시뮬 결과와 비교해 시뮬과 실제의 차이를 함께 보인다

#### STU-55 학습용 합성 데이터 생성
- 제품·위치: Studio > Validation(합성 데이터), 영역 crate `validation`(데이터셋), `sim-core`(렌더링), `world`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 없음. 학습 데이터는 제품 밖에서 모은다
- 문제: 현장 영상에 라벨을 붙이는 비용이 크고, 드문 조건(역광, 비, 저고도 사선, 가려진 사람)은 모으기 어렵다
- 개선:
  - 시나리오와 무작위화 범위(시간대, 조명, 날씨, 카메라 사양·자세, 대상 종류·수·자세·배치, 지표 재질)로 생성 작업을 정의한다. 작업은 시뮬 PC 대기열(STU-37)로 돈다
  - 라벨은 엔진이 지상진실에서 직접 낸다: 2D·3D 경계 상자, 분할 마스크, 깊이, 대상 지리 좌표, 카메라 내부·외부 파라미터. Gazebo는 분할·경계 상자 카메라 센서를, Isaac Sim은 Replicator를 엔진 포트의 라벨 출력으로 쓴다
  - COCO와 YOLO 형식으로 내보낸다. 데이터셋에 버전과 내용 해시를 두고 월드 버전, 충실도 조합, 무작위화 설정, seed, 엔진 판을 적는다. 학습 결과 모델이 어느 데이터셋에서 왔는지 STU-54 검증 기록까지 이어진다
  - 사실적 시각 층(W3, Isaac Sim)이 기본 렌더러다. Gazebo 데이터셋은 그렇다고 표시한다
  - 만드는 순서의 맨 마지막이다 (구조: `docs/design/sim-to-real.md` 만드는 순서)
  - 학습 자체는 제품 밖이다. 데이터셋을 내보내고 학습된 모델을 GCS에 등록(DEP-01)하는 데서 다시 만난다

#### STU-56 탐지 대상 자산 라이브러리
- 제품·위치: Studio > World(자산), 영역 crate `world`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 월드에 탐지 대상 켬/끔 표시 하나가 있다. 사람이 땅에 묻힌 배치 결함 이력이 있다 (코드: `backend/fleet/sitl_world_catalog.py` `detection_targets`) (이슈 #556)
- 문제: 시나리오 이벤트(STU-26), AI 검증(STU-54), 합성 데이터(STU-55)가 같은 대상 자산을 써야 결과를 비교할 수 있다
- 개선:
  - 자산마다 종류(사람, 차량, 구조물 등), 외형(엔진별 메시·재질), 치수, 라벨 클래스, 출처와 라이선스, 버전을 둔다
  - 배치는 월드 지면 높이에 붙여 놓는다. 땅에 묻히거나 뜨지 않았는지 배치 때 검사한다 (이슈 #556)
  - 라이선스가 불분명한 자산은 들이지 않는다

#### STU-57 월드 편집과 Blender·CAD 왕복
- 제품·위치: Studio > World(월드 편집), 영역 crate `world`
- 사용자: 엔지니어
- 구분: 신규
- 우선순위: P0
- 현재: 없음. 월드는 SDF 파일을 올리는 것뿐이고 고칠 수단이 없다 (코드: `backend/fleet/sitl_world_library.py`)
- 문제:
  - 영상·사진 재구성은 전선, 가는 기둥, 나뭇가지를 자주 놓친다. 드론에게 가장 위험한 장애물이다
  - 유리·수면은 형상이 깨지고, 움직이는 물체 흔적이 남는다
  - 아직 없는 시설(공사 예정 구조물)을 미리 시험할 수 없다
- 개선:
  - Studio 편집기에서 가는 장애물을 선과 높이로 그려 넣고, 유리·수면을 평면으로 바꾸고, 흔적을 지우고, 영역을 잘라 내고, 자산(STU-56)을 배치한다
  - 월드를 glTF·OBJ로 내보내고 원점 이동량과 좌표 정보(수평 CRS, 수직 datum)를 옆 파일로 함께 낸다. 큰 좌표는 Blender·CAD에서 정밀도가 깨지기 때문이다
  - Blender·CAD에서 고친 파일을 들여오면 옆 파일과 대조한 뒤 새 월드 버전이 된다. 바뀐 영역과 "수동 편집" 출처가 남고 정확도 보고서(STU-52)에 보인다
  - CAD 도면을 장애물로 들여온다
  - Blender(GPL)는 제품에 묶지 않고 사용자가 설치한 것을 외부 편집기로 쓴다. 재구성 파이프라인은 Blender 없이 돈다

### 영역 요약
- Studio가 기체와 월드의 정의를 가진다. VehicleDesign과 WorldPackage는 내용 해시가 ID인 불변 문서이고, 엔진은 엔진 중립 중간 모델을 받아 그리고 실행만 한다.
- 계산은 하나다. 부품 조합 계산과 시뮬 모델 생성이 `vehicle-model` crate의 같은 식을 쓰고 화면은 계산하지 않는다. 환경 조건, 지면 효과, 로터 간섭, 공력을 이 자리에 넣는다.
- 시뮬의 단위는 등록부 기체가 아니라 `SimRun`(설계 + 월드 버전 + 시나리오 + 엔진 판)이다. 닫힌 상태 기계, 실패 코드, degraded 항목으로 상태를 정직하게 보이고, 재기동해도 실행 전체를 되살린다. GCS에는 호스트 포트 하나로 붙는다.
- 검증을 개발 스크립트에서 제품으로 올린다. 공통 기록 형식, 버전 있는 합격 기준, 지상진실, 비행 기록 들여오기로 모든 결과가 어느 부품 판·설계·월드·엔진·기준에서 나왔는지 끝까지 따라간다. 이 추적성을 Studio의 차별점으로 본다(판단).
- Sim-to-Real은 현장 촬영 월드, 지형·건물 바람장, 실측 재현 비행으로 만든다. 시뮬 PC와 GCS PC는 시뮬 기체가 네트워크에서 실기체와 똑같이 보이는 방식으로 잇는다 (구조: `docs/design/sim-to-real.md`).
- 처음부터 완성형을 목표로 한다. 엔진은 Gazebo를 먼저, Isaac Sim을 다음에 만들고 엔진 포트는 처음부터 둘을 전제로 정한다. 월드는 영상·고화질 사진 한 번 촬영과 편집으로 만들고, 합성 데이터는 맨 마지막에 만든다. 엔진 위험은 실험용 PoC가 아니라 만드는 순서의 앞자리와 상시 동등성 시험으로 다룬다. VV&A 인정 체계는 기관 협의(Gate 0)가 정할 일이라 그 전에는 만들지 않는다 (이슈 #664).
