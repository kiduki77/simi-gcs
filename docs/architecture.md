# Simi 플랫폼 아키텍처 (Rust 재작성)

## 결정 요약

- GCS 백엔드를 Rust로 다시 만들고, 화면도 새 영역 구조에 맞게 다시 짠다. 기존 HTTP API 모양은 지키지 않는다. 새 API는 영역별로 Rust가 정하고 TS 클라이언트는 거기서 생성한다.
- **제품은 둘이다.**
  - Simi GCS: 현장 운용자용. 운용 + 플릿. 현장 노트북에 설치하고 혼자서 완전히 동작한다.
  - Simi Studio: 엔지니어용. Vehicle(부품·기체 설계) + World(월드 생성) + Sim(시뮬 실행) + Validation(결과 평가). 화면 안에서 작업 공간으로 나눈다.
- **이름.** 제품군은 Simi다. Simi GCS, Simi Studio, Simi 드론. 우리 코드의 바이너리·crate 접두어는 `simi-`다. 드론 wire 계약 안의 문자열(서명 정규 문자열의 `dxsky-v1` 등)과 드론 CLI `dxsky_setup`은 바이트 단위 계약이라 지금은 그대로 둔다. 지금 GCS는 기존 드론 SW로 만들고 시험하므로 이 계약을 그대로 지킨다. 현장에 깔린 판이 없으므로 옛 판과 새 판을 함께 받는 기간은 필요 없다. `simi-drone`을 만들 때 계약과 문자열을 GCS와 함께 바꾼다. 드론 저장소 이름 `dx-sky_drone`도 저장소 쪽에서 바꿀 때까지 경로로는 그대로 적는다.
- 화면은 React+TypeScript를 유지하고 제품마다 앱 하나다. 디자인 시스템·지도·3D·i18n·로그인은 공용 패키지로 두고 기존 화면에서 검증된 부품을 골라 옮긴다.
- 지금 GCS 하나에 몰린 일을 소유 데이터 기준으로 영역을 나눈다. 부품 카탈로그, 기체 설계, 월드, 시뮬, 플릿, 운용, 도우미.
- **바이너리는 영역 모듈의 조합이다.** 영역 crate마다 자기 API 라우터를 내놓고, 바이너리는 필요한 영역을 골라 담는다. `simi-gcs`는 운용+플릿+카탈로그(읽기)+도우미, `simi-studio`는 카탈로그+기체 설계+월드+시뮬+검증, 개발용 `simi-dev`는 전부. 한 바이너리 안에서는 같은 출처와 한 번의 로그인을 공유한다.
- 제품 사이는 두 가지로만 잇는다. 파일(`VehicleDesign`, `WorldPackage`, 카탈로그 스냅샷, 비행 기록)과 API 하나(Studio의 시뮬 기체를 GCS에 붙이는 요청).
- 영역 사이에는 공개 인터페이스 crate(`*-api`)만 둔다. 다른 영역 내부를 직접 쓰지 않는다. 여러 영역을 함께 아는 조립은 각 바이너리(`apps/*`)의 조립 코드에서 한다.
- 저장소는 PostgreSQL+PostGIS를 버리고 내장 SQLite(WAL)로 간다. 파생 소티 캐시는 별도 파일이다.
- 실시간 코어는 링크별 tokio 태스크와 기체별 actor로 짠다. 순차 이벤트버스, OS 스레드, 락, 스레드 간 큐는 없앤다.
- 드론 wire 계약은 바이트 단위로 그대로다. 드론 저장소와 같은 시험 벡터를 첫날부터 golden test로 건다.
- 동등성은 API 모양이 아니라 행동으로 확인한다. 판정자는 옛 서버가 아니라 기체(SITL)와 드론 계약이다. 안전 불변식 시험, 드론 계약 벡터, 계산 결과의 Python fixture, SITL 시나리오 e2e(독립 MAVLink 관찰자로 기체가 실제로 그렇게 움직였는지 본다).
- 단계마다 백엔드와 그 화면을 함께 만든다. 각 단계 끝에 사용자가 직접 써 볼 수 있는 화면이 나온다.

## 왜 다시 나누는가

- 지금 GCS 백엔드는 13.8만 줄이고 그중 `backend/fleet`가 폴더 30여 개, 4.1만 줄이다. 실물 기체 관리, 부품 카탈로그와 기체 사양 계산, SITL 기동, AI 배포가 한 모듈에 있다.
- 모듈 경계 시험(`tests/platform/test_module_boundaries.py`)이 있어도 fleet 안에서는 아무 경계가 없다. 시뮬이 페어링·등록부·탑재 장비를 직접 쓰고, 탑재 장비가 부품 표를 조인한다. 반대로 운용 모듈(comms, telemetry, commands, spatial, missions, flight_records, video)은 fleet을 import하지 않는다. 깨끗한 곳과 엉킨 곳이 분명하다.
- 앞으로 시뮬(Isaac Sim 고충실도 엔진), 기체 설계, 월드 생성이 커지면 GCS가 더 무거워진다. 지금 경계를 긋지 않으면 Rust판도 같은 모양이 된다.
- 설계·월드·시뮬·검증은 쓰는 사람(엔지니어)과 PC가 같아서 Studio 하나로 묶는다. 현장 운용과는 사용자, 설치 위치, 바뀌는 속도가 달라서 GCS와 나눈다. 제품을 더 잘게 나누면 혼자 개발하는 지금은 설치본·로그인·화면 틀이 제품 수만큼 는다. 코드 경계는 crate로 이미 나뉘어 있으니 나중에 제품을 쪼개기는 쉽다.

## 영역과 소유 데이터

