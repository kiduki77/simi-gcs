## 기록·검토 (rec)

- 범위: 기체(컴패니언)가 만든 소티 묶음을 GCS로 받고, 목록·상세·3D 다시 보기·지형 여유·촬영 판정으로 검토하고, 지우거나 옮기는 일. GCS가 직접 적는 사건(명령·경보·펜스 침범), 데이터 계보, 작업 감사 조회도 여기 둔다.
- 기존 근거: 라우터 `backend/api/routers/flight_records.py`, `sortie_capture_check.py`, `sortie_terrain.py`, `companion_retrieval.py`, `companion_log_pull_yield.py`, `flight_events.py`, `data_lineage.py`, `backend/api/operation_audit.py`, 화면 `frontend/src/review/`, 흐름 `docs/overview/flows.md` 4절, 계약 `docs/core/contracts.md` 저장 절.
- 공통 전제: GCS는 비행 데이터를 직접 적지 않는다. 소티는 기체가 정하고 이름은 `device_id/sortie_id` 두 칸이다(마이그레이션 `290cd0b7ea9c`, `docs/overview/product.md`). 새 판도 이 모델을 그대로 쓴다.
- 영역 crate: 회수·보관·판정·사건 기록은 `ops-records`. 컴패니언 서명 전송은 `fleet-agent`라서 `ops-records`는 포트(`CompanionSortieSource`)만 알고, 구현은 `apps/simi-gcs` 조립 코드가 `fleet-agent`로 만든다(지금 `backend/api/adapters/http_companion_retrieval.py` 자리). 판정 입력 조립(장착 카메라·계획·지형·빠른 재구성)도 조립 코드다(지금 `backend/api/sortie_judgment_inputs.py`).

### 기록 목록

#### REC-01 소티 목록
- 제품·위치: GCS > 검토 > 목록 사이드바, 영역 crate `ops-records`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 최근 소티를 기체 등록부 요약(`records_supported`)과 함께 저장소 봉투(`database`·`disabled`·`unavailable`)로 준다. 화면은 200건을 받아 기간·기체·문제만·검색을 브라우저에서 거른다. `GET /api/v1/sorties`, `frontend/src/review/use_sorties.ts`, `ReviewSidebar.tsx`, `sortie_filters.ts`
- 문제:
  - 목록이 최근 N건 창(최대 200)이고 기간·기체 질의가 없다. 달력에는 점이 찍힌 오래된 날을 골라도 그 비행이 200건 창 밖이면 목록이 비어 "조건에 맞는 비행 없음"으로 보인다 (코드: `backend/api/routers/flight_records.py` `MAX_LIMIT = 200`, `frontend/src/review/sortie_filters.ts` `withinRange`, `use_sorties.ts` `SORTIE_LIMIT = 200`) (원칙: 3 상태는 정직하게)
  - 화면 바닥 문구가 "텔레메트리 90일 보존"이라고 말하지만 GCS는 텔레메트리를 적지 않고 소티 보존은 무기한·조정 불가다 (코드: `frontend/src/i18n/messages_ko.ts` `review.footer_limits`, `backend/platform/storage/retention_policy.py` `RetentionSpec("sorties", None, None, indefinite_allowed=True, adjustable=False)`, 마이그레이션 `290cd0b7ea9c`) (원칙: 3)
  - `disabled`(DSN 없음) 상태와 501 `storage_disabled`는 PostgreSQL 선택 구성 때문에만 있다 (코드: `flight_records.py` `_NO_RECORDS`, `frontend/src/review/review_empty_state.ts`)
- 개선:
  - 서버 질의로 바꾼다. 인자: 기간(`from`·`to`·`tz_offset_minutes`, REC-02와 같은 날짜 경계 함수), 기체(sysid 여럿), 문제만(경보·판정 결과), 글자 검색(기체 이름·임무 키), 정렬, 커서 쪽 넘김. 응답에 `total`을 실어 화면이 "N건 중 M건"을 정직하게 말한다.
  - 저장소 봉투는 `ok`·`unavailable` 둘로 줄인다. SQLite는 늘 있으므로 `disabled`와 501을 없앤다 (구조: 저장소).
  - 바닥 문구는 실제 보존 규칙(무기한, 보관소 남은 용량)을 말한다.
  - 응답 타입과 오류 코드는 생성 클라이언트(`web/packages/api-ops`)에서 받는다 (구조: 기술 스택 API 계약).

#### REC-02 달력 집계
- 제품·위치: GCS > 검토 > 목록 사이드바 기간 달력, 영역 crate `ops-records`
- 사용자: 운용자
- 구분: 유지
- 우선순위: P0
- 현재: 기간 안 날짜별 소티 수와 비행 초를 서버가 센다. 날짜 경계는 화면의 `tz_offset_minutes`로 자른다. `unavailable`이면 빈 배열이라 못 읽은 날을 "비행 없는 날"로 그리지 않는다. `GET /api/v1/sorties/days`, `frontend/src/review/use_sortie_days.ts`, `sortie_day_index.ts`
- 문제: 없음. 다만 날을 눌렀을 때 목록이 그 날을 못 보여 줄 수 있었던 것은 REC-01의 문제다.
- 개선: 그대로. 날짜 경계 계산을 REC-01 기간 질의와 같은 함수로 묶어 두 화면 숫자가 어긋나지 않게 한다. 도우미 도구 `find_sorties`도 이 경로를 계속 쓴다 (코드: `backend/assistant/assistant_tool_registry.py`).