| 영역 | 소유 데이터 | 하는 일 | 지금 코드 위치 |
| --- | --- | --- | --- |
| 부품 카탈로그 (catalog) | 부품, 부품 버전, 카메라·짐벌 사양, 부품 사진, 신뢰 정보 | 기준 데이터. 모두가 읽고 등록 화면이 쓴다 | `fleet/part_catalog`, `part_registry`, `part_photos`, `part_credibility` |
| 기체 설계 (vehicle-model) | 기체 사양과 사양 버전 | 사양 조합, 질량·무게중심·관성, 추진계 동작점, 호버 할당, PX4 airframe·파라미터, 엔진별 출력기(Gazebo SDF, 이후 Isaac Sim USD) | `vehicle_spec_registry`, `vehicle_spec_composition`, `sim_vehicle_model/` |
| 월드 (world) | 월드 정의와 버전, 시나리오 | 지역 범위, 지형(DEM), 건물·장애물, 날씨·시간대, 시나리오(기체 출발점, 임무, 고장 주입). 엔진별 출력기(Gazebo world SDF, 이후 Isaac Sim USD) | `fleet/sitl_world_catalog.json`, `sim_open_world_sessions.py`, `spatial/vworld_features.py`, `missions/terrain/`, `dx-sky_drone/sitl/world` |
| 시뮬 (sim) | 시뮬 인스턴스, 실행 기록 | 설계와 월드를 받아 엔진·SITL·동반 컨테이너를 띄우고 끈다. 사람이 몰지 않는 시험은 시나리오가 기체를 몬다. 호스트 포트(아래)로 GCS에 시뮬 기체를 붙인다 | `sitl_*`, `sim_*`, `adapters/docker_*` |
| 검증 (validation) | 시험 기준, 시험 결과, 보고서 | 시뮬·실비행 기록을 설계 대비로 평가, 엔진 간 비교, 보고서 | `sim_flight_check/` |
| 플릿 (fleet) | 실물 기체 등록부, 장치 신원, 탑재 장비 개체와 장착 이력, 설정 상태, 배포 작업, AI 모델 | 페어링, 에이전트 통신, 설정 Push, OTA·AI 배포, 모델 등록부, MAVLink 설정 마법사 | `fleet/`의 나머지, `payload_registry`, `model_registry/` |
| 운용 (ops) | 링크, 기체 상태, 펜스, 임무, 비행 기록 | MAVLink 링크, 텔레메트리, 명령 안전, 임무 계획·업로드, 지형, 소티 회수·판정, 영상 제어면 | `comms`, `telemetry`, `commands`, `spatial`, `missions`, `flight_records`, `video` |
| 도우미 (assistant) | 대화, 승인 카드 | AI 도우미 한 턴, 도구 등록부, 음성 | `assistant/` |

- 부품 카탈로그를 기체 설계와 따로 둔 이유: 현장에서도 부품이 필요하다. 탑재 장비 개체가 부품을 가리키고(2026-12-04 마이그레이션 `b7c3f9a1d254`), 임무 업로드의 카메라 대조, 소티 판정의 카메라 입력, 드론에 보내는 `payload.camera` 설정이 모두 부품의 카메라 사양을 읽는다. 카탈로그는 설계 PC 전용이 될 수 없다.
- 탑재 장비 개체와 장착 이력(어느 기체에 언제 무엇을 달았나)은 실물 기체의 사실이므로 플릿이 가진다. 부품은 `PartRef { id, revision }`으로 가리킨다.
- 기체 설계가 밖으로 내보내는 것은 `VehicleDesign` 문서다. 내용 해시가 ID인 불변 문서이고 파일로 옮길 수 있다. 실물 기체는 `VehicleDesignRef`와 그 시점 사본을 가진다.
- 월드가 밖으로 내보내는 것은 `WorldPackage`(Universal World Package, UWP)다. 같은 방식의 불변 파일이고 재구성 한 번의 모든 산출물(지형, 메시, Gaussian 층, 장애물, 시나리오, 보고서, 출처)을 판과 해시로 담는다. 장면은 한 번 재구성하고 모든 시뮬레이터 출력기가 이 패키지만 읽는다. 현장 GCS도 `Gcs` 프로필을 들여와 임무 계획에서 지형과 장애물로 쓸 수 있다.
- 시뮬과 검증은 `VehicleDesign`과 `WorldPackage`를 읽기만 한다. 엔진(Gazebo, 이후 Isaac Sim)은 이 두 문서를 받아 그리는 쪽이고, 기체·월드의 정의는 우리 데이터에 있다.
- 도우미는 다른 영역을 공개 서비스 함수로 부른다. 지금처럼 자기 HTTP 라우트를 in-process로 다시 부르지 않는다. 도구 등록부, 쓰기 라우트 분류, 비밀 제거, 상한은 유지한다.

## 영역 사이의 공개 인터페이스

- 지금 fleet 5개 파일이 `CommsPort`, MAVLink 수신 이벤트, `VehicleState`를 런타임에 쓴다(파라미터, 보정, 설정 마법사, 링크 관리, MAVLink 서명 키, SITL). 시동 상태 차단은 commands 밖 29개 파일에 있다. Rust에서는 타입만 써도 crate 의존이 생기므로 이것을 인터페이스 crate로 모은다.
- `ops-api` (운용이 밖에 공개하는 것)
  - 타입: `VehicleSnapshot`(불변), `LinkStatus`, `LinkEndpoint`, `MavlinkFrame`(설정 마법사·보정용 원시 수신)
  - trait `LinkControl`: 링크 추가·제거·상태, `send_command_long`, 파라미터 읽기·쓰기·전체 받기, 링크 서명 설정
  - trait `VehicleStates`: 스냅샷 조회, 변경 구독
  - `ArmedGuard`: 아래 부록 B의 시동 상태 차단 규칙 한 벌. 플릿, 백업, 설치기가 모두 이것을 부른다
- `sim-api` (시뮬이 호스트에게 요구하는 것, 호스트 포트)
  - sysid 할당과 라이브 링크 충돌 검사, 링크 열기·닫기, 동반 컴퓨터 페어링, 시뮬 카메라 탑재 등록, 영상 시작 명령, 영상 relay 경로 등록, 등록부 정리
  - `simi-studio`에서는 GCS 공개 API를 서비스 토큰으로 부르는 구현을 쓴다. GCS는 같은 PC든 다른 PC든 주소로 지정한다.
  - `simi-dev`에서는 조립 코드가 이 포트를 프로세스 안에서 구현한다(지금 `SitlInstanceService`가 받는 의존과 같다).
  - GCS가 없으면 시뮬 기체를 붙이지 않고 시나리오만 돈다(자동 시험).
- `catalog-api`: 부품 조회, 카메라 사양, 카탈로그 스냅샷 내보내기·들여오기.
- `design-api`, `world-api`: `VehicleDesign`, `WorldPackage` 형식과 읽기. 시뮬·검증·GCS가 쓴다.
- 의존 규칙:
  - 기반 crate(`simi-wire`, `simi-mavlink`, `simi-geo`, `simi-store`)는 영역을 모른다.
  - `*-api` crate는 기반만 쓴다. 영역 crate는 기반, 자기 영역 crate, 다른 영역의 `*-api`만 쓴다.
  - 운용은 플릿·시뮬·설계·월드를 모른다(지금도 그렇다). 플릿은 `ops-api`, `catalog-api`, `design-api`를 쓴다. 기체 설계는 `catalog-api`를 쓴다. 월드는 기반(`simi-geo`)만 쓴다. 시뮬은 `sim-api`, `design-api`, `world-api`, `vehicle-model`(출력기), `world`(출력기)를 쓴다. 검증은 `design-api`, `world-api`와 비행 기록 형식을 쓴다.
  - 여러 영역을 함께 아는 일은 각 바이너리의 조립 코드다. GCS 쪽은 지금 `backend/api/adapters`, `sortie_judgment_inputs.py`, 임무 업로드 관문(운용의 파라미터 읽기 + 플릿의 동반 능력 + 카탈로그의 카메라 사양)이 여기에 온다.
- 의존 규칙은 `cargo` 빌드가 막는다. 추가로 `parity/`에 crate 그래프 검사 스크립트를 두어 허용 표 밖의 화살표를 실패로 만든다.

## 저장소 구조 (Cargo workspace)

```
new/
├─ Cargo.toml
├─ crates/
│  ├─ simi-wire/          드론 wire 계약. 장치 서명 메시지, Python 호환 정규 JSON, 계약 버전,
│  │                       VehicleConfig digest, collect/detection 파서, 비컨, release digest
│  ├─ simi-identity/      GCS 키, 서명, scrypt 페어링, 봉투 암호화, 자체서명 인증서, pin TLS
│  ├─ simi-mavlink/       MAVLink 어휘, 펌웨어별 임무 코덱, 링크 서명 검증
│  ├─ simi-geo/           4326↔5179 TM, 지오메트리, 지형 래스터 읽기
│  ├─ simi-store/         SQLite 기반. writer actor, reader pool, 마이그레이션, 백업
│  ├─ ops-api/  sim-api/  catalog-api/  design-api/  world-api/
│  ├─ catalog/             부품 카탈로그 저장·검증·스냅샷
│  ├─ vehicle-model/       기체 설계. 순수 계산. 출력기는 feature(gazebo, airsim)
│  ├─ world/               월드 생성. 재구성 지휘, 층, 편집, UWP 쓰기
│  ├─ world-export/        시뮬레이터 출력기(Gazebo, Isaac, AirSim 인터페이스). UWP만 읽는다
│  ├─ capture-quality/     착륙 뒤 품질 분석과 재촬영 고르기. GCS와 Studio가 같이 쓴다
│  ├─ sim-core/            시뮬 수명주기, 엔진·컨테이너 런타임 포트, 시나리오 실행
│  ├─ validation/          시험 기준, 결과 평가, 엔진 간 비교, 보고서
│  ├─ ops-link/            링크 태스크, 경로 선택, ACK 상관
│  ├─ ops-vehicle/         기체 actor. 디코드→병합→경보→펜스, 명령 안전, 시퀀서
│  ├─ ops-mission/         임무 정의·직렬화, 계획기, 지형 적용, 재개
│  ├─ ops-records/         소티 회수, 아카이브, 판정 작업, 사건 기록, 빠른 재구성
│  ├─ ops-video/           MediaMTX 인증 훅, 경로, kick
│  ├─ fleet-agent/         서명 HTTP/WS 클라이언트, 세션·pin, 스트림 허브, 전송 리스너
│  ├─ fleet-registry/      등록부, 장치, 팀, sysid, 페어링, 탑재 장비 개체·장착 이력
│  ├─ fleet-config/        설정 Push, RTK·사이트 프로필, MAVLink 서명 키
│  ├─ fleet-deploy/        AI·OTA 공통 job/rollout/ticket 엔진, 드론 SW 라이브러리, AI 상태
│  ├─ fleet-models/        모델 등록부, 형식 판별, ONNX 입출력 읽기
│  ├─ fleet-setup/         파라미터, 보정, 설정 마법사, 링크 관리, NTRIP
│  ├─ assistant/           턴, 도구 등록부, 승인 카드, CLI 세션, 음성
│  ├─ cli-sandbox/         CLI argv 허용목록, Job Object spawn. 데스크톱 셸과 공유
│  └─ accounts/            계정, 세션, 로그인 제한, 첫 관리자
├─ apps/
│  ├─ simi-gcs/           Simi GCS. 운용+플릿+카탈로그(읽기)+도우미
│  ├─ simi-studio/        Simi Studio. 카탈로그+기체 설계+월드+시뮬+검증
│  └─ simi-dev/           개발용. 전부 한 프로세스
├─ web/                    React+TS monorepo (pnpm workspace)
│  ├─ apps/gcs/            GCS 화면. 운용·계획·검토·기체 관리
│  ├─ apps/studio/         Studio 화면. 작업 공간 Vehicle·World·Sim·Validation
│  └─ packages/
│     ├─ ui/               디자인 시스템(DESIGN.md 토큰, 공용 부품)
│     ├─ map/              OpenLayers 지도, 배경지도, 좌표
│     ├─ scene3d/          three.js 공용
│     ├─ i18n/             한국어·영어 카탈로그
│     ├─ auth/             로그인, 세션
│     └─ api-*/            영역별 생성 클라이언트(ops, fleet, catalog, design, world, sim, validation, assistant)
├─ parity/                 동등성 도구
└─ docs/
```

## 프로세스와 배포

- 영역 crate는 각자 `simi_http::Routes`를 내놓는다. 라우트마다 인증·감사·도우미 분류가 붙고 OpenAPI 조각이 함께 온다. 바이너리는 `Api::nest`로 영역 라우트를 `/api/<영역>/v1` 아래에 붙이고, `Api::static_files`로 담은 앱의 정적 파일을 `/<앱>/`에 붙인다. 그 밖의 라우트는 axum 라우터에 직접 붙이지 않는다. 직접 붙인 라우트는 Origin·인증·감사를 거치지 않는다. 계정·세션·오류 봉투·감사는 공용 crate라 어느 바이너리든 같다.
- 한 바이너리 안에서는 같은 출처라 쿠키 하나로 앱 사이를 오간다. CORS가 필요 없다.
- 현장 PC:

| 프로세스 | 포트 | 비고 |
| --- | --- | --- |
| `simi-gcs` (Windows 서비스) | HTTP 8000, 전송 8010(TLS), MAVLink 14600–14849, 비컨 14549 | GCS 앱 정적 파일 포함 |
| MediaMTX | 8554, 8889, 8189/udp, 9997(루프백) | `simi-gcs`의 자식 프로세스(Job Object). 설정은 Rust가 만들고 판은 `deploy/windows/mediamtx.version`에 고정한다. `webrtcAllowOrigins`는 GCS 출처 하나다. HTTP 인증 훅은 남긴다 |
| Tauri 데스크톱 셸 | | 유지. 서비스 순서 기동에서 PG 단계가 빠진다 |

- 시뮬 PC (Ubuntu, GPU 전용 PC. GCS PC와 같은 Wi-Fi/LAN. 자세한 설계는 [`design/sim-to-real.md`](design/sim-to-real.md)):

| 프로세스 | 포트 | 비고 |
| --- | --- | --- |
| `simi-studio` | HTTP | Studio 앱 정적 파일 포함. 엔지니어는 어느 PC의 브라우저로든 연다 |
| 엔진 프로세스 | 슬롯 n: MAVLink(UDP) 47100+4n, 동반 47101+4n, 영상 47102+4n | Gazebo(+`simi-aero` 플러그인), PX4/ArduPilot SITL, 링크 에뮬레이터, 동반 컨테이너, 이후 Isaac Sim. 사용자가 직접 켜지 않는다 |
| 작업 컨테이너 | | 재구성(COLMAP 4.x, OpenMVS, 3DGRUT, gsplat), 합성 데이터. 자원 스케줄러가 실시간 실행 다음 순서로 돌린다 |

- 시뮬 기체는 네트워크에서 실기체와 똑같이 보인다. GCS는 실기체에 쓰는 같은 코드로 링크를 열고, 페어링하고, 영상을 당긴다. 같은 PC 구성은 주소가 루프백인 특수한 경우다.

- 제품 사이의 흐름:

```
Studio  기체 설계 → 월드 생성 → 시뮬 실행(엔진·SITL·동반 컨테이너 자동 기동)
                                   │ 시뮬 기체 연결 요청 (API, 서비스 토큰)
                                   ▼
GCS                          실물처럼 보임("시뮬" 표시) → 임무 계획·비행 → 비행 기록
                                   │ 비행 기록 (파일)
                                   ▼
Studio  Validation이 설계 대비 평가, 엔진 간 비교
```

- 목적별로 켜는 것:

| 목적 | 켜는 것 |
| --- | --- |
| 설계 반복, 자동 시험 | Studio 하나. 시나리오가 기체를 몬다 |
| 운용자 훈련, 임무 리허설, 재현 비행 확인 | 시뮬 PC의 Studio + GCS PC의 GCS. 한 번 짝지으면 Studio가 GCS를 다시 찾는다 |
| 현장 실제 운용 | GCS 하나 |
| 개발 | `simi-dev` 하나 |

- Studio에는 기체를 손으로 조종하는 화면을 두지 않는다. 사람이 몰려면 GCS를 쓴다. 운용 화면을 두 벌 만들지 않기 위해서다.
- 파일로 넘기는 것: Studio → GCS로 `VehicleDesign`, `WorldPackage`, 카탈로그 스냅샷. GCS → Studio로 비행 기록(소티 아카이브). 오프라인에서도 USB로 옮길 수 있다.
- 두 제품 사이 인증: 각자 자기 계정을 가진다. Studio가 GCS를 부를 때는 GCS 관리자가 발급한 서비스 토큰을 쓴다. SSO는 고객 요구가 생길 때 한다.
- 사라지는 것: PostgreSQL 서비스와 5433 포트, PostGIS 내려받기(GPL), initdb와 DB 암호, pg_dump 도구 고정, 도커 개발 DB 탐지, 저장소 후보 탐색과 실행 중 DB 교체, Python 런타임·venv·wheelhouse, 서비스 런처, 기동 전 마이그레이션 별도 프로세스.
- 업그레이드:
  1. 시동 걸린 기체가 있거나 시동 상태를 모르는 기체가 있으면 진행하지 않는다(지금 설치기 규칙, `tests/deploy/test_windows_upgrade_checks.py`).
  2. 서비스 정지, `VACUUM INTO`로 DB 사본, exe 교체.
  3. 기동 때 자동 마이그레이션. 실패하면 사본과 이전 exe로 되돌린다.

## 기술 스택