#### REC-03 지도 항적 여러 건
- 제품·위치: GCS > 검토 > 목록 지도, 영역 crate `ops-records`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 최대 50건의 좌표만 솎아 준다. 물어본 id는 모두 자리를 갖고(좌표 없으면 빈 `points`) DB에 없는 id만 `missing`이다. 착륙 점은 disarm으로 끝난 비행에만 있고 나머지는 `last_sample`이다. `GET /api/v1/sorties/tracks`, `frontend/src/review/SortieTracksMap.tsx`, `use_review_listing.ts`
- 문제:
  - 느리다. 7분 소티에서 6.6 s, 실데이터 26분 소티 3건으로 상세까지 약 20 s (이슈 #584). 검토 탭 첫 화면이 15초쯤 멈춘 일도 있다 (이슈 #528).
  - 요청할 때마다 시계열에서 솎는다 (코드: `flight_records.py` `get_tracks`, `backend/flight_records/sortie_map_track.py`).
- 개선:
  - 받기 끝에 지도용 솎은 항적(최대 1,000점)과 arm·disarm·마지막 표본 점, 최고 고도를 `var/sortie-cache.db`에 미리 만들어 둔다. 요청은 읽기만 한다 (구조: 저장소 파일 둘).
  - 의미 규칙은 그대로 시험으로 고정한다. `missing`과 못 읽음을 섞지 않음, NULL 좌표는 건너뜀(0,0 금지), 통신두절 점을 착륙 점으로 찍지 않음, 50건 넘으면 잘라 주지 않고 422 (코드: `docs/core/contracts.md` 다건 항적 줄, 시험: `tests/flight_records/test_flight_records_api.py`).
  - 목표: 50건 지도 항적 1 s 안. 측정은 `tests/flight_records` 합성 대형 소티 생성기를 옮겨 쓴다 (이슈 #588).

#### REC-04 여러 소티 함께 보기
- 제품·위치: GCS > 검토 > 목록 지도·함께 보기 트레이, 영역 crate `ops-records`(화면 기능, 자체 API 없음)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 목록에서 소티를 여러 개 골라 지도와 3D 상세에서 함께 보고, 멀리 떨어진 소티는 고르지 못하게 막는다. 고른 소티는 도우미 맥락(`compared_sorties`)으로도 넘어간다. `frontend/src/review/SortieCompareTray.tsx`, `sortie_compare_reach.ts`, `SortieComparisonLanes.tsx` (이슈 #498, #511, #518)
- 문제: 고른 묶음이 영속하지 않는 화면 저장소에만 있어 새로고침하면 사라진다. 상세 주소는 시각(`?t=`)만 싣는다 (코드: `frontend/src/review/review_filters_store.ts` `comparedSortieIds`, `SortieDetailScreen.tsx` `searchParams.get('t')`)
- 개선: 고른 묶음을 주소 질의(`?with=`)에 실어 새로고침 뒤에도 같은 묶음이 열리게 한다. 고르기 제한 규칙(`sortie_compare_reach.ts`)은 시험째 옮긴다.

#### REC-05 시뮬 소티 구분
- 제품·위치: GCS > 검토 > 목록·상세 배지, 영역 crate `ops-records`
- 사용자: 운용자, 엔지니어
- 구분: 신규
- 우선순위: P1
- 현재: 시뮬 기체의 소티도 실물 소티와 같은 모양으로 섞여 보인다. 소티 요약에 시뮬 여부 칸이 없다 (코드: `backend/flight_records/sortie_summary.py`, 캡처 `docs/assets/user_manual/61_review_download.jpg`의 `SITL-200`)
- 문제:
  - 새 구조에서는 Studio가 시뮬 기체를 GCS에 붙이고, 운용자 훈련·리허설 비행이 GCS 검토에 쌓인다. 실비행 기록과 가르지 못하면 보고·판정 결과를 잘못 읽는다 (구조: 제품 사이의 흐름 "실물처럼 보임(시뮬 표시)") (원칙: 3)
- 개선:
  - 받을 때 그 기체가 시뮬 연결 요청으로 붙은 기체인지(플릿 등록부의 시뮬 표시)를 소티 색인에 `origin: real | sim`으로 적는다. 이후 바뀌지 않는다.
  - 목록 필터와 배지에 쓰고, REC-23 내보내기 파일 머리에도 싣는다.

### 소티 상세와 다시 보기

#### REC-06 소티 상세
- 제품·위치: GCS > 검토 > 소티 상세(`/review/:deviceId/:sortieId`), 영역 crate `ops-records`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 요약(시작·끝 이유, 계획 출처, 도달 수, 경보 수, 보관 상태), 재점검 비행 목록, 사건(기체 묶음 사건 + GCS 사건), 임무 항목 도달, 남은 파일 목록을 준다. 못 읽음은 503, 없음은 404로 가른다. `GET /api/v1/sorties/{device_id}/{sortie_id}`, `frontend/src/review/SortieDetailScreen.tsx`, `use_sortie_detail.ts`, `EventTimeline.tsx`
- 문제:
  - `end_reason`(null = 비행 중, `unobserved` = 끝을 못 봄), `archive_state`, `channel_state` 같은 닫힌 낱말이 문자열이라 화면이 손으로 맞춘다 (코드: `flight_records.py` `_as_json`, `frontend/src/api/sortie_api.ts`).
  - 화면 파일 하나가 1,093줄이고 40개 넘는 모듈을 직접 엮는다 (코드: `frontend/src/review/SortieDetailScreen.tsx`).
- 개선:
  - 닫힌 낱말은 Rust enum → OpenAPI → 생성 TS 타입으로 낸다. 낱말 뜻(null·`unobserved` 구분, 404·503 구분)은 그대로 시험으로 고정한다 (구조: 기술 스택).
  - 상세 응답에 REC-05 `origin`, REC-24 보관본 상태(파일 있음·일부 없음)를 더한다.
  - 상세 화면은 장면(3D·지도)·검사 패널·다시 보기 막대 셋으로 나눠 새로 짠다. 기존 순수 함수(`sortie_metrics.ts`, `sortie_timeline.ts`, `flown_mission_plan.ts` 등)는 시험째 옮긴다.
  - 상세 머리에 삭제(REC-22)와 내보내기(REC-23)를 글자 있는 버튼으로 둔다 (이슈 #605).

#### REC-07 비행한 계획
- 제품·위치: GCS > 검토 > 소티 상세 > 임무 카드, 영역 crate `ops-records`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 그 소티가 실었던 임무 업로드(임무 키, 펌웨어, 항목 수, sha256, 올린 시각, 문서)를 따로 준다. 문서가 null이면 그때 문서를 남기지 않은 옛 행이지 계획 없이 난 것이 아니다. `GET /api/v1/sorties/{device_id}/{sortie_id}/plan`, `frontend/src/review/SortieMissionCard.tsx`, `frontend/src/api/sortie_plan_api.ts`
- 문제: 비행한 계획이 임무 보관함의 어느 revision인지 화면에서 따라갈 길이 없다. 계보 기록은 업로드의 부모 revision을 이미 갖고 있지만 쓰는 화면이 없다 (코드: `docs/core/contracts.md` 데이터 계보 줄, 화면에 `/lineage` 호출 없음)
- 개선:
  - 응답에 업로드 계보 ID와 부모 revision ID를 싣고, 임무 카드에 "보관함에서 열기" 고리를 둔다(REC-26 사용).
  - null 문서의 뜻은 그대로 둔다.

#### REC-08 항적 시계열
- 제품·위치: GCS > 검토 > 소티 상세 > 다시 보기·지표 줄, 영역 crate `ops-records`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 위치·고도·속도·배터리·GPS·패킷 손실·arm·모드·자세를 최대 2만 점까지 솎아 주고, 솎은 비율(`total`, `stride`)을 함께 준다. 패킷 손실 null은 못 잼이지 0%가 아니다. `GET /api/v1/sorties/{device_id}/{sortie_id}/track`, `frontend/src/review/MetricLanes.tsx`, `use_track_replay.ts`
- 문제:
  - 7분 소티에서 3.6 s (이슈 #584).
  - 채널 시계열 사본이 PostgreSQL `sortie_*` 표에 있고 31분 소티당 약 42 MB이며 pg_dump 백업에 들어간다 (코드: `docs/research/findings.md` 저장소 절, 이슈 #594).
- 개선:
  - 채널 사본을 `var/sortie-cache.db`로 옮긴다. 백업에서 빼고 지우면 아카이브 파일에서 다시 만든다(REC-24) (구조: 저장소).
  - 해석은 `spawn_blocking`·rayon에서 돌리고 쓰기는 캐시 파일 전용 writer 하나로 한다. 본 DB writer를 막지 않는다 (구조: 실시간 코어 부수 효과 분리).
  - `stride` 공개와 null 의미는 그대로다. 같은 소티의 응답을 Python 출력 fixture와 비교한다 (시험: `tests/flight_records/test_sortie_track_equivalence.py`).

#### REC-09 소티 지형 여유
- 제품·위치: GCS > 검토 > 소티 상세 > 지형 단면 띠·3D 지형, 영역 crate `ops-records`(지형 샘플러는 `ops-mission`, 조립은 `apps/simi-gcs`)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 항적 아래 지면 높이·여유 단면과 항적 주변 3D 표면 격자를 준다. 소티를 못 읽으면 HTTP 오류, 소티는 멀쩡한데 지형이 없으면 200에 `state`(`ok`·`track_no_position`·`arm_elevation_unknown`·`terrain_no_coverage`·`terrain_unreadable`)다. arm 지점 표고를 모르면 전체를 실패로 둔다. 덮다 만 타일도 받고 못 덮은 구간을 `uncovered_spans`로 알린다. `GET .../terrain/profile`, `GET .../terrain/grid`, `frontend/src/review/SortieTerrainPanel.tsx`, `TerrainProfileStrip.tsx`, `terrain_state.ts`
- 문제:
  - `/terrain/profile` 3.9 s (이슈 #584).
  - 지형 원천이 계획용 타일 카탈로그뿐이다. Studio에서 만든 월드의 지형을 쓸 수 없다 (구조: 영역과 소유 데이터 "WorldPackage를 현장 GCS도 들여와 지형으로 쓸 수 있다").
- 개선:
  - 두 연산을 한 기능으로 묶어 같은 항적 읽기·같은 커버리지 선택을 공유한다. 항적 bbox별 결과를 `sortie-cache.db`에 둔다.
  - 지형 원천에 들여온 `WorldPackage` 지형 래스터를 더한다. 응답 `dataset_id`가 어느 원천인지 말한다.
  - 안전 판정 규칙(arm 표고 모르면 전체 실패, nodata는 null로 두고 이어 메우지 않음, 0으로 때우지 않음)을 Python fixture 비교와 함께 고정한다 (코드: `docs/core/contracts.md` 지형 경로 실패 줄, 시험: `tests/flight_records/test_sortie_terrain_api.py`).

#### REC-10 비효율 구간
- 제품·위치: GCS > 검토 > 소티 상세 > 다시 보기 눈금, 도우미 도구, 영역 crate `ops-records`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P1
- 현재: 항적과 계획에서 공중 정지·되짚음·계획선 이탈·고도 오르내림 구간을 순수 함수로 계산한다. DB에 쓰지 않는다. 지금은 도우미 도구 `analyze_sortie_efficiency`와 비행 보고 도구만 부른다. `GET /api/v1/sorties/{device_id}/{sortie_id}/efficiency`, `backend/flight_records/sortie_efficiency_analysis.py`, `backend/assistant/flight_report_tool.py`
- 문제:
  - 화면에서 부르지 않는다. 도우미를 연결하지 않은 현장에서는 이 결과를 볼 수 없다 (코드: `frontend/src/`에 `/efficiency` 호출 없음) (원칙: 5 현장에서 혼자 끝남)
  - 문턱이 실비행으로 맞춘 값이 아니다 (코드: `docs/core/contracts.md` 비효율 구간 줄).
- 개선:
  - 다시 보기 막대에 구간을 눈금으로 그리고 "구간은 사실, 이유는 추정"을 같은 자리에 적는다.
  - 문턱 상수는 그대로 옮기고 Python fixture로 같은 구간이 나오는지 본다. 실비행 보정은 P2로 남긴다.

#### REC-11 소티 파일 내려받기와 재생
- 제품·위치: GCS > 검토 > 소티 상세 > 사진·영상 보기, 파일 목록, 영역 crate `ops-records`
- 사용자: 운용자
- 구분: 유지
- 우선순위: P0
- 현재: 색인된 파일을 내려받는다. `<video src>`는 Bearer를 못 붙이므로 파일 하나에 묶인 1시간짜리 읽기 티켓 URL을 받아 범위 요청으로 튼다. 조각난 MP4는 구간 색인을 끼워 보내 바로 재생되게 하고, 끊긴 범위 요청은 읽기를 멈춘다. `GET .../files/{path}`, `POST .../files/{path}/ticket`, `GET /api/v1/sortie-files/{ticket}`, `frontend/src/review/SortieMediaViewer.tsx`, `SortieVideoPlayer.tsx`, `SortiePhotoGrid.tsx`
- 문제: 없음. 과거 결함은 고쳐졌고 새 판에서 다시 나지 않게 지켜야 한다. 끊긴 범위 요청이 파일 끝까지 읽힘 (이슈 #577), 긴 녹화가 검은 화면 (이슈 #619), 사진을 볼 공간 없음 (이슈 #540).
- 개선:
  - 그대로. 티켓은 (소티, 색인된 경로) 하나에만 묶고 원문 대신 sha256만 저장한다 (코드: `backend/flight_records/sortie_file_tickets.py`).
  - 같은 출처 쿠키가 있으니 티켓을 없애고 쿠키 인증으로 바꾸는 안은 쓰지 않는다. 주소 하나가 파일 하나에만 열리는 지금 성질이 더 좁다.
  - 범위 응답과 구간 색인 끼우기는 Rust 스트리밍으로 옮기고 위 두 이슈를 시험으로 고정한다 (시험: `tests/flight_records/test_fragmented_mp4_segment_index.py`).

#### REC-12 3D 다시 보기 화면
- 제품·위치: GCS > 검토 > 소티 상세 장면, 영역 crate `ops-records`(화면 기능, `web/packages/scene3d` 사용)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 항적·계획 경로·지형·사진 위치를 3D 장면에 그리고 재생 시계로 기체 자세·지표·사건 눈금·사진 눈금·녹화 영상을 맞춰 움직인다. 함께 고른 소티도 같은 장면에 그린다. `frontend/src/review/SortieTrack3D.tsx`, `SortieReplayDock.tsx`, `replay_clock.ts`, `sortie_video_sync.ts`
- 문제:
  - 큰 소티에서 사진 격자·사건 목록·눈금을 수천 개 한꺼번에 그렸다 (이슈 #589). 함께 보는 3D가 멎고 끊겼다 (이슈 #585). 사진 5,000장에서 요청 폭포 (이슈 #595).
  - 시각 기준이 FC 첫 epoch로 고정되면 영상·탐지 시각이 어긋난다 (이슈 #372 ISS-189). 판정 응답이 `time_basis`를 말하지만 검토 화면은 쓰지 않고 도우미 사실 표시만 쓴다 (코드: `docs/core/contracts.md` 소티 전체 줄 `time_basis`, `frontend/src/assistant/assistant_fact_display.ts`, `frontend/src/review/`에 사용 없음).
- 개선:
  - 새 화면은 처음부터 가상 목록·캔버스 눈금·단일 요청 묶음으로 짠다. 합성 5,000장 소티로 첫 그림 시간을 잰다 (이슈 #588 도구).
  - `time_basis`가 `first_epoch`이면 다시 보기 막대에 "시각 추정"을 표시한다 (원칙: 3).

### 촬영 판정

#### REC-13 소티 촬영 판정
- 제품·위치: GCS > 검토 > 소티 상세 > 촬영 점검 탭, 영역 crate `ops-records`(입력 조립은 `apps/simi-gcs`)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 장착 카메라(등록부 → 부품 카메라 사양), 계획, 지형, 빠른 3D 재구성을 모아 재촬영·주의·판정 불가 구역, 재촬영 비용, 이어 날기, 재점검 비행 메움, 사진 문제를 낸다. 작업 프로세스에서 계산하고 8 s 안에 못 끝나면 계산 중으로 답하며, 화면이 다시 묻는다. `GET .../capture-check`, `backend/api/routers/sortie_capture_check.py`, `backend/flight_records/sortie_capture_check_analysis.py`, `sortie_judgment_jobs.py`, `frontend/src/review/SortieCaptureCheckTab.tsx`, `CaptureCheckOverview.tsx`
- 문제:
  - 결과를 메모리에 16건만 들고 재기동하면 처음부터 다시 계산한다. 첫 계산이 느리다 (코드: `sortie_judgment_jobs.py` `JUDGMENT_CACHE_SIZE = 16`) (이슈 #587, #390)
  - GCS가 강제 종료되면 판정 작업 프로세스가 고아로 남아 파일을 잡는다 (이슈 #537). 앱 기동마다 작업 프로세스 2개가 뜬다 (이슈 #764).
  - 처음 열 때 영상 표본을 기다리다 503 (이슈 #526). 화면은 계산 중이면 주기적으로 다시 묻는다 (코드: `frontend/src/review/use_sortie_group_capture_check.ts` `refetchInterval`).
  - 판정 golden 해시는 언어 간에 맞을 수 없다 (코드: `docs/research/findings.md` 판정 golden 줄).
- 개선:
  - 계산은 프로세스 풀 대신 rayon 풀 + 판정 전용 세마포어로 한다. 같은 프로세스라 고아가 생기지 않는다 (구조: 기술 스택 수치).
  - 결과를 입력 지문(소티 매니페스트 세대, 장착 카메라 사양 버전, 계획 sha256, 지형 dataset, 재구성 지문, 판정 코드 판)을 키로 `sortie-cache.db`에 둔다. 재기동 뒤에도 바로 답하고, 입력이 바뀌면 키가 바뀌어 저절로 다시 계산한다.
  - 받기 끝(REC-19)에 판정을 미리 돌린다(지금 `prefetch_judgment`). 계산 중 응답은 유지하고, 끝나면 ops 이벤트 스트림의 생성 타입 메시지(`sortie_judgment_ready`)로 알려 화면이 폴링하지 않는다.
  - 응답 모양과 닫힌 낱말(`pass`·`warn`·`cannot_judge`·`reshoot`, 머리 `incomplete`)은 그대로다. 계산 칸을 입력으로 받지 않는 규칙도 그대로다 (코드: `backend/contracts/sortie_capture_check.py`, `sortie_capture_vocabulary.py`).
  - 동등성은 Python으로 판정 섹션 값을 JSON fixture로 떠 두고 허용오차로 비교한다 (구조: 동등성 확인 Python fixture, 시험: `tests/flight_records/test_sortie_judgment_golden.py`).

#### REC-14 여러 소티 함께 판정
- 제품·위치: GCS > 검토 > 함께 보기 판정 카드, 소티 상세 촬영 점검, 영역 crate `ops-records`
- 사용자: 운용자
- 구분: 유지
- 우선순위: P0
- 현재: 2~12개 소티를 한 묶음으로 판정해 편대 이음매를 없앤다. 묶을 수 없으면 이유 코드(`GroupRefused`)로 거절한다. `GET /api/v1/sortie-groups/capture-check`, `backend/api/sortie_group_judgment_inputs.py`, `frontend/src/review/SortieGroupJudgmentCard.tsx` (이슈 #499, #521)
- 문제: 거절 이유 코드를 화면이 문자열로 갈라 읽는다 (코드: `frontend/src/api/sortie_group_capture_check_api.ts` `groupRefusalOf`). 함께 판정이 거절되면 단독 판정을 N번 돌려 느렸다 (이슈 #587).
- 개선: REC-13과 같은 엔진·캐시를 쓴다. 거절 이유는 닫힌 enum으로 OpenAPI에 낸다. 묶음 키는 정렬한 소티 지문 목록이다.

#### REC-15 재점검 임무 만들기
- 제품·위치: GCS > 검토 > 촬영 점검 > 재점검 임무 버튼 → GCS > 계획 보관함, 영역 crate `ops-records`(저장은 `ops-mission` 보관함 API, 자체 API 없음)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 촬영 점검의 "재점검 임무" 버튼은 도우미 패널에 질문을 보내고, 도우미가 승인 카드를 내야 보관함에 임무가 생긴다. 판정이 이미 재촬영 구역 다각형과 기체 수별 계획(`plan-N`)을 갖고 있고, 임무 문서를 만드는 순수 함수도 화면에 있다. `frontend/src/review/CaptureCheckDetailSections.tsx` `DraftRequest`, `frontend/src/assistant/reinspection_mission_document.ts`, `AssistantReinspectionCard.tsx`
- 문제:
  - 도우미(외부 Claude·Codex 연결)가 없으면 재점검 임무를 만들 수 없다. 오프라인 현장 단독 운용이 기본이다 (코드: `DraftRequest`의 `onClick={() => useAssistantPanel.getState().ask(ask)}`) (원칙: 5, 4)
- 개선:
  - 버튼이 판정 응답의 재촬영 구역·기체 수 계획으로 임무 문서를 바로 만들어 보관함에 저장하고 계획 화면으로 연다. 도우미는 같은 함수를 부르는 다른 입구로 남는다.
  - 임무 문서 생성 규칙(재촬영 구역만, 이미 메운 구역 제외, 주의·판정 불가 제외)은 지금 순수 함수와 시험을 그대로 옮긴다 (코드: `frontend/src/review/capture_check_reading.ts` `reinspectionDraft`).
  - 만든 임무의 계보 부모에 원본 소티를 적어 재점검 비행이 원본에 붙게 한다(지금 `reinspection_mission_key.py` 규칙 유지).

#### REC-28 사진별 촬영 기록과 신뢰도
- 제품·위치: GCS > 검토 > 소티 상세(촬영 기록), 소티 아카이브. 영역 crate `ops-records`(형식은 `record-api`)
- 사용자: 운용자
- 구분: 신규
- 우선순위: P0
- 현재: 사진의 위치와 자세는 동반 컴퓨터 촬영 기록과 EXIF에 흩어져 있다. 사진마다 값의 출처와 오차를 적은 기록이 없다.
- 문제: 재구성과 품질 분석은 사진마다 위치, 자세, 시각, 보정이 얼마나 믿을 만한지 알아야 한다. RTK float나 시계 어긋남이 섞인 사진을 같은 무게로 쓰면 월드가 틀어진다.
- 개선:
  - 사진마다 위치(타원체고, fix 종류, 오차), 자세(기체와 짐벌), 시각(원천과 오차), 카메라와 보정, 노출, 속도와 어림 흐림, 촬영 프로필, 계획 점을 남긴다.
  - 시각 원천 우선순위는 GNSS PPS, 동반 컴퓨터 NTP, GCS 시계 기준, EXIF 시계다. 각 값에 신뢰도를 붙인다. 신뢰도 표는 데이터 파일이다.
  - 소티 아카이브(REC-23)에 `captures.jsonl`과 보정 파일로 실린다. 현장 품질 분석(REC-29)과 Studio 재구성(STU-24)이 그대로 쓴다.

#### REC-29 현장 착륙 뒤 품질 분석
- 제품·위치: GCS > 검토 > 소티 상세(품질 지도), 계획 > 재촬영 요청. 영역 crate `ops-records`(계산은 `capture-quality`)
- 사용자: 운용자
- 구분: 신규
- 우선순위: P0
- 현재: 없음. 촬영 판정(REC-13)은 측량 기준 겹침만 본다.
- 문제: 재구성에 모자란 자리를 사무실에서 알게 되면 현장에 다시 가야 한다.
- 개선:
  - 착륙 뒤 자동 받기(REC-19)가 끝나면 같은 현장 GCS가 소티를 분석한다(사용자 결정 2026-12-09). 배터리를 바꾸는 동안 재촬영 요청이 승인 대기에 서고, 빈 곳은 같은 방문 안에 다시 찍는다.
  - 단계는 셋이다. 기하(촬영 기록만으로 발자국 투영, 늘 먼저 나온다), Preview SfM(COLMAP 4.x 희소 정합), 예측기(OpenFlyScan Pi3X, GPU 기계에서만). 시간 예산(기본 소티당 10분, 설정 가능)을 넘으면 앞 단계 결과로 계획하고 그 사실을 적는다.
  - 기준 기계는 현장 팀의 RTX 4060 8 GB, RAM 32 GB 노트북이다. GPU 없는 기계도 기하와 CPU SfM으로 같은 형식의 요청을 낸다.
  - 요청은 재촬영 요청과 승인(MIS-48)으로 간다. 분석 코드는 Studio 사무실 분석(STU-59)과 같은 구현이다.
  - 다른 기체가 시동 중이면 자동 실행을 미룬다. 운용자가 직접 시작하면 낮은 우선순위로 돌고 감사에 남는다.
- 안전: 부록 B `FieldAnalysis`

### 기체에서 기록 받기

#### REC-16 기체 소티 목록과 받기 상태
- 제품·위치: GCS > 검토 > 다운로드 창 > 기체 칸, 영역 crate `ops-records`(전송 포트 구현은 `apps/simi-gcs` + `fleet-agent`)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 컴패니언의 서명된 소티 목록, GCS 받기 작업, 보관 색인을 합쳐 소티마다 `download_state`(기체에만·받는 중·멈춤·실패·일부·받음·새 세대 있음·해제됨)와 기체 저장소 용량, 지난 착륙 소티를 못 받은 이유(`landing_retrieval`)를 준다. 기체에 닿지 않아도 마지막 목록과 작업 기록으로 답한다. `GET /api/v1/vehicles/{vehicle_id}/companion-sorties`, `backend/flight_records/companion_sortie_listing.py`, `frontend/src/review/SortieDownloadVehiclePane.tsx`, `SortieDownloadRow.tsx`
- 문제:
  - 사진이 많은 소티는 목록이 서명 응답 상한 256 KiB를 넘어 위조 응답으로 오판됐다 (이슈 #558). 닿지 않음과 읽지 못함이 화면에서 같은 문구였다 (이슈 #562).
  - 화면이 창을 열면 기체 목록을 주기적으로 다시 묻는다 (코드: `frontend/src/review/use_sortie_downloads.ts` `refetchInterval`).
  - 소티 목록·전송은 드론 wire 계약(sortie 계약 2판)이다 (시험: `tests/flight_records/test_sortie_contract_vectors.py`).
- 개선:
  - 오류 칸은 닫힌 enum(`unreachable`, `response_forged`, `schema_unsupported`, `listing_invalid` 등)으로 낸다. 화면은 닿지 않음과 읽지 못함을 나눠 이유 한 줄을 보인다.
  - 목록 응답 상한은 소티 목록만 16 MiB, 읽기 전에 막고 서명을 먼저 검사하는 순서는 그대로다 (구조: 드론 wire 계약 "응답 서명은 파싱 전에 검사").
  - `contract-vectors.json`의 sortie 절을 `simi-wire` golden test에 넣는다.

#### REC-17 받기 시작
- 제품·위치: GCS > 검토 > 다운로드 창 > 소티 줄 받기 버튼, 영역 crate `ops-records`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 소티 전체 또는 고른 파일만 받기를 건다. 기체가 시동 상태이거나 시동 상태를 모르면 기체 목록도 묻지 않고 409로 거절한다. GCS 보관소가 모자라면 409 `gcs_storage_insufficient`. 관리자만 할 수 있다. `POST /api/v1/vehicles/{vehicle_id}/companion-sorties/{sortie_id}/retrieve`, `backend/flight_records/companion_retrieval.py` `arm_block`
- 문제:
  - 운용자 역할은 자기 기체의 사진·영상을 받을 수 없다. 받기는 GCS 쪽 사본을 만드는 일이라 파괴적이지 않은데 관리자 전용이다 (코드: `backend/api/routers/companion_retrieval.py` `dependencies=[admin]`) (원칙: 5)
  - 받기 쪽 시동 판정은 공통 규칙과 다르다. 마지막 disarm을 120 s 믿고, 링크가 끊긴 것이 확정된 기체는 막지 않는다 (코드: `companion_retrieval.py` `ARM_STATE_TRUST_S = 120.0`, `arm_block`의 `link_down`).
- 개선:
  - 받기·멈춤·이어 받기·취소는 운용자도 할 수 있게 한다. 기체 원본 해제(REC-20)와 소티 삭제(REC-22)는 관리자 전용을 유지한다.
  - 시동 판정은 `ops-api::ArmedGuard` 하나를 부른다. 지금의 120 s 신뢰와 `link_down` 예외는 ArmedGuard에 이름 붙은 "지상 회수" 정책으로 옮기고 표 시험으로 고정한다. 공통 규칙보다 느슨한 이 두 예외를 남길지 없앨지는 단계 5 부록 B 전수 시험 때 정한다. 정하기 전에는 지금 동작을 바꾸지 않는다 (구조: 부록 B).
  - 응답은 202와 작업 하나다. 같은 소티에 이미 받는 중이면 409 `retrieval_in_progress`(멱등)다.
- 안전: B(비행 로그 회수)

#### REC-18 받기 작업 관리와 보관소 용량
- 제품·위치: GCS > 검토 > 다운로드 창 진행 표시·바닥 용량, 영역 crate `ops-records`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 받기 작업 목록과 진행률(받은 바이트, 전체, 속도), 멈춤(받는 중이면 다음 청크 경계에서), 이어 받기, 취소, GCS 보관소 남은 용량을 준다. 작업은 `retrieval-jobs/` JSON 파일 저널에 남는다. `GET /api/v1/companion-retrieval/jobs`, `GET /api/v1/companion-retrieval/storage`, `POST .../jobs/{operation_id}/pause`, `POST /api/v1/vehicles/{vehicle_id}/companion-retrieval/jobs/{operation_id}/resume`, `POST .../jobs/{operation_id}/cancel`, `frontend/src/review/use_sortie_downloads.ts`
- 문제:
  - 받기가 끝나도 검토 목록이 새로고침 전까지 갱신되지 않았다 (이슈 #561). 화면은 작업을 폴링한다 (코드: `use_sortie_downloads.ts` `JOBS_BUSY_MS`).
  - 작업 저널에 보존 한도가 없다. 다른 저널(설정 Push, OTA)에는 있다 (코드: `backend/app.py` `OperationJournal(... "retrieval-jobs")`에 `retention` 없음).
  - 작업 상태는 파일 저널, 받은 것의 색인은 DB라 두 곳이 따로 쓰인다 (코드: `companion_retrieval.py` `_journal`, `adapters/postgres_archived_sortie_index.py`).
  - 작업 목록에 쪽 넘김이 없다 (코드: `companion_retrieval.py` `jobs()` 전체 반환).
- 개선:
  - 작업 상태와 보관 색인을 `gcs.db`의 표 둘로 두고 `verified` 전이와 색인 행 쓰기를 한 트랜잭션으로 한다. 재기동 뒤 `interrupted`(사유 `gcs_restarted`)로 되살리는 규칙은 그대로다.
  - 진행률과 상태 전이는 ops 이벤트 스트림 메시지(`retrieval_progress`, `retrieval_state`)로 민다. `verified`가 오면 화면이 목록·달력 질의를 무효화한다.
  - 끝난 작업(`verified`·`cancelled`·`superseded`)은 기간·건수 한도로 정리하고 목록은 기체·상태로 걸러 쪽을 넘긴다.
  - 이어 받기는 부분 파일 경로·범위·크기·sha256 검증 뒤 원자적으로 게시하는 지금 규칙을 그대로 둔다 (코드: `docs/core/contracts.md` 소티 회수 줄).
- 안전: B(비행 로그 회수, 받는 중 시동되면 청크 경계에서 `paused_armed`)

#### REC-19 착륙 뒤 자동 받기
- 제품·위치: GCS > 검토 > 다운로드 창 착륙 상태 줄, 영역 crate `ops-records`(자체 API 없음, 기체 actor의 arm→disarm 변화를 `broadcast`로 받음)
- 사용자: 운용자
- 구분: 유지
- 우선순위: P0
- 현재: arm에서 disarm으로 바뀐 기체의 새 소티에서 판정에 필요한 작은 파일만 먼저 받는다. 사진 원본·영상은 사람이 고른다. arm·링크 끊김·재기동으로 멈춘 받기는 다음 착륙에서 잇고, 운용자가 걸거나 멈춘 소티는 건드리지 않는다. 받지 못한 이유를 `landing_retrieval`로 말한다. `backend/flight_records/after_landing_retrieval.py`
- 문제: 받는 사이 기체가 기록에 덧붙이면 실패 알림이 떴다 (이슈 #501). 지금은 `sortie_changed`로 대체됨 처리.
- 개선: 그대로. 착륙 신호는 기체 actor의 부수 효과 구독으로 받아 reduce를 막지 않는다 (구조: 실시간 코어). #501 처리와 "운용자 작업 불간섭" 규칙을 시험으로 고정한다 (시험: `tests/flight_records/test_after_landing_retrieval.py`).
- 안전: B(비행 로그 회수)

#### REC-20 기체 원본 해제
- 제품·위치: GCS > 검토 > 다운로드 창 > 받은 소티의 원본 해제 확인 창, 영역 crate `ops-records`
- 사용자: 관리자
- 구분: 유지
- 우선순위: P0
- 현재: 다 받은 소티의 기체 쪽 원본을 지우라고 요청한다. 로컬 파일과 지금 원격 매니페스트를 다시 검증하고, 새 세대가 있으면 거절(`release_refused_newer_generation`), 응답을 잃으면 `release_unknown`으로 두고 완료로 표시하지 않는다. 행위자를 남긴다. `POST /api/v1/vehicles/{vehicle_id}/companion-retrieval/jobs/{operation_id}/release`, `frontend/src/review/SortieReleaseDialog.tsx`
- 문제: 없음
- 개선: 그대로. 되돌릴 수 없는 일이라 확인 창에 지울 파일 수·크기와 GCS 보관본 검증 결과를 함께 보인다. 감사는 PLT 감사 표에 남긴다(REC-27).

#### REC-21 FC 로그 받기 양보
- 제품·위치: GCS > 운용 > 경보의 "받기 멈추기" 행동, 영역 crate `ops-records`
- 사용자: 운용자
- 구분: 유지
- 우선순위: P0
- 현재: 컴패니언이 FC 로그를 받는 중이면 멈추라고 요청한다. 제때 답이 없으면 `answered: false`, 실제로 받고 있었는지는 `was_pulling`이다. `POST /api/v1/vehicles/{vehicle_id}/companion-retrieval/flight-log/yield`, `backend/api/routers/companion_log_pull_yield.py`
- 문제: 없음
- 개선: 그대로. ArduPilot arm 직전에 같은 양보를 최대 2 s 기다리는 명령 쪽 규칙과 같은 포트를 쓴다. 이 경로는 명령 안전 판정을 대신하지 않는다.
- 안전: A23

### 기록 정리와 이동

#### REC-22 소티 삭제
- 제품·위치: GCS > 검토 > 목록 줄 더보기·함께 고른 소티·소티 상세 머리, 영역 crate `ops-records`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 이유(1~500자)를 받아 보관 파일·색인·파생 사본을 지우고 지운 파일 수·바이트를 돌려준다. 받는 중이면 409 `sortie_retrieval_running`, 보관소에 못 쓰면 503. `DELETE /api/v1/sorties/{device_id}/{sortie_id}`, `frontend/src/review/use_delete_sortie.ts`
- 문제: 삭제 입구가 지도 카드의 글자 없는 작은 아이콘뿐이라 운용자가 못 찾았다. 여러 개를 한 번에 지울 수 없다 (이슈 #605)
- 개선:
  - 목록 줄 더보기, 함께 고른 소티 일괄 삭제, 상세 머리에 글자 있는 삭제를 둔다. 일괄 삭제도 이유 하나를 받고 소티마다 결과를 따로 보인다.
  - 이유 필수와 감사 기록은 그대로다. 색인 행 삭제는 DB 트랜잭션, 파일 삭제는 그 뒤에 하고 실패한 파일은 REC-24 점검에 "고아 파일"로 잡힌다.

#### REC-23 소티 아카이브 내보내기·들여오기
- 제품·위치: GCS > 검토 > 소티 상세·함께 고른 소티 > 내보내기, GCS > 검토 > 들여오기, Studio > Validation > 비행 기록 들여오기, 영역 crate `ops-records`(형식은 `ops-api`의 비행 기록 형식으로 공개)
- 사용자: 운용자, 엔지니어
- 구분: 신규
- 우선순위: P1
- 현재: 없음. 소티 아카이브를 다른 PC로 옮길 길이 없고, 백업 번들에도 원본 아카이브가 빠져 다른 PC로 복원하면 경로만 남은 행이 생긴다 (코드: `docs/research/findings.md` 저장소 절) (구조: 열린 질문 "소티 아카이브를 백업 번들에 넣을지")
- 문제:
  - 새 구조는 GCS의 비행 기록을 파일로 Studio Validation에 넘긴다. USB 같은 오프라인 이동도 전제다 (구조: 프로세스와 배포 "GCS → Studio로 비행 기록(소티 아카이브)").
- 개선:
  - 내보내기: 소티 하나 또는 여럿을 한 파일(zip)로 묶는다. 안에는 기체가 만든 묶음 그대로(`sortie.json`, `events.jsonl`, `channels/*.jsonl`, 사진·영상 중 고른 것), GCS 사건, 비행한 계획 문서, 장착 카메라 사양 사본, `origin`(REC-05), 파일별 sha256 목록을 넣는다. 형식 판 번호를 머리에 둔다.
  - 들여오기: sha256을 모두 맞춘 뒤 보관소에 게시하고 색인을 쓴다. 같은 `device_id/sortie_id`·같은 세대면 아무 일도 하지 않는다(멱등). 다른 세대면 새 세대로 둔다.
  - Studio Validation은 같은 형식을 읽기만 한다 (구조: 영역 사이의 공개 인터페이스 "검증은 비행 기록 형식을 쓴다").

#### REC-24 보관본 점검과 파생 캐시 다시 만들기
- 제품·위치: GCS > 설정 > 저장 상태(보관본 점검), 검토 상세의 보관본 상태 배지, 영역 crate `ops-records`
- 사용자: 관리자
- 구분: 신규
- 우선순위: P0
- 현재: 시계열 사본을 못 만들면 그 소티는 파일에서 읽는다(결과 같음). 색인 행은 있는데 파일이 없거나, 파일은 있는데 색인이 없는 경우를 찾는 기능은 화면에 없다. 아카이브 점검 도구는 개발용 스크립트뿐이다 (코드: `docs/core/contracts.md` 받기 `verified` 줄, `dev/scripts/report_sortie_archive.py`)
- 문제:
  - 새 구조에서 `sortie-cache.db`는 지워도 되는 파생 파일이고 이관도 하지 않는다. 다시 만드는 경로가 제품 기능이어야 한다 (구조: 저장소 "지우면 아카이브 파일에서 다시 만든다", "소티 캐시는 이관하지 않는다").
  - 복원 뒤 경로만 남은 행이 정상 소티처럼 보이면 안 된다 (원칙: 3).
- 개선:
  - 기동 때와 관리자 요청 때 색인과 보관 파일을 맞춰 본다. 결과는 소티마다 `ok`·`files_missing`·`hash_mismatch`, 그리고 색인 없는 고아 파일 목록이다. 상세·목록이 이 상태를 배지로 보인다.
  - 캐시가 없거나 판이 다르면 백그라운드에서 다시 만든다(채널 사본, 지도 항적, 판정 결과). 진행률은 이벤트 스트림으로 민다. 다시 만드는 동안 해당 소티는 파일에서 읽어 답한다.

### GCS 사건·계보·감사

#### REC-25 GCS 사건 기록
- 제품·위치: GCS > 검토 > 기체별 사건 기록(컴패니언 없는 기체 포함), 소티 상세 사건 줄의 원천, 영역 crate `ops-records`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P1
- 현재: GCS가 적는 명령·경보 올림/내림·펜스 침범/해제·AI 작업 사건을 기체·기간·종류로 최신순 조회한다. `limit`이 차면 `next_until`로 다음 쪽을 준다. 화면과 도우미 어느 쪽도 이 경로를 부르지 않는다. 소티 상세는 같은 표를 따로 읽어 섞는다. `GET /api/v1/flight-events`, `backend/flight_records/flight_event_recorder.py`
- 문제:
  - 컴패니언이 없는 기체는 "비행 기록을 남기지 않습니다"로 끝나서 그 기체에 보낸 명령·경보 이력을 볼 화면이 없다. 기록은 이미 GCS에 있다 (캡처: `docs/assets/user_manual/61_review_download.jpg`) (코드: `frontend/src/`에 `/flight-events` 호출 없음) (원칙: 1)
  - 사건 기록 실패는 삼키고 로그만 남긴다 (코드: `flight_event_recorder.py` "사건 기록에 실패했다").
- 개선:
  - 검토 화면에 기체별 사건 기록 보기를 둔다. 기간·종류 필터, 쪽 넘김은 지금 모양 그대로다.
  - 기록기는 기체 actor의 `broadcast` 구독자다. 밀려서 버린 사건 수를 세고 그 수를 사건 기록 화면 머리에 보인다 (구조: 실시간 코어 "기록기가 밀리면 버린 수를 센다") (원칙: 3).
  - 명령 사건의 계보 행은 사건 행과 같은 트랜잭션이라는 규칙을 유지한다.

#### REC-26 데이터 계보
- 제품·위치: GCS > 검토 > 소티 상세 임무 카드, GCS > 계획 보관함 revision 이력, 영역 crate `ops-records`(표는 `simi-store` 공용)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P2
- 현재: 계보 ID 하나로 기록, 조상(가까운 순, 깊이 16), 자식(한 단계)을 준다. 임무 revision·업로드·명령 사건·모델 릴리스가 원래 기록과 같은 트랜잭션에 계보 행을 남긴다. 화면은 AI 모델 상세에서 ID 글자만 보인다. `GET /api/v1/lineage/{lineage_id}`, `backend/platform/storage/data_lineage_reader.py`, `frontend/src/ai/AiModelDetailScreen.tsx`
- 문제:
  - 조회 경로를 쓰는 화면이 없다 (코드: `frontend/src/`에 `/lineage` 호출 없음).
  - 조상·자식 질의가 PostgreSQL `uuid[]`, `unnest`, `@>`에 묶여 있다 (코드: `data_lineage_reader.py`).
- 개선:
  - `parent_ids` 배열을 조인 표 `lineage_parents(child, parent)`로 바꾸고 조상은 재귀 CTE로 읽는다 (구조: 저장소 "uuid 배열은 조인 표로").
  - REC-07 임무 카드와 REC-15 재점검 임무가 이 경로로 "어느 revision을 실었나", "어느 소티의 재점검인가"를 보인다.
  - 받아 둔 기체 소티는 계보를 남기지 않는다는 지금 규칙, 행위자를 지어내지 않는 규칙, 없는 부모는 건너뛰는 규칙은 그대로다.

#### REC-27 작업 감사 기록 (별도 저널)
- 제품·위치: 없음(PLT 감사 조회로 합침), 영역 crate `accounts`의 공용 감사
- 사용자: 관리자
- 구분: 폐기
- 우선순위: P0
- 현재: 설정·등록·역할·시뮬·회수·소티 삭제 같은 쓰기 요청의 행위자·메서드·경로·HTTP 결과를 `operation-audit/` JSON 파일에 남긴다. 먼저 `result_unknown`으로 쓰고 응답 뒤 `accepted`·`rejected`로 고친다. 저널에 못 쓰면 그 쓰기를 503으로 막는다. 비행 명령은 이 기록에 묶지 않는다. `GET /api/v1/operations/audit`, `backend/api/operation_audit.py`
- 문제:
  - 감사가 두 벌이다. DB 감사(`platform.audit_events`, `GET /api/v1/audit-events`)와 파일 저널이 따로 있고 조회 모양도 다르다 (코드: `backend/api/routers/audit_events.py`, `operation_audit.py`).
  - 조회가 시간 창·쪽 넘김 없이 전체를 돌려준다 (코드: `operation_audit.py` `journal.records()`). 화면에서 부르지 않는다.
  - 추적 대상이 경로 조각 문자열 목록이라 새 쓰기 경로가 빠지기 쉽다 (코드: `_TRACKED_FRAGMENTS`).
- 개선:
  - 폐기 이유: 별도 파일 저널은 "DB가 죽어도 남는 기록"이 필요해서였는데, SQLite는 같은 프로세스의 내장 파일이라 그 차이가 사라진다. 조회는 PLT의 감사 조회 하나로 합친다.
  - 지키는 행동: 두 단계 기록(`result_unknown` → `accepted`·`rejected`), 감사 쓰기 실패 시 설정 쓰기 503, 비행 명령은 감사 실패와 무관, 비밀번호·토큰·본문 미기록. 이 넷은 공용 감사 미들웨어 시험으로 옮긴다.
  - 추적 대상은 경로 조각이 아니라 라우터를 등록할 때 연산마다 `audited` 표시로 정하고, 표시 없는 쓰기 연산은 빌드 시험에서 실패로 만든다.

### 영역 요약
- 저장을 둘로 나눈다. 잃으면 안 되는 색인·받기 작업·사건·계보는 `gcs.db`, 채널 사본·지도 항적·판정 결과는 지워도 되는 `sortie-cache.db`. 캐시는 아카이브에서 다시 만든다(REC-24). 이것으로 PG 전용 코드와 `storage_disabled` 이중 모드가 사라지고 재기동 뒤 판정 재계산도 없어진다.
- 느린 읽기(#584, #528)와 고아 작업 프로세스(#537)는 받기 끝 사전 계산 + rayon 풀로 푼다. 목록은 서버 질의·쪽 넘김으로 바꿔 200건 창 밖 비행이 사라져 보이는 문제를 없앤다.
- 현장 단독 원칙을 채운다. 재점검 임무를 도우미 없이 만들고(REC-15), 운용자도 기록을 받으며(REC-17), 비효율 구간과 GCS 사건을 화면에서 본다(REC-10, REC-25).
- 폴링을 이벤트 스트림의 생성 타입 메시지로 바꾼다. 받기 진행·판정 완료·캐시 재생성을 밀어 주고 목록을 제때 갱신한다(#561).
- 두 제품을 파일로 잇는다. 소티 아카이브 내보내기·들여오기(REC-23)가 Studio Validation 입력과 PC 이동·복원 공백을 함께 메우고, 시뮬 소티는 처음부터 구분한다(REC-05).
- 동등성은 행동으로 본다. 판정·지형·효율·항적은 Python 출력 fixture, 회수는 sortie 계약 벡터와 SITL 소티 번들로 확인한다.