| 영역 | 선택 | 이유 |
| --- | --- | --- |
| 비동기 런타임 | tokio | 표준. 기존 셸도 tokio |
| HTTP/WS | axum | tower 미들웨어로 인증·오류 봉투를 한 곳에서 |
| API 계약 | utoipa → openapi-typescript | 영역별 OpenAPI를 Rust 타입에서 만들고 `web/packages/api-*`를 생성한다. 오류 코드는 영역별 닫힌 enum으로 OpenAPI에 나타나게 한다(지금은 전부 일반 4XX/5XX라 화면이 문자열로 분기) |
| WS 계약 | 메시지 enum을 serde + 스키마 생성 | 지금은 WS 프레임 타입을 화면에서 손으로 맞춘다. 생성물로 바꾼다 |
| 직렬화 | serde, serde_json | |
| 화면 | React 18, TypeScript, Vite, pnpm workspace | 기존 자산(지도·3D·디자인 시스템·i18n) 재사용. Impeccable 기준(PRODUCT.md, DESIGN.md) 유지 |
| wire 정규 JSON | 직접 작성 | Python `json.dumps(sort_keys, compact)` + Python float repr. `serde_jcs`는 digest를 깨므로 쓰지 않는다 |
| MAVLink | `mavlink` crate (async, common+ardupilotmega) | 프레이밍·메시지 정의. 서명 검증 키링과 재생 창은 지금 로직을 옮긴다 |
| 시리얼 | tokio-serial | USB·무전기 링크 |
| DB | rusqlite (bundled) + writer actor | 마이그레이션은 내장 SQL 목록(`refinery` 또는 직접) |
| 암호 | ed25519-dalek, x25519-dalek, hkdf, aes-gcm, scrypt, hmac, sha2, subtle | 지금 알고리즘 그대로 |
| TLS | rustls + 자체 pin verifier, 인증서는 rcgen 또는 TBS 직접 작성 | 인증서 DER을 바이트 단위로 맞춘다 |
| 좌표 | 손으로 짠 Krüger TM(4326↔5179) | 실제 쓰는 변환이 하나. pyproj와 mm 단위 비교 |
| 지오메트리 | `geos` crate로 시작, 단순 경로는 `geo` | shapely 결과와 판정 값을 맞추려면 GEOS가 안전하다 |
| 래스터 | `tiff` + GeoKey 파싱, `geo-rasterize` | GDAL 없이 단일 밴드 EPSG:4326 GeoTIFF만 |
| 수치 | ndarray, nalgebra, realfft, rayon | GIL 회피용 프로세스 풀 6개를 rayon 풀 + 레인별 세마포어로 |
| 영상 분석 | ffprobe/ffmpeg CLI | 녹화본 타임스탬프·썸네일. OpenCV 번들 제거 |
| 모델 파일 | 직접 짠 ONNX protobuf 읽기, `zip`(`.dxmodel`) | GCS는 모델을 실행하지 않는다. 회사가 사내에서 시험한 모델만 올리므로(2026-12-08) 형식, 크기, sha256만 보고 ONNX 입출력을 보여 준다 |
| 음성 | `ct2rs` (CTranslate2) | 기존 모델과 no_speech_prob 의미 유지 |
| 로그 | tracing + JSON Lines | `logs/gcs.jsonl` 형식 유지 |

## 실시간 코어

- 링크마다 tokio 태스크 하나가 읽고 쓴다. 하트비트(1 Hz), 스트림 요청(30 s), 링크 사망 판정(하트비트 5 s, 첫 하트비트 15 s)이 그 태스크의 타이머다.
- 경로 표(`sysid → Route { link, autopilot_comp }`)는 링크 관리자 actor 하나가 가진다. 우선순위와 flap 방지 규칙은 지금 그대로다.
- 기체마다 actor 하나가 상태를 소유하고, 들어온 메시지를 한 단계 reduce로 처리한다.
  1. 디코드(펌웨어 중립 `DecodedTelemetry`)
  2. 원천 우선순위 병합(MAVLink, 동반 collect stream). 지금의 `ServedVehicleDecoderGate`가 이 규칙 하나가 된다
  3. 경보 판정
  4. 지오펜스 판정
  5. 새 스냅샷을 `watch` 채널에 게시
- 순서는 코드 순서다. 구독 등록 순서에 기대지 않는다.
- 부수 효과(사건 기록, 지표, 회수 트리거)는 `broadcast`로 받는다. 느린 소비자가 reduce를 막지 않는다. 기록기가 밀리면 버린 수를 센다.
- 명령은 기체 actor로 보낸다. actor가 최신 스냅샷으로 안전 검증, 인코딩, 전송, `oneshot` ACK 대기를 한다. 공유 가변 상태가 없어서 확인 후 행동 사이의 경쟁이 없다.
- 시퀀서(land_here, 패드 순서, PX4 set_current 확인)는 폴링 대신 `watch::changed()`를 기다린다.
- 기체 스냅샷 WS는 2 Hz 전체 스냅샷으로 시작한다. 프레임은 주기마다 한 번 만들어 공유한다. Origin 검사, 쿠키 인증, 세션 폐기 시 닫기는 지금 규칙을 따른다. 메시지 형식은 생성 스키마로 새로 정한다.
- 안전 불변식은 부록 A(명령), B(시동 상태 차단), C(임무 업로드 관문)에 출처와 함께 둔다. 하나하나가 시험 이름이 된다. 정본은 명세의 [`spec/parts/appendix-a.md`](spec/parts/appendix-a.md), [`appendix-b.md`](spec/parts/appendix-b.md), [`appendix-c.md`](spec/parts/appendix-c.md)이고 아래 부록은 요약이다.

## 저장소

- 파일 둘:
  - `var/gcs.db`: 설정·등록부·카탈로그·임무·펜스·계정·감사. WAL, 잃으면 안 되는 쓰기는 `synchronous=FULL`.
  - `var/sortie-cache.db`: 소티 채널 파생 캐시. 백업에서 빼고, 지우면 아카이브 파일에서 다시 만든다.
- 서버 안의 쓰기는 writer actor 하나로 모은다. 읽기는 연결 풀.
- 서버 밖에서 쓰는 도구가 있다. 계정 CLI(`reset-password`)는 서버가 도는 중에도 계정을 쓴다. SQLite는 프로세스 간 쓰기 잠금을 스스로 처리하므로 CLI는 `busy_timeout`을 걸고 직접 쓴다. 서버는 지금처럼 30 s마다 세션을 다시 맞춰 CLI의 변경을 반영한다.
- 같은 DB에 GCS 둘이 붙는 것은 파일 락으로 막는다(지금 advisory lock 역할).
- 펜스 폴리곤은 GeoJSON 텍스트로 저장하고 넣을 때 유효성 검사를 한다.
- uuid 배열(`data_lineage.parent_ids`)은 조인 표로, jsonb 질의는 `json_each`로 바꾼다.
- 백업 번들은 DB 사본(`VACUUM INTO`) + 키·비밀·설정 + 아카이브 목록. 시동 걸린 기체가 있으면 미룬다(지금 규칙).
- 첫 실행 마법사의 저장소 단계와 설정 «저장소»의 호스트·포트·암호 입력은 새 화면에 없다. 상태 표시(용량, 마지막 백업)만 둔다.

## 드론 wire 계약

- `dx-sky_drone`은 지금 바꾸지 않는다. 바이트 단위로 같아야 한다.
- 시험 벡터(세 파일 모두 드론 저장소와 sha256 동일 확인):
  - `tests/platform/contract-vectors.json`
  - `tests/fleet/vectors-collect-live.json`
  - `tests/model_registry/vectors-ai.json`
  - release bundle 바이트 시험
- 함정:
  - 정규 JSON은 RFC 8785가 아니다. 키를 UTF-8 바이트 순으로 정렬하고 float는 Python repr로 쓴다.
  - config digest는 pydantic dump 모양(있는 키, null 키, int/float 구분)에 묶여 있다.
  - 서명은 raw_path와 raw_query를 그대로 덮는다. URL을 정규화하지 않는다. Content-Type도 서명에 들어간다.
  - 응답 서명은 오류 응답까지 덮고 파싱 전에 검사한다.

## 동등성 확인

- API와 화면을 새로 짜므로 옛 API 모양 비교(OpenAPI diff, 트래픽 재생)는 하지 않는다. 지켜야 하는 것은 행동이다.
- 판정자는 옛 서버가 아니다. 기체와 드론이다.
- 안전 불변식 시험: 부록 A·B·C의 규칙마다 시험 하나. 기체 actor와 `ArmedGuard`에 대해 단위로 돈다.
- 드론 계약 벡터: 바이트 단위로 전부 통과해야 `simi-wire`/`simi-identity`가 끝난다. 실제 `dx-sky_drone` 컨테이너와의 페어링·설정 Push·배포로 한 번 더 확인한다.
- SITL 시나리오 e2e (`parity/e2e`)
  - 새 API를 HTTP/WS로 몬다. 기체가 실제로 그렇게 했는지는 서버 말이 아니라 SITL에 따로 붙인 MAVLink 관찰자로 본다(도착 위치, FC에 올라간 임무 항목, 펜스 항목, 모드).
  - 시나리오 목록은 지금 `tests/e2e`에서 가져온다. goto, land_here, 임무 왕복·비행 루프, 펜스 왕복, 다기체 링크, sysid 충돌, 임무 busy, 임무 시작 명령, 설정 마법사.
  - skip은 실패로 센다.
- Python fixture: 계산 결과는 Python 출력을 JSON으로 떠 두고 허용오차로 비교한다. to_metric 쌍, 계획기 경로, 지형 샘플, 형태학 마스크, log-mel, Gazebo SDF·PX4 airframe 생성물, 판정 섹션 값.
- 오류 의미 표: Python의 `COMMAND_ERR_STATUS`와 `api_error(...)` 호출에서 (상황, 코드, 상태) 표를 뽑는다. 새 API의 오류 enum이 이 상황들을 빠짐없이 덮는지 시험으로 본다. 코드 이름은 바뀌어도 된다.
- 기능 목록 대조: 지금 화면 라우트와 API 연산 342개를 기능 단위로 묶은 표(`parity/features.md`)를 만들고, 기능마다 새 앱의 화면과 API, 또는 "버림"과 이유를 적는다. 빠뜨린 기능이 없음을 이 표로 증명한다.
- 화면: 단계마다 새 앱을 브라우저로 직접 써 본다. 화면 설계와 리뷰는 Impeccable로 한다.

## 단계

- 실제 순서와 PR 단위는 [`plan/`](plan/README.md)이 정한다. 아래 표는 처음 세운 큰 줄기다. GCS는 G0~G8, Studio는 S0~S8로 다시 나눴고, 옛 단계 9(설치기)는 G8이 맡는다.
- 위험이 큰 것부터. 단계마다 백엔드와 화면을 함께 만들고 끝 조건은 검사로 판정한다.

| 단계 | 백엔드 | 화면 | 끝 조건 |
| --- | --- | --- | --- |
| 0 | 툴체인, workspace, `parity/`(SITL 관찰자, 시나리오 실행기, fixture 덤프, 오류 의미 표, 기능 목록 표, crate 그래프 검사) | web monorepo, `packages/ui`·`i18n`·`auth`·`map` 골격, 정보 구조(IA) 설계 | 시나리오 실행기가 SITL 관찰자로 기체 움직임을 판정, 기능 목록 표 완성, IA 승인 |
| 1 | `simi-wire`, `simi-identity` | 없음 | 계약 벡터 전부 바이트 일치 |
| 2 | `simi-store`, `accounts`, `simi-geo`, 펜스, `ops-api`, `ops-link`, `ops-vehicle`, 명령·스냅샷 | GCS 앱: 로그인, 실시간 운용 지도, 기체 상태, 명령 바, 경보, 펜스 | 부록 A 시험 전부, 시나리오(goto, land_here, 다기체, sysid 충돌, 펜스) skip 0, 화면으로 SITL 기체 운용 |
| 3 | 설정·health·첫 실행, 계정 관리 | GCS 앱: 첫 실행, 설정, 계정 | 깨끗한 PC 첫 실행 |
| 4 | `ops-mission`, 지형 | GCS 앱: 계획 화면 | 임무 시나리오, 계획기 fixture 비교 |
| 5 | `catalog`, `fleet-*`, 부록 B·C | GCS 앱: 기체 등록·페어링·설정·배포, AI 작업 공간 | 실제 드론 컨테이너와 페어링·설정 Push·AI 배포, 부록 B·C 시험 |
| 6 | `ops-records`, 영상 제어면 | GCS 앱: 검토 화면, 영상 카드 | 판정 fixture 비교, SITL 소티 번들로 검토 |
| 7 | `assistant`, 음성 | 도우미 패널 | 도우미 시험, pipe 벡터 |
| 8 | `catalog` 편집, `vehicle-model`, `world`(재구성 지휘, 바람 풀이), `simi-aero`, `sim-core`(링크 에뮬레이터, 자원 스케줄러), `validation`, `simi-studio` | Studio 앱: Vehicle·World·Sim·Validation 작업 공간, 실행 보기 | SDF·airframe fixture 일치, 현장 촬영으로 만든 월드의 정확도 보고서, 두 PC를 Wi-Fi로 짝지어 동반 포함 시나리오 통과, 실비행 하나의 재현 비행 비교 |
| 9 | 설치기·업그레이드·백업 | 매뉴얼 흐름 전체 | 깨끗한 Windows 설치, Simi 판 사이 업그레이드, 시나리오 전체 |

- `vehicle-model`과 `world`는 순수 계산이라 단계 2 이후 언제든 병렬로 할 수 있다.
- 단계 8은 실험용 PoC 없이 완성형을 목표로 만든다. Gazebo를 먼저, Isaac Sim을 다음에 만들고 합성 데이터가 맨 마지막이다. 단계 8 안의 만드는 순서와 끝 조건은 [`design/sim-to-real.md`](design/sim-to-real.md).
- GCS 단계의 시뮬 기체는 `parity/sitl`이 `dx-sky_drone` compose로 띄운다. `simi-dev`는 Studio 저장소의 S0에서 생긴다.
- Simi는 새 제품이다. 기존 Python GCS를 쓰는 설치본이 없어서 데이터 이관과 교체 기간이 없다(사용자, 2026-12-07). 기존 저장소는 행동의 참고와 Python fixture·시험 벡터의 원천으로만 쓴다.
- 실제 만드는 순서와 PR 단위는 [`plan/README.md`](plan/README.md)가 정한다. GCS를 끝까지 만들고, 그다음 Studio, 그다음 드론이다.

## 열린 질문

- ~~기존 고객 설치본에 실제 데이터가 있는가.~~ 없다. 새 제품이다.
- 중앙 서버 동기화의 실제 일정. 있으면 `gcs.db`에 변경 로그 표를 처음부터 둔다(DB 복제가 아니라 앱 수준 프로토콜).
- EPSG:5186 필요 여부. 지금 호출자는 없다.
- 지형 온라인 폴백(GLO-30) 유지 여부.
- ~~COLMAP 빠른 재구성이 제품에 들어가는가.~~ 들어간다. 월드를 현장 촬영으로 만든다(STU-24).
- 소티 아카이브를 백업 번들에 넣을지. 지금은 빠져 있어서 다른 PC로 복원하면 경로만 남은 행이 생긴다.
- ~~MediaMTX를 `simi-gcs`의 자식으로 둘지 서비스로 둘지.~~ 자식 프로세스다. 인증 훅이 GCS를 부르므로 GCS 없이 따로 돌 이유가 없다.
- ~~드론 wire 계약 문자열과 드론 저장소의 Simi 이름 전환 시점.~~ `simi-drone`을 만들 때 GCS와 함께 바꾼다. 두 판을 함께 받는 기간은 없다.
- 월드의 기본 원천은 현장 촬영이다. 공개 데이터(국토지리정보원 공개 DEM, GLO-30, VWorld 건물)는 촬영 범위 밖 바탕이다(STU-53).
- ~~시뮬 카메라 영상 relay 위치.~~ GCS가 시뮬 PC의 슬롯 영상 포트에서 당긴다. 실기체 동반 relay와 같은 방향이다(STU-33).
- 시뮬 PC는 Ubuntu로 정했다.
- Isaac Sim 배포 방식(재배포 라이선스). 기상청 원자료 연동 약관.

## 부록 A. 명령 안전 불변식

- 요약이다. 규칙 문장, 이유, 고정 커밋 기준 출처, 결정(2026-12-08)은 정본 [`spec/parts/appendix-a.md`](spec/parts/appendix-a.md)에 있다. 둘이 다르면 정본을 따른다.
- 출처는 지금 저장소 경로. 하나하나가 `ops-vehicle` 시험 이름이 된다.

1. 비행 중(armed이고 alt > 1.0 m) disarm 차단. 고도 모르면 막지 않는다. `commands/dispatch.py::_validate`, `contracts/airborne_threshold.py`
2. 3 s 지난 텔레메트리는 모름. stale armed는 arm/disarm을 막지 않고, stale이어도 비행 중이면 disarm 차단. `contracts/telemetry_freshness.py`
3. 비행 중 전용 명령(goto, land_here, change_altitude, set_yaw, hold_yaw)은 신선한 상태가 disarmed이거나 alt ≤ 1 m면 거부. armed를 모르면 고도와 상관없이 거부. `dispatch.py::_AIRBORNE_ONLY_VERBS`
4. 관측을 쓰는 명령(change_altitude는 위치, hold_yaw는 방향)은 그 관측이 stale이면 거부. `dispatch.py`
5. land_here는 상태가 없거나 위치가 stale이면 거부. 도착은 보낸(클램프된) 점 기준 3 m, 속도 ≤ 1 m/s 또는 모름. 기한 60 s + 거리/2 m/s. 다음 명령은 수락 여부와 상관없이 취소. `land_here_sequencer.py`
6. 전송 전 지오펜스 클램프(5 m 여유). 위치 모르면 목표점만 검사. 클램프가 1 m 미만으로 자른 이동, 금지 구역을 가로지르는 경로, 목표가 금지 구역이면 `geofence_blocked`, 펜스 미적재면 `geofence_unknown`. 펜스는 건너뛰지 않는다. 여유 띠 안이나 경계 너머의 기체는 넘은 경계에서 멀어지는 목표로만 간다. 위반 판정 히스테리시스 3 m. `spatial/geofence.py::clamp_destination`, `dispatch.py::_gate_goto`
7. 펌웨어 모르면 거부(`profile_unresolved`). 모드 번호·홈 고도·프레임을 추측하지 않는다. PX4 goto/takeoff에 홈 AMSL 없으면 `home_unknown`. `dispatch.py`
8. ArduPilot takeoff는 모드를 알 때 GUIDED에서만. 신선한 상태가 disarmed면 takeoff 거부. `dispatch.py`
9. set_yaw, hold_yaw는 ArduPilot 전용, 모드를 알 때 GUIDED에서만. `dispatch.py::_condition_yaw_firmware_gate`
10. 모터 시험은 신선한 상태가 armed=false일 때, 스로틀 ≤ 30%, 시간 ≤ 3 s, 펌웨어 ArduPilot/PX4. motor_stop은 기체 상태 조건 없음(펌웨어와 PX4 모터 번호는 필요). `dispatch.py`
11. mission_start는 신선한 상태가 disarmed면 거부. `dispatch.py`
12. 좌표가 있는 명령은 COMMAND_INT, 위경도 ×1e7 정수. `dispatch.py`
13. 추적·ROI 명령은 보고된 추적 컴포넌트로만, `params.component`로 돌릴 수 없다. 운용자 gimbal 명령은 자동 지향을 `stop_tracking`(source=operator_override)으로 덮는다. `dispatch.py::_process_tracking`
14. 짐벌 명령은 각도만, rate는 NaN. `dispatch.py::_encode_gimbal`
15. sysid 신원 충돌이면 그 sysid를 대상으로 하는 모든 프레임을 막는다(주기 요청, 재전송 포함). broadcast GCS 하트비트는 계속. `pymavlink_comms.py::_resolve_ready_vehicle_route`
16. 서명 링크는 FC 시각을 알기 전(≤ 5 s) 전송 거부(`link_signing_pending`). `pymavlink_link_signing.py`
17. `(sys, cmd, comp)`, `(sys, param)`, sysid별 임무 거래는 단일 비행. 중복은 `request_in_flight`, 임무는 `mission_busy`, 파라미터 전체 받기(sysid마다 하나)는 `param_list_busy`. `pymavlink_comms.py::_register_pending_future`
18. ACK 상관 키에 대상 컴포넌트 포함. 오토파일럿 0/1 허용은 페이로드에 적용하지 않는다. `pymavlink_message_router.py::_resolve_command_ack`
19. IN_PROGRESS는 수락. 최종 ACK를 기다리지 않는다. `pymavlink_command_transport.py`
20. 링크 사망은 침묵으로만 판정(마지막 하트비트 5 s, 하트비트 없으면 열고 15 s). 경로는 기체별로도 만료. `pymavlink_link.py`
21. 경로는 현재 링크가 죽었거나 새 링크 우선순위가 엄격히 높을 때만 옮긴다. `pymavlink_message_router.py`
22. 패드 순서 시퀀서가 멈춘 기체는 mission_start 거부. 중립이 아닌 운용자 명령은 순서에서 풀어 준다. 명령 출처는 서버만 붙인다. `pad_order_sequencer.py`
23. ArduPilot arm은 동반 컴퓨터의 로그 회수 양보를 최대 2 s 기다린 뒤 다시 검증하고, 그 사이 새 명령이 왔으면 중단. `dispatch.py::_process`
24. 임무 코덱은 fail closed. PX4는 지원 판 표(SITL로 확인한 판)에 없으면 임무·펜스 올리기 거부, 우회 없음, ArduPilot은 seq 불연속·홈 항목 오류 거부. `mavlink_mission_codec.py`
25. 비컨 포트는 송신하지 않는다. 발견은 기본으로 끈다. 켜면 발견 링크는 처음 만들 때도 일치 비컨 3개, 옮길 때는 옛 링크 15 s 침묵과 일치 비컨 3개가 있어야 한다. 서명 기체의 비컨은 검증한다. `vehicle_beacon_listener.py`
26. 의도적으로 비행 중 차단하지 않는 명령: set_mode, change_speed, rtl, land, pause, continue. 운용자가 비행 중 언제든 RTL·착륙·정지·모드 전환을 할 수 있어야 하기 때문이다. Rust판에서 이 명령들에 비행 중 차단을 더하지 않는다는 것도 시험으로 고정한다.

## 부록 B. 시동 상태 차단 (유지보수·쓰기 작업)

- 요약이다. 정본은 [`spec/parts/appendix-b.md`](spec/parts/appendix-b.md)다.
- 규칙 한 벌: 대상 기체가 시동 상태이거나 시동 상태를 모르면(stale 포함) 거부한다. 정본 `backend/telemetry/fleet_arming_guard.py`, `vehicles_blocking_maintenance`. Rust에서는 `ops-api::ArmedGuard` 하나로 모으고 아래 모든 곳이 부른다.
- 적용 위치(지금 commands 밖 29개 파일. 단계 5에서 전수 목록을 시험으로 고정한다):
  - 파라미터·설정 마법사 쓰기
  - 보정 재부팅
  - 설정 Push와 fan-out. 예외: `ai.`, `payload.camera.` 접두 항목은 비행 중 적용 허용
  - AI 모델 활성화·교체·되돌리기(`armed_state_unknown` 포함, 내려받기와 준비는 시동 중에도 한다), AI 작업 프로필 적용
  - OTA(드론 SW 업데이트)
  - MAVLink 서명 키 단계 적용, 강제, 강제 풀기, 키 교체, 키 교체 자동 재개(미룸)
  - 동반 컴퓨터 프로비저닝, 비행 로그 회수(시동 시 일시정지)
  - DB 백업(미룸), 배경 작업(미룸), 리스너 상실 시 종료(보류)
  - 설치기 업그레이드와 종료(`tests/deploy/test_windows_upgrade_checks.py`)

## 부록 C. 임무 업로드 관문

- 요약이다. 정본은 [`spec/parts/appendix-c.md`](spec/parts/appendix-c.md)다.
- 출처 `backend/api/routers/vehicle_missions.py`. 운용·플릿·카탈로그를 함께 읽으므로 `apps/simi-gcs` 조립 코드에 둔다.
- `survey_camera_mismatch`: 장착된 카메라(장착 이력 → 부품 카메라 사양)가 계획한 카메라와 다름.
- `capture_unsupported`: 동반 컴퓨터에 촬영 능력이 없음(AI 관측 갱신으로 실시간 확인). 다시 묻지 못하면 묵은 관측으로 통과시키지 않고 `capture_capability_unknown`으로 거부.
- `capture_trigger_unreadable`, `capture_trigger_unconfigured`: PX4 `TRIG_MODE`/`TRIG_INTERFACE`를 실시간으로 읽어 판정.
- 새 판이 더한 관문(사용자 결정 2026-12-09). `airspace_prohibited`·`airspace_unverified`는 V-World 공역 자료로 다시 판정하고 승인 번호나 명시적 확인 없이 통과시키지 않는다(C-6). `terrain_unknown`·`home_unknown`은 지형이나 home을 모르면 지형 추종 임무를 올리지 않는다(C-7). `safety_not_verified`는 안전 설정과 링크 손실 값을 쓰고 다시 읽어 다르면 업로드를 실패로 낸다(C-8). `altitude_above_limit`는 설정한 고도 상한을 넘는 계획을 승인 번호 없이 올리지 않는다(C-9). 승인 번호는 운용자 누구나 넣고 감사에 남는다.

