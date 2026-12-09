# Simi Studio 구현 계획

- 이 문서는 Simi Studio를 PR 단위로 만드는 순서다. 단계는 S0부터 S8까지이고 PR은 121개다.
- 무엇을 만드는지는 [`../spec/parts/stu.md`](../spec/parts/stu.md)와 [`../spec/parts/plt.md`](../spec/parts/plt.md)의 GCS·Studio 행이 정한다. 왜 그런 모양인지는 [`../architecture.md`](../architecture.md)와 [`../design/sim-to-real.md`](../design/sim-to-real.md)가 정한다. 형식과 검증 수준은 [`README.md`](README.md)를 따른다.
- Studio는 simi-gcs가 끝난 뒤에 만든다. 공용 crate와 웹 공용 패키지는 simi-gcs 저장소에 있고, Studio는 그것을 태그로 고정해 쓴다.
- PR의 **기능** 칸은 그 PR이 손대는 기능 ID다. 부록 A의 기능 행은 그 기능을 끝내는 PR 하나를 가리킨다. 기능의 일부만 맡는 PR은 부록 B에 적는다.

## 범위와 끝 정의

- Studio는 엔지니어용 제품이다. 작업 공간은 Vehicle, World, Sim, Validation 넷이다.
- Studio에는 기체를 손으로 조종하는 화면이 없다. 사람이 몰 때는 GCS를 쓴다.
- 시뮬 PC는 Ubuntu GPU PC다. GCS는 다른 PC에서 같은 Wi-Fi로 붙는다. 같은 PC 구성은 주소가 루프백인 경우일 뿐이다.
- 처음부터 완성형을 만든다. 실험용 PoC를 두지 않는다. 위험은 단계의 앞자리와 상시 수용 시험으로 다룬다.

### 끝은 세어서 판정한다

Studio가 끝났다는 것은 아래 일곱 가지가 모두 참이라는 뜻이다.

1. 부록 A의 기능 66개(Studio 58, GCS·Studio 8)가 모두 합쳐졌고, 각 PR의 **검증** 칸이 통과했다. 폐기 행(STU-10)은 해당 코드가 없음을 시험이 확인한다.
2. 엔진 동등성 수용 기준이 시뮬 PC의 야간 CI에서 통과한다. 같은 VehicleDesign·월드·시나리오·seed에서 Gazebo와 Isaac Sim의 표준 비행 점검 지표가 합격 기준 안에 든다. PX4 lockstep이 유지된다. 기체 2대 이상이 실시간 배수 0.95 이상으로 돈다. 시뮬 카메라 GSD 확인이 통과한다(S6-06).
3. 두 PC를 Wi-Fi로 짝짓고 동반 컴퓨터를 포함한 시나리오가 통과한다. GCS가 시뮬 기체에 임무를 올리고 날린다. 독립 MAVLink 관찰자가 도착을 확인한다. 동반 페어링과 영상 수신을 GCS API가 되돌려 준다(S1-19).
4. 기준 현장 촬영 한 번으로 만든 월드가 Universal World Package(UWP)만으로 Gazebo에서 뜨고 정확도 보고서와 벤치마크 기록이 나온다. 편집으로 넣은 전선 하나에 시뮬 기체가 부딪친다(S2-16). Gazebo Gaussian 카메라(S2-35)는 R&D 트랙이라 이 끝 정의에 넣지 않는다.
5. 기준 현장 실비행 하나를 재현 비행으로 돌리고 위치·자세·전류·비행 시간 오차가 숫자로 나온다(S4-12).
6. 보정에 쓰지 않은 비행으로 독립 검증한 신뢰 범위 표가 나온다(S5-07).
7. 모델 하나의 시뮬 검증 기록이 GCS 승인 화면에 증빙으로 들어가고(S7-06), 합성 데이터셋이 COCO·YOLO로 나가며 출처가 검증 기록까지 이어진다(S8-04).

### 범위 밖

- 실물 비행 제어기를 시뮬에 물리는 HITL. 필요해지면 엔진 포트에 추가한다.
- 학습 자체. 데이터셋 내보내기까지다(sim-to-real 결정 4).
- 지형·건물이 만드는 국지 바람(CFD).
- 고정익·VTOL 형상. 멀티콥터 X형(quad, hexa, octo)만 한다.
- VV&A 인정 체계. 기관 협의가 정할 일이다.
- 기상청 원자료 API 연동. 약관과 키가 정해지기 전에는 파일 들여오기만 한다.

## 저장소 레이아웃

### simi-studio 저장소

```
simi-studio/
├─ Cargo.toml                 workspace. 공용 crate는 [workspace.dependencies]에서 git 태그로 고정
├─ rust-toolchain.toml        simi-gcs와 같은 판
├─ vendor/simi-gcs/           git submodule. 공용 crate와 같은 태그 커밋. 웹 공용 패키지의 원천
├─ crates/
│  ├─ catalog-edit/           부품 카탈로그 편집. 공용 catalog crate 위의 쓰기 연산
│  ├─ vehicle-model/          기체 설계 계산, VehicleDesign 생성, 엔진 출력기(feature gazebo, ardupilot, isaac)
│  ├─ simi-aero/              대기, 바람, 항력, 지면 효과, 로터 간섭. rlib + cdylib(C ABI)
│  ├─ scenario-api/           Scenario, EnvironmentConditions, WindField, 시나리오 이벤트
│  ├─ validation-api/         ValidationRecord, AcceptanceCriteria, 기록 조회 trait
│  ├─ world/                  월드 저장, 층, 재구성 지휘, 처리 모드, 엔진 레지스트리, 큰 월드 처리, 편집, 바탕, UWP 쓰기
│  ├─ world-export/           시뮬레이터 출력기(gazebo, isaac, airsim 인터페이스). UWP만 읽는다
│  ├─ sim-core/               SimRun 수명주기, 엔진 포트, 컨테이너 런타임, 스케줄러, 시나리오 실행기
│  ├─ sim-host-http/          sim-api 호스트 포트를 GCS 공개 API로 부르는 구현
│  ├─ linkemu/                링크 에뮬레이터 라이브러리(지연, 손실, 대역, 끊김, 거리 모델)
│  ├─ job-proto/              작업 컨테이너 규약(입력 manifest, 진행 줄, 종료 코드)
│  ├─ simi-ulog/              PX4 ULog 읽기
│  └─ validation/             기준, 판정, 검증 기록 저장, 재현 비교, SysID, 신뢰 범위 표, 데이터셋
├─ apps/
│  ├─ simi-studio/            Studio 바이너리. 카탈로그 편집+설계+월드+시뮬+검증
│  ├─ simi-dev/               개발용 올인원. GCS 영역 crate와 Studio 영역 crate를 한 프로세스에
│  └─ simi-linkemu/           슬롯마다 도는 링크 에뮬레이터 바이너리
├─ plugins/
│  ├─ gz-simi-aero/           Gazebo 시스템 플러그인(C++). libsimi_aero를 부르고 힘을 건다
│  └─ gz-simi-truth/          Gazebo 시스템 플러그인(C++). 지상진실과 sim 시각을 UDP로 낸다
├─ isaac/
│  └─ simi_isaac_ext/         Isaac Sim 확장(Python). 엔진 포트 대리, simi-aero ctypes 연결
├─ containers/
│  ├─ gz-world/               PX4 SITL 이미지 위에 Gazebo 플러그인을 얹은 월드 이미지
│  ├─ linkemu/                simi-linkemu 이미지
│  ├─ vcam/                   드론 저장소 sitl/vcam을 같은 커밋으로 묶는 이미지(부록 C-6 전까지)
│  ├─ colmap/                 COLMAP 4.x(CGAL 포함 빌드) + 우리 래스터·진정사영상 단계
│  ├─ openmvs/                OpenMVS 조밀 재구성, 메시 다듬기, 텍스처
│  ├─ 3dgrut/                 3DGRUT Gaussian 학습(첫 엔진)과 USD 산출물
│  ├─ gsplat/                 gsplat Gaussian 학습(기준선과 대체)
│  ├─ gluemap/                GLUEMAP 대체 SfM
│  ├─ citygs2/, gof/, geogs/, topogs/  Gaussian 표면 기하 후보
│  ├─ predictor/              GCS와 같은 `simi-predictor`와 Pi3X ONNX 모델
│  ├─ isaac/                  Isaac Sim + simi_isaac_ext. 고객이 받은 Isaac Sim 이미지를 가리킨다
│  └─ synth/                  합성 데이터 라벨 후처리와 COCO·YOLO 내보내기
├─ web/
│  ├─ pnpm-workspace.yaml     apps/*, packages/*, ../vendor/simi-gcs/web/packages/{ui,map,scene3d,i18n,auth}
│  ├─ apps/studio/            Studio 화면
│  └─ packages/api-{catalog,design,world,sim,validation}/  Studio OpenAPI에서 생성한 클라이언트
├─ parity/
│  ├─ fixtures/               옛 Python 출력 덤프 스크립트와 JSON fixture
│  ├─ e2e/                    Studio 시나리오 e2e(독립 관찰자), 두 PC 시험
│  ├─ engine/                 엔진 동등성 수용 시험
│  ├─ recon/                  재구성 데이터셋 목록(datasets.toml), 보류 분할(split.toml), 벤치마크 하네스(bench/)
│  ├─ check_crate_graph.py    허용 표 밖의 crate 화살표를 실패로
│  └─ check_shared_pin.py     공용 crate 태그와 submodule 커밋이 같은지
├─ packaging/                 .deb, systemd 유닛, 방화벽 규칙, 이미지 목록
└─ docs/decisions/            판단 기록(엔진 브리지, 라이선스 확인)
```

### 공용 crate를 쓰는 법

- 공용 crate는 simi-gcs 저장소에 있다. `simi-wire`, `simi-identity`, `simi-mavlink`, `simi-geo`, `simi-store`, `simi-http`, `cli-sandbox`, `accounts`, `catalog`, `catalog-api`, `design-api`, `world-api`, `sim-api`, `record-api`, `capture-quality`다. 이 목록은 GCS 계획의 "Studio가 기대는 것"과 같다.
- `simi-dev`만 GCS 영역 crate(`ops-*`, `fleet-*`, `assistant`)도 같은 태그로 가져온다.
- Studio는 `Cargo.toml`의 `[workspace.dependencies]`에서 모두 같은 태그로 고정한다.

```toml
[workspace.dependencies]
simi-store = { git = "https://github.com/kiduki77/simi-gcs", tag = "v0.8.3" }
design-api = { git = "https://github.com/kiduki77/simi-gcs", tag = "v0.8.3" }
# 나머지 공용 crate도 같은 tag
```

- 태그는 simi-gcs의 판 태그 `v0.<단계>.<n>`이다(GCS 계획의 저장소 레이아웃). Studio 전용 태그를 따로 두지 않는다. simi-gcs가 공용 crate를 바꾼 PR을 합치고 태그를 달면 Studio는 태그를 올리는 PR 하나로 따라간다.
- 저장소를 건너는 작업(공용 crate와 Studio를 함께 고치는 일)은 로컬 덮어쓰기로 한다.
  - `vendor/simi-gcs`에서 브랜치를 만들고 고친다. simi-gcs 쪽 PR은 GCS 계획의 검사(crate 그래프, 계약 벡터, e2e)를 그대로 지난다.
  - 커밋하지 않는 `.cargo/config.toml`에 `[patch."https://github.com/kiduki77/simi-gcs"]`를 두고 경로를 `vendor/simi-gcs/crates/<이름>`으로 돌린다. 틀은 `.cargo/config.patch.toml.example`로 둔다.
  - simi-gcs PR을 먼저 합치고 태그를 단 뒤, Studio PR에서 태그를 올린다. Studio PR은 `[patch]` 없이 CI를 통과해야 합친다.
- `parity/check_shared_pin.py`가 다음을 실패로 만든다.
  - 공용 crate들의 태그가 서로 다르다.
  - `Cargo.lock`에 공용 crate의 경로 원천이 남아 있다.
  - `vendor/simi-gcs` submodule 커밋이 태그가 가리키는 커밋과 다르다.

### 웹 공용 패키지를 쓰는 법

- 결정은 git submodule이다. `vendor/simi-gcs`를 공용 crate와 같은 태그 커밋에 두고, `web/pnpm-workspace.yaml`이 `../vendor/simi-gcs/web/packages/*` 중 `ui`, `map`, `scene3d`, `i18n`, `auth`를 workspace 패키지로 넣는다.
- GCS 계획은 묶음을 따로 내지 않고 패키지 원천을 태그 커밋의 `web/packages/`에 둔다(G0-07). Studio는 그 원천을 submodule로 쓴다.
- 고른 이유.
  - 판 하나가 하나의 git 태그로 정해진다. cargo 고정과 같은 태그라 Rust와 화면이 다른 판의 공용 코드를 쓰는 일이 없다. `check_shared_pin.py`가 이것을 검사한다.
  - 공용 패키지끼리 `workspace:*`로 서로를 부른다(`auth`가 `ui`와 `i18n`을 쓴다). pnpm git 의존은 하위 폴더 패키지의 `workspace:` 지정자를 풀지 못하고 패키지마다 빌드 단계를 요구한다. 그래서 뺀다.
  - GitHub Packages는 TS 소스를 빌드해 올리는 배포 파이프라인과, 개발 PC·CI마다 읽기 토큰을 요구한다. 혼자 개발하는 지금 얻는 것보다 드는 것이 크다. 그래서 뺀다.
  - 저장소를 건너는 작업에서 submodule은 실제 simi-gcs 작업 사본이다. 웹은 그 자리에서 고치고, cargo `[patch]`도 같은 사본을 가리킨다. Rust와 화면이 같은 미커밋 상태를 본다.
  - 같은 사본이 GCS의 `parity/observer`(Python 독립 관찰자)와 fixture 형식도 준다. Studio e2e가 GCS와 같은 관찰자를 같은 판으로 쓴다.
- 단점과 대응. submodule은 초기화를 잊기 쉽다. `scripts/bootstrap.sh`가 `git submodule update --init`, `pnpm install`, 이미지 목록 확인을 한 번에 한다. CI는 `submodules: true`로 받는다.
- 생성 클라이언트는 Studio가 따로 만든다. `apps/simi-studio`가 내는 OpenAPI 문서에서 `web/packages/api-*`를 만든다. simi-gcs의 `api-*`는 쓰지 않는다. 단 `auth` 패키지 안의 계정 클라이언트는 공용 그대로 쓴다. 계정 API 모양이 두 제품에서 같기 때문이다.

### crate 표

- 의존 규칙은 아키텍처 문서를 따른다. 기반 crate는 영역을 모른다. `*-api`는 기반만 쓴다. 영역 crate는 기반, 자기 영역 crate, 다른 영역의 `*-api`만 쓴다. 여러 영역을 함께 아는 일은 `apps/*` 조립 코드다.
- Studio 저장소에서 `*-api`를 둘 더 만든다. `scenario-api`와 `validation-api`다. 시나리오는 월드·시뮬·검증이 함께 읽고, 검증 기록은 카탈로그·설계·월드가 함께 읽기 때문이다.

| crate | 목적 | 허용 의존 | 만드는 PR |
| --- | --- | --- | --- |
| `catalog-edit` | 부품 쓰기, 버전, 물리 검사, 사진, 카탈로그 판, 스냅샷 내보내기, 신뢰 프로필 | `simi-store`, `catalog`, `catalog-api`, `validation-api` | S0-07 |
| `vehicle-model` | 조합 계산, 사양 저장, VehicleDesign 생성, SimModel, 엔진 출력기, 설정 제안, 보정 프로필 적용 | `simi-store`, `simi-geo`, `catalog-api`, `design-api`, `simi-aero`, `validation-api` | S0-12 |
| `simi-aero` | 대기, 바람장 표본, 항력, 공력 중심 토크, 지면 효과, 로터 간섭, 유입류. C ABI | 외부 수치 crate만(`nalgebra`, `rand_chacha`) | S1-05 |
| `scenario-api` | Scenario, 슬롯, EnvironmentConditions, WindField, ScenarioEvent | `simi-geo`, `design-api`, `world-api` | S1-01 |
| `validation-api` | ValidationRecord, AcceptanceCriteria, FidelityProfile, `ValidationRecords` trait | `simi-geo`, `design-api`, `world-api` | S1-16 |
| `world` | 월드·버전 저장, 층, SDF 가져오기, 공개 바탕, 재구성 지휘, 처리 모드, 엔진 레지스트리, 큰 월드 처리, 사무실 품질 분석, 편집, 왕복, 정확도 보고서, UWP 쓰기와 읽기, 자산 | `simi-geo`, `simi-store`, `world-api`, `record-api`, `capture-quality`, `scenario-api`, `validation-api`, `job-proto` | S2-01 |
| `world-export` | 시뮬레이터 출력기. `WorldExporter` trait, Gazebo, Isaac, AirSim 인터페이스 | `world-api`, `simi-geo`만 | S2-04 |
| `sim-core` | SimRun, 슬롯 포트 계획, 엔진 포트, Gazebo·Isaac 구현, 컨테이너 런타임, 이미지 판, 스케줄러, 시나리오 실행기, 지상진실 수집 | `sim-api`, `design-api`, `world-api`, `scenario-api`, `validation-api`, `vehicle-model`, `world`, `world-export`, `simi-mavlink`, `simi-store`, `simi-geo`, `job-proto` | S1-01 |
| `sim-host-http` | `sim-api` 클라이언트(feature `client`)를 감싸 호스트 포트를 구현한다. mDNS 찾기, 짝짓기, 연결 점검, 시계 왕복, 재접속 | `sim-api`, `simi-identity` | S1-12 |
| `linkemu` | 슬롯 링크 에뮬레이션 모델과 제어 규약 | `simi-mavlink` | S1-07 |
| `job-proto` | 작업 컨테이너 입력 manifest, 진행 JSON 줄, 종료 코드 enum | 없음 | S2-05 |
| `simi-ulog` | ULog 파싱, 주제별 시계열 | 없음 | S3-03 |
| `validation` | 기준 파일, 판정, 기록 저장, 비행 기록 들여오기, 재현 비교, 물리 재현 판정, SysID, 신뢰 범위 표, AI 지표, 데이터셋 | `validation-api`, `design-api`, `world-api`, `scenario-api`, `record-api`, `simi-ulog`, `simi-store`, `simi-geo`, `job-proto` | S1-16 |
| `apps/simi-studio` | 조립. 라우터를 `/api/<영역>/v1`에 붙이고 `/studio/`에 화면을 붙인다 | 위 전부, `accounts`, `simi-http`, `sim-host-http` | S0-03 |
| `apps/simi-dev` | 조립. GCS 영역과 Studio 영역 전부, sim-api 프로세스 안 구현 | 두 저장소의 영역 crate 전부 | S0-05 |
| `apps/simi-linkemu` | 링크 에뮬레이터 바이너리 | `linkemu` | S1-07 |

- 영역별 API 접두어. `/api/catalog/v1`(공용 읽기 + `catalog-edit` 쓰기), `/api/design/v1`(`vehicle-model`), `/api/world/v1`(`world`), `/api/sim/v1`(`sim-core`), `/api/validation/v1`(`validation`), `/api/accounts/v1`(`accounts`).
- `world-export`의 허용 의존은 `world-api`와 `simi-geo`뿐이다. 출력기가 `world` 내부를 읽으면 `check_crate_graph.py`가 실패한다. 장면은 한 번 재구성하고 모든 출력은 UWP만 읽는다는 규칙을 그래프로 지킨다.
- C++와 Python 껍데기(`plugins/*`, `isaac/*`)는 cargo 밖이다. 이들은 `simi-aero`의 C 헤더 `simi_aero.h`와 지상진실 UDP 규약만 안다. 규약 정의는 `sim-core::truth::wire`에 있고, 껍데기 시험이 같은 바이트 벡터를 지난다.

## 핵심 데이터 모양

- 아래는 Rust 타입의 요약이다. 실제 이름과 필드는 각 PR의 **만든다** 칸이 정한다.
- 형식의 주인이 다른 것이 있다. `VehicleDesign`은 simi-gcs `design-api`, `WorldPackage`는 simi-gcs `world-api`가 형식을 정한다. Studio는 그 형식으로 파일을 만들고 읽는다. 형식을 바꾸려면 simi-gcs PR이 먼저다.

### VehicleDesign (design-api, Studio가 만든다)

```rust
// 정확한 정의는 simi-gcs crates/design-api/FORMAT.md다. 파일은 { format, version: 1, design, digest }
struct VehicleDesign {
    id: DesignId, revision: u32,          // 어느 사양의 어느 리비전 문서인가
    name: String,
    airframe: Airframe,                   // { class: multicopter, layout: quad_x | hexa_x | octo_x }
    summary: DesignSummary,               // 이륙 질량, 무게중심, 관성, 호버 전류, 호버 시간
    parts: Vec<BomLine>,                  // PartRef { id, revision } + 그때 값 사본(PartEntry) + 수량
    rotors: Vec<Rotor>,                   // 위치, 방향, 모터·프로펠러 PartRef, 추력·모멘트 상수, 시정수, 호버 동작점
    battery: Option<PartRef>,
    stations: Vec<Station>,               // 탑재 자리. GCS 장착 위치 고르기가 쓴다
    params: ParamBaseline,                // PX4·ArduPilot 파라미터 기준값
    values: Map<String, { value, basis }>,  // 사양 값과 근거 등급(estimated, datasheet, log_calibrated, test_verified)
    environment_baseline: Environment,    // 공기 밀도, 온도
    code: CodeVersion { crate_version, git_sha },
    catalog: Option<ContentHash>,         // 카탈로그 판 내용 해시
}
type VehicleDesignId = ContentHash;       // 파일 digest. 정규 JSON의 sha256. 불변
// GCS 실기체가 가진 참조: VehicleDesignRef { id, revision, content_hash }
```

### Universal World Package (world-api, Studio가 만든다)

- 형식의 주인은 GCS 계획 G4-06이다. 정의는 GCS 계획 "핵심 데이터 모양"의 월드 엔진 형식(`WorldPackageManifest`, `Artifact`, `ArtifactKind`, `LicenseInfo`)이다. Studio는 태그로 쓴다.
- 재구성 한 번의 모든 산출물이 판, 해시, 의존과 함께 실린다. 모든 출력기(`world-export`)와 GCS는 이 패키지만 읽는다.
- 모든 층이 하나의 `WorldFrame`(지리 원점 + 지역 ENU, 단위 m, 축척 1)을 쓰고 층마다 수직 datum을 싣는다. 저장은 WGS84 타원체고, GCS로 가는 지형은 EGM2008, 국내 보고와 검사점 비교는 KNGeoid18이다.
- 시나리오는 GCS가 읽지 않는 불투명 산출물(`ArtifactKind::Scenario`)이다.

### 처리 모드와 엔진 레지스트리 (world)

```rust
enum ProcessingMode { Preview, Standard, HighFidelity, Benchmark }
struct EngineEntry {
    id: EngineId, stage: Stage,           // Sfm | Dense | Mesh | Texture | Gaussian | Surface | Depth | Predictor
    version: String, image: ImageDigest, weights: Vec<WeightRef { name, sha256, license: LicenseInfo }>,
    license: LicenseInfo,                 // 정보. 고르기에 쓰지 않는다
    platforms: Vec<Platform { os, cuda_min, sm: Vec<u32> }>, vram_min_mb: u32,
    gates: Vec<GateId>, admission: Option<BenchmarkRunId>,   // 기본 사슬에 들어온 근거
}
struct SelectionPolicy { mode: ProcessingMode, chain: Vec<EngineId>, fallback_on: Vec<GateFailure> }
struct EngineDecision { stage, tried: Vec<(EngineId, GateOutcome)>, chosen: EngineId }   // 출처에 남는다
```

### Scenario (scenario-api)

```rust
struct Scenario {
    id: ScenarioId, version: u32,
    world: WorldVersionRef,
    slots: Vec<ScenarioSlot>,             // VehicleDesignId, CalibrationRef?, 출발점(지리), 기수, 펌웨어 판, 동반 여부, 카메라 해상도·비트레이트
    environment: EnvironmentConditions,   // 기온, 기압 또는 고도+ISA, 습도, WindField
    mission: Option<MissionRef>,          // Ordered Mission Schema 0.2 파일. 무인 실행용
    events: Vec<TimedEvent>,              // sim 시각 기준
    criteria: Option<CriteriaRef>,        // 합격 기준 id·버전
    gcs_antenna: Option<GeoPoint>,        // C2용
}
enum ScenarioEvent {
    WindChange(WindField), LinkDelay { ms, jitter_ms }, LinkLoss { ratio }, LinkBandwidth { kbps }, LinkOutage { secs },
    GnssError { horizontal_m, vertical_m }, GnssOutage { secs },
    PayloadFault(PayloadFault),           // SdUnreadable | FreezeAfterPhoto | ShutterLoss(ratio) | MediaDrop(ratio)
    BatteryState { soc, internal_r_scale }, TargetPlace(AssetPlacement), TargetMove { id, path },
}
```

### WindField A0~A2 (scenario-api, 계산은 simi-aero)

```rust
enum WindField {
    None,                                  // A0
    Parametric {                           // A1
        mean_speed_mps, from_deg, ref_height_m,
        roughness: Roughness,              // 고정 z0 또는 월드 지표 분류에서
        gusts: Vec<OneMinusCosineGust { start_s, duration_s, peak_mps, from_deg }>,
        turbulence: Option<Dryden { intensity: Light|Moderate|Severe|Custom(sigma), seed: u64 }>,
    },
    Replay {                               // A2
        series: WindSeriesId,              // 실비행 ULog의 기체 바람 추정 시계열 내용 해시
        source: FlightRef,
        altitude_shift: LogLawShift { z0 },
    },
}
```

### SimRun과 SimInstance 상태 기계 (sim-core)

```rust
struct SimRun {
    id: RunId,                             // 시작 요청의 멱등 키
    scenario: ScenarioRef, engine: EngineVersion, firmware: Vec<FirmwareImageRef>,
    companion_image: Option<ImageDigest>,  // 드론 저장소 커밋으로 만든 이미지
    slots: Vec<EngineSlot>,
    mode: Attended { gcs: GcsId } | Unattended,
    state: RunState, degraded: BTreeSet<Degraded>,
}
enum RunState { Preparing, Images, Containers, AwaitHeartbeat, Running, Stopping, Stopped, Failed { stage: Stage, code: RunFailure } }
enum Degraded {
    VideoStartFailed, VideoRelayFailed, CompanionPairingFailed, CameraMountFailed, CpuRendering,
    RealtimeFactorLow { since_sim_ns }, ClockOffsetStale, GcsUnreachable, WifiBaselineMissing,
}
enum RunFailure { ImageMissing, ImageDigestMismatch, CompanionBuildFailed, ContainerStartFailed { role }, HeartbeatTimeout { slot },
    PortInUse { port }, DesignExportFailed, WorldExportFailed, SysidConflict { sysid }, SchedulerRejected { reason } }
```

- 전이는 순수 함수 `fn step(state, event) -> (state, Vec<Effect>)`다. 부수 효과(컨테이너, 링크, GCS 호출)는 `Effect`로만 나온다.
- 시작은 `RunId` 기준 멱등이다. 재기동하면 DB와 컨테이너 라벨을 맞춰 실행 전체를 되살리거나 정리한다.
- HEARTBEAT 기다림은 PX4 180 s, ArduPilot 90 s다(옛 값).

### EngineSlot과 포트 계획

```rust
struct EngineSlot { index: SlotIndex /* 0..=15 */, design: VehicleDesignId, ports: SlotPorts, state: SlotState, attach: AttachState }
struct SlotPorts { mavlink_udp: u16 /* 47100 + 4n */, companion: u16 /* 47101 + 4n */, video_rtsp: u16 /* 47102 + 4n */, reserved: u16 /* 47103 + 4n, 열지 않는다 */ }
enum AttachState { Detached, Attaching, Attached { gcs: GcsId, sysid: u8 }, AttachFailed { code } }
```

| 슬롯 n | MAVLink(UDP) | 동반 | 영상(RTSP) | 예약 |
| --- | --- | --- | --- | --- |
| 0 | 47100 | 47101 | 47102 | 47103 |
| 1 | 47104 | 47105 | 47106 | 47107 |
| n | 47100 + 4n | 47101 + 4n | 47102 + 4n | 47103 + 4n |
| 15 | 47160 | 47161 | 47162 | 47163 |

- 슬롯은 16개(47100~47163)다. 설치기가 이 범위에 방화벽 규칙을 넣는다. 예약 포트는 HITL 같은 다음 포트 자리이고 지금은 열지 않는다.
- 포트는 `SlotPorts::for_index(n)` 하나에서만 나온다. 화면은 서버 값을 받는다.

### 충실도 축 W/A/V/C/S (validation-api)

```rust
struct FidelityProfile { world: Axis<W>, wind: Axis<A>, vehicle: Axis<V>, comms: Axis<C>, sensor: Axis<S> }
struct Axis<L> { level: L, evidence: Vec<Evidence { source, hash }> }
enum W { W0Empty, W1Public, W2Reconstructed, W3Splat }
enum A { A0None, A1Parametric, A2Replay }
enum V { V0Proportional, V1Design, V2Calibrated, V3IndependentlyValidated }
enum C { C0Ideal, C1Scenario, C2Distance }
enum S { S0Fixed, S1DesignSpec, S2Estimated }
```

- 실행 기록과 검증 기록은 이 조합을 늘 싣는다. 결과의 신뢰 범위는 이 조합으로만 말한다.

### RunRecord (sim-core가 쓰고 validation이 읽는다)

```rust
struct RunRecord {
    run: RunId, scenario: ScenarioRef, fidelity: FidelityProfile,
    engine: EngineVersion, firmware: Vec<FirmwareImageRef>, companion_image: Option<ImageDigest>,
    seeds: Seeds { turbulence, scenario },
    clock: Vec<ClockSample { sim_ns, wall_utc, rtf }>,          // 1 s마다
    rtf_excluded: Vec<Interval { from_sim_ns, to_sim_ns }>,     // 0.95 아래 10 s 넘은 구간
    gcs_clock_offset: Vec<OffsetSample { wall_utc, offset_ms, rtt_ms }>, // 붙일 때와 1분마다
    wifi_baseline: Option<WifiBaseline { loss_ratio, latency_ms_p50, latency_ms_p95, throughput_mbps }>,
    truth: BlobRef,                       // 지상진실 시계열
    logs: Vec<ContainerLog { role, blob }>,
    events: Vec<AppliedEvent { sim_ns, event }>,
}
```

### ValidationRecord (validation-api)

- 옛 개발 스크립트의 스키마 v2를 그대로 옮긴다(`dev/sim_verification/verification_record.schema.json`).

```rust
struct ValidationRecord {
    id: RecordId, kind: Implementation | Empirical | Application | EngineCompare | Replay | PhysicsReplay | AiModel | WorldAccuracy,
    subject: Subject,                     // 설계 해시, 보정 프로필 판, 월드 버전, 모델 digest
    metric: MetricId, value: Option<f64>, unit,
    reference: Option<ReferenceData { source, hash }>,
    criteria: CriteriaRef { id, version }, status: Pass | Fail | NoReferenceData | Inconclusive,
    engine: Option<EngineVersion>, timestep_s, seed,
    fidelity: FidelityProfile, scope: ConditionRange, limitations: Vec<String>,
    data_use: Calibration | Validation,   // 데이터 분리 규칙
}
```

### CalibrationSet (vehicle-model 저장, validation이 만든다)

```rust
struct CalibrationProfile {
    id: CalibrationId, version: u32, target: VehicleSerial | PayloadInstance,
    base_design: VehicleDesignId,
    overrides: Vec<ParamOverride { key: SimParamKey, value, unit, ci95: Option<(f64, f64)> }>,
    evidence: Evidence { flights: Vec<FlightRef>, method: SysId | PhysicsReplay | Bench | Manual, period },
    scope: ConditionRange, proposed_by: SysIdRunId?, confirmed_by: AccountId,
}
struct DataSplitLedger { entries: BTreeMap<FlightRef, DataUse> } // 한 비행은 보정 또는 검증 하나에만
```

### TrustRangeTable (validation)

```rust
struct TrustRow {
    subject: (VehicleDesignId, Option<CalibrationRef>), world: WorldVersionRef, fidelity: FidelityProfile,
    condition: ConditionRange,            // 예: 풍속 0~6 m/s, 고도 30~60 m
    metric: PositionError | AttitudeError | FlightTimeError | CurrentError,
    statistic: P95 | Mean | Relative, bound: f64,
    holdout_flights: u32, seeds_per_flight: u32,
    records: Vec<RecordId>, status: Established | InsufficientData,
}
```

### Job (sim-core 스케줄러)

```rust
struct Job {
    id: JobId, class: JobClass,           // Realtime > Unattended > Reconstruction > SplatTraining > SyntheticData
    estimate: ResourceEstimate { gpu_mem_mb, gpu_util_pct, cpu_cores, ram_mb },
    steps: Vec<StepId>, state: Queued | Admitted | Running { step } | Yielding { step } | Done | Failed { code } | Cancelled,
}
```

- 실시간 실행(GCS에 붙음)이 언제나 먼저다. 실시간 실행이 시작되면 다른 작업은 멈추지 않는다. 동시 수를 줄이고 다음 단계 시작을 미룬다.
- 시작 전에 어림한 자원으로 실시간 배수 0.95를 지키지 못할 조합을 미리 알린다.

## 시험 체계

| 종류 | 무엇을 | 어디서 | 언제 |
| --- | --- | --- | --- |
| 단위 | 순수 계산, 상태 기계 전이, 직렬화, 오류 enum | 각 crate `tests/` | 모든 PR, Ubuntu와 Windows |
| Python fixture | 옛 Python 출력과 허용오차 비교. 조합 계산, 질량 특성, Gazebo SDF, PX4 airframe, 비행 점검 판정, 물리 검사 | `parity/fixtures/` | 계산 PR |
| 해석식 fixture | `simi-aero`의 바람·항력·지면 효과·간섭을 해석식과 비교. C ABI와 C++ 껍데기도 같은 벡터 | `crates/simi-aero/fixtures/`, `plugins/*/test/` | 공력 PR |
| 엔진 동등성 | 표준 비행 점검 지표, lockstep, 기체 2대 RTF ≥ 0.95, GSD 확인. Isaac Sim 전에는 Gazebo 단독 | `parity/engine/` | 시뮬 PC 야간, 엔진·출력기 판이 바뀌는 PR |
| 시나리오 e2e | Studio API로 실행을 몰고, 기체가 실제로 그랬는지는 슬롯에 따로 붙인 독립 MAVLink 관찰자와 지상진실로 본다. skip은 실패 | `parity/e2e/` | 운용 PR, 시뮬 PC |
| 두 PC 시험 | 시뮬 PC와 GCS PC를 같은 Wi-Fi에 두고 짝짓기, 연결 점검, 붙이기, 동반, 영상, 임무 | `parity/e2e/two_pc/` | 자체 호스트 러너 두 대, 야간과 S1 이후 운용 PR |
| 재구성 정확도와 벤치마크 | 기준 데이터셋(`kr_skku_library`, `public_eurosdr_rpas`, `public_pistachio_oblique`, `survey_archive_01`, 정해지면 `reference_site_v1`)으로 재구성하고, 보류 사진·검사점·카메라 잔차·시간·VRAM을 이전 기록과 비교(S2-33) | `parity/recon/` | 재구성 PR, 주 1회. Ubuntu 네이티브와 WSL2 |
| 재현 비교 | 들여온 실비행으로 재현하고 오차 지표를 이전 결과와 비교. 회귀면 실패 | `parity/e2e/replay/` | S4 이후 검증 PR |

- fixture 덤프 스크립트는 옛 저장소를 읽기만 한다. `DXSKY_OLD=<old/dx-sky_gcs>`를 받아 옛 함수를 부르고 JSON을 `parity/fixtures/<이름>/`에 쓴다. 덤프 결과는 저장소에 넣고, 스크립트는 다시 돌릴 수 있다.
- 독립 관찰자는 simi-gcs의 `parity/observer/observer.py`(pymavlink)를 submodule에서 그대로 쓴다. 슬롯 linkemu의 관찰자 출구에 따로 붙는다. 시험 대상 코드(sim-core 시나리오 실행기, `simi-mavlink`)와 코드를 나누지 않아야 독립이다.
- 안전·계약 PR(`docs/architecture.md` 부록 A 15·20, 서명·인증, 서비스 토큰, 짝짓기)은 독립 검토 에이전트 하나가 diff를 읽는다.

### CI 행렬

| 작업 | Ubuntu 24.04 (GitHub) | Windows (GitHub) | 시뮬 PC (자체 호스트, GPU) | 두 PC (자체 호스트 쌍) |
| --- | --- | --- | --- | --- |
| `cargo fmt --check`, `clippy -D warnings`, `cargo test` | 예 | 예. `simi-dev`와 Windows에서 도는 crate | | |
| crate 그래프, 공용 고정 검사 | 예 | | | |
| 웹 `tsc`, lint, 단위 시험, 빌드 | 예 | 예. Studio 화면은 Windows 브라우저에서 열린다 | | |
| C++ 플러그인 빌드와 fixture | 예(CPU) | | 예 | |
| fixture 비교 | 예 | | | |
| 시나리오 e2e, 엔진 동등성 | | | 예 | |
| 재구성 정확도 | | | 예 | |
| 두 PC 시험 | | | | 예 |

- Studio 서버 자체는 Ubuntu에서만 빌드·시험한다. 시뮬 PC가 Ubuntu이기 때문이다. Windows CI는 `simi-dev`와 화면을 본다. `simi-dev`는 Windows에서 Docker Desktop을 쓰고 CPU 렌더링이면 `CpuRendering` degraded를 띄운다.

## 화면 앱 구조

- 앱은 `web/apps/studio` 하나다. `simi-studio`가 `/studio/`에 정적 파일로 붙인다. 엔지니어는 시뮬 PC, 자기 노트북, GCS PC 어느 브라우저로든 연다.
- 공용 패키지. `ui`(디자인 토큰, 공용 부품), `map`(OpenLayers, 범위 고르기, 출발점), `scene3d`(three.js 공용 장면), `i18n`(한국어·영어), `auth`(로그인, 세션, 401·4401 처리)를 submodule에서 쓴다.
- 서버 상태는 생성 클라이언트와 TanStack Query로 받는다. 실행 이벤트는 `/api/sim/v1/events` WS의 생성 스키마 메시지로 받는다. 화면은 계산하지 않는다. 문턱 판정과 비교 값도 서버가 준다.

| 작업 공간 | 경로 | 내용 |
| --- | --- | --- |
| Vehicle | `/studio/vehicle/parts`, `/parts/:id`, `/specs`, `/specs/:id`, `/specs/:id/compose`, `/specs/:id/sim-model`, `/specs/:id/credibility`, `/calibration` | 부품, 사양, 부품 조합과 3D, 시뮬 모델 반영 표, 신뢰 정보, 보정 프로필 |
| World | `/studio/world`, `/world/new`, `/world/:id/v/:ver`, `/world/:id/edit`, `/world/scenarios/:id`, `/world/assets` | 월드 목록, 촬영으로 만들기와 진행, 정확도 보고서, 편집, 시나리오·환경·바람, 자산 |
| Sim | `/studio/sim/runs`, `/sim/runs/:id`, `/sim/queue`, `/sim/gcs` | 실행 시작, 실행 상세와 실행 보기, 대기열, 연결된 GCS와 연결 점검 |
| Validation | `/studio/validation/records`, `/validation/replay`, `/validation/replay/:flight`, `/validation/trust`, `/validation/ai`, `/validation/datasets`, `/validation/benchmarks` | 검증 기록, 비행 기록 들여오기와 재현, 신뢰 범위 표, AI 검증, 합성 데이터, 벤치마크 |

- 실행 보기(`/sim/runs/:id`)는 같은 화면에서 실시간과 다시 보기를 한다. 3D 장면, 지상진실과 보고 위치 겹치기, 시뮬 카메라 영상, 바람장 단면, 이벤트 시간표가 한 화면이다.
- 계정 화면(로그인, 첫 관리자, 가입, 사용자 관리, 비밀번호)은 `auth` 패키지 부품을 그대로 쓴다.

## 배치

### 시뮬 PC 설치

- OS는 Ubuntu 24.04 LTS다.
- GPU 드라이버는 NVIDIA 독점 드라이버를 Isaac Sim이 지원하는 판 줄기로 고정한다. 판은 S6-01이 근거와 함께 정하고, 그 전에는 Gazebo와 COLMAP이 쓰는 CUDA 판에 맞춘다. NVIDIA Container Toolkit을 넣는다.
- 컨테이너는 Docker Engine이다. `simi-studio`는 `/var/run/docker.sock`으로 Docker Engine API를 부른다(`bollard`).
- 검증 기계는 i7 13세대, RTX 5070 12 GB, RAM 64 GB다. RTX 4060 8 GB에서도 어떤 크기의 작업이든 OOM 없이 끝나야 한다. 오래 걸려도 된다(사용자 2026-12-09).
- 검증 OS는 Ubuntu 24.04 네이티브와 Windows 11 + WSL2 Ubuntu 24.04 둘 다다(사용자 2026-12-09). 두 환경 모두 Docker Engine + NVIDIA Container Toolkit을 쓰고 설치 스크립트 하나가 맡는다. WSL2는 Windows 쪽 NVIDIA 드라이버만 쓰고 WSL 안에는 CUDA 툴킷(WSL-Ubuntu 판)만 넣는다. 데이터와 작업 폴더는 WSL ext4 안에 둔다. `.wslconfig` 메모리 값을 정한다. Docker Desktop은 Benchmark 모드에서 쓰지 않는다.
- 모든 CUDA 이미지는 CUDA 12.8 이상, PyTorch 2.7 이상이고 `sm_120`(Blackwell)을 포함해 빌드한다.
- 설치본은 `simi-studio_<판>_amd64.deb`다.
  - `/usr/bin/simi-studio`, `/usr/bin/simi-linkemu`
  - systemd 유닛 `simi-studio.service`. 사용자 `simi`, `docker` 그룹, `AmbientCapabilities=CAP_NET_BIND_SERVICE`로 80번에서 듣는다. 화면 주소는 `http://<시뮬 PC>/studio/`다.
  - 데이터는 `/var/lib/simi-studio/`다. `studio.db`(SQLite WAL), `blobs/sha256/`, `runs/<run_id>/`, `worlds/`, `jobs/`.
  - 설정은 `/etc/simi-studio/studio.toml`이다.
  - 이미지 묶음 `/usr/share/simi-studio/images/*.tar.gz`와 `images.toml`(판, 태그, sha256, 이미지 ID). 첫 기동 때 sha256을 확인하고 `docker load`한다.
- 방화벽. postinst가 ufw 규칙을 넣는다. GCS PC 쪽 8443 규칙은 GCS 설치기가 넣는다. 80/tcp, 47100:47163/udp, 47100:47163/tcp를 사설 대역에서만 연다. mDNS 5353/udp도 연다.
- 첫 관리자는 화면에서 만든다. 다른 PC 브라우저에서 만들 때는 설치 토큰(`/var/lib/simi-studio/install-token`)이 필요하다(PLT-02).

### Studio가 GCS를 찾고 짝짓는 법

1. GCS 관리자가 GCS에서 "시뮬 PC 연결"을 누르면 10자 일회용 코드(`XXXXX-XXXXX`)가 뜬다.
2. Studio Sim > 연결된 GCS 화면이 mDNS로 `_simi-gcs._tcp`를 찾아 목록을 보인다. 엔지니어가 고르고 코드를 넣는다. mDNS가 막힌 망은 주소를 직접 넣는다.
3. Studio가 GCS의 제품 사이 TLS 리스너(8443)에 붙는다. 이 리스너는 시뮬 붙이기와 짝짓기 연산만 받는다(GCS 계획). 처음 연결은 인증서를 검증하지 않고 지문만 받는다. 코드로 양쪽 지문을 묶는 증명을 주고받는다(드론 페어링과 같은 scrypt 코드 증명). 맞으면 GCS가 서비스 토큰을 발급한다.
4. Studio는 GCS 신원(인증서 지문), 토큰, 마지막 주소를 저장한다. 이후 연결은 지문 고정 TLS다. IP가 바뀌면 mDNS로 다시 찾는다.
5. 짝지을 때와 실행 시작 전마다 연결 점검을 한다(S1-13).

- Studio도 `_simi-studio._tcp`를 광고한다. GCS의 "Studio 열기"가 이 주소로 간다.

## S0. Studio 골격

### 목표

- simi-studio 저장소를 세우고 공용 crate와 웹 공용 패키지를 태그로 묶는다.
- `simi-studio`와 `simi-dev` 바이너리가 뜨고 로그인된다.
- 카탈로그 편집과 기체 설계(`vehicle-model`)를 끝낸다. 엔진 출력기(Gazebo SDF, PX4 airframe, ArduPilot 파라미터)가 Python fixture와 맞는다.

### 끝 조건

- `simi-studio`를 깨끗한 Ubuntu에서 띄우고, 첫 관리자를 만들고, 다른 계정이 가입하고 승인받아 로그인한다.
- Vehicle 작업 공간에서 부품을 만들고 고치고 버전을 비교하고 사진을 붙인다. 카탈로그 스냅샷을 내보내 GCS가 들여온다.
- 부품 조합으로 사양을 저장하면 VehicleDesign 파일이 생기고, 그 설계의 Gazebo SDF·PX4 airframe이 Python fixture와 허용오차 안에서 같다.
- 조합 계산 응답이 Python fixture와 허용오차 안에서 같다.

### 만드는 crate와 화면

- crate. `catalog-edit`, `vehicle-model`, `apps/simi-studio`, `apps/simi-dev`. simi-gcs 쪽 `catalog` 항목표 변경 하나.
- 화면. Studio 앱 틀, 계정, Vehicle > 부품, Vehicle > 기체 설계(사양, 부품 조합, 3D, 시뮬 모델 탭).

### 위험

- 조합 계산과 SDF 생성은 옛 Python에 세부 규칙이 많다. fixture를 먼저 뜨고 그다음 옮긴다(S0-12의 덤프 도구가 앞자리다).
- 공용 `catalog`의 항목표를 바꾸는 일은 저장소를 건넌다. S0-06이 `[patch]` 흐름을 처음 쓰는 PR이라 그 흐름의 결함이 여기서 드러난다.

#### S0-01 simi-studio 저장소와 workspace, 공용 고정

- **기능.** 없음(기반).
- **의존.** 없음. GCS 계획의 공용 crate 태그 릴리스가 있어야 한다.
- **만든다.**
  - 저장소 `kiduki77/simi-studio`, `Cargo.toml` workspace, `rust-toolchain.toml`(simi-gcs와 같은 판), `[workspace.dependencies]`에 공용 crate 전부를 simi-gcs 판 태그 `v0.<단계>.<n>` 하나로.
  - `vendor/simi-gcs` submodule을 같은 태그 커밋에. `.cargo/config.patch.toml.example`, `.gitignore`에 `.cargo/config.toml`.
  - `parity/check_crate_graph.py`. `cargo metadata`를 읽고 위 crate 표의 허용 의존 밖 화살표를 실패로 낸다. 표는 `parity/crate_graph.toml` 데이터다.
  - `parity/check_shared_pin.py`. 공용 crate 태그 일치, `Cargo.lock`에 경로 원천 없음, submodule 커밋과 태그 커밋 일치.
  - `scripts/bootstrap.sh`. submodule 초기화, `pnpm install`, `images.toml` 확인.
  - CI `.github/workflows/ci.yml`. Ubuntu·Windows에서 fmt, clippy, test, 두 검사. `submodules: true`.
- **검증.** 모든 PR 수준. `check_crate_graph`에 금지 화살표를 넣은 가짜 crate로 실패하는지 보는 자체 시험 `parity/tests/test_check_crate_graph.py`. 태그를 하나만 바꾼 `Cargo.toml`로 `check_shared_pin` 실패 시험.
- **끝.** 빈 workspace가 두 OS CI에서 초록이고, 공용 crate 하나를 다른 태그로 바꾸면 CI가 빨갛다.

#### S0-02 web monorepo와 Studio 앱 틀

- **기능.** 없음(기반).
- **의존.** S0-01.
- **만든다.**
  - `web/pnpm-workspace.yaml`(apps/*, packages/*, submodule의 `ui`, `map`, `scene3d`, `i18n`, `auth`), `web/apps/studio`(Vite, React 18, TS).
  - 앱 틀. 머리띠, 작업 공간 탭 Vehicle·World·Sim·Validation, 라우터, 빈 화면, i18n 키 `studio.*` 한국어·영어.
  - API 생성 파이프라인. `apps/simi-studio`가 `simi-studio openapi --out web/openapi/studio.json`으로 OpenAPI를 쓰고, `pnpm gen:api`가 영역별 `web/packages/api-{catalog,design,world,sim,validation}`을 openapi-typescript로 만든다. CI가 생성물이 최신인지 확인한다.
- **검증.** 화면 PR 수준. `tsc`, lint, `vitest`의 라우팅 시험 `app_shell.test.tsx`(탭 네 개가 각 경로로 간다).
- **끝.** `pnpm --filter studio build`가 두 OS에서 되고, 생성물이 낡으면 CI가 실패한다.

#### S0-03 simi-studio 바이너리 조립과 계정

- **기능.** PLT-01, PLT-02, PLT-03, PLT-04, PLT-05, PLT-08, STU-10(폐기 확인).
- **의존.** S0-01. GCS 계획의 `accounts` crate와 `simi-http`(오류 봉투, 라우트 등록, Origin 검사, OpenAPI 조립).
- **만든다.**
  - `apps/simi-studio/src/main.rs`. 하위 명령 `serve`, `openapi`, `reset-password <id>`, `version`.
  - `serve`는 `simi-store`로 `/var/lib/simi-studio/studio.db`를 연다. 못 열면 기동 실패로 끝낸다. "저장소 없음" 상태는 없다(STU-10).
  - `accounts` 라우터를 `/api/accounts/v1`에 붙인다. 쿠키 하나 세션, Origin 검사, 시도 제한, 첫 관리자(로컬 요청 또는 설치 토큰), 가입 신청과 승인, 역할·재설정·삭제, 비밀번호 변경 강제. 제품 바이너리는 환경 변수 시드 관리자를 만들지 않는다.
  - `reset-password`는 SQLite에 `busy_timeout`을 걸고 직접 쓴다. 서버는 30 s 재확인으로 반영한다.
  - 라우트는 `simi-http`의 등록 규칙(감사 분류, 인증 방식 필수)으로 붙인다. 정적 파일을 `/studio/`에, OpenAPI 조각을 합친 문서를 `/api/openapi.json`에. `tracing` JSON Lines 로그 `logs/studio.jsonl`.
  - 설정 `StudioConfig`(`/etc/simi-studio/studio.toml`). 듣는 주소, 데이터 폴더, 이미지 목록 경로, VWorld 키.
- **검증.** 안전·계약 PR 수준(인증). `apps/simi-studio/tests/accounts_wiring.rs`. 첫 관리자 원격 선점 거부, 설치 토큰으로 생성, 동시 생성 하나만 성공, 강제 변경 중 403 `password_change_required`, `reset-password` 뒤 30 s 안에 기존 세션 끊김, DB 경로가 쓰기 불가면 기동 실패 코드. 독립 검토 에이전트.
- **끝.** `simi-studio serve`가 뜨고 curl로 첫 관리자 생성과 로그인이 되며, `simi-studio reset-password admin`이 서버 실행 중에 동작한다.

#### S0-04 Studio 앱 계정 화면과 오류 표시

- **기능.** PLT-01, PLT-02, PLT-03, PLT-04, PLT-05, PLT-40.
- **의존.** S0-02, S0-03.
- **만든다.**
  - `auth` 패키지의 로그인, 첫 관리자, 가입, 비밀번호 변경 필수 화면을 Studio 앱에 붙인다. 머리띠 계정 메뉴와 사용자 관리 창.
  - 오류 표시. 생성 클라이언트의 영역별 닫힌 오류 enum을 `ui`의 공용 오류 부품으로 보인다. `studio_error_catalog.ts`가 모든 오류 코드를 덮는지 타입 검사(`satisfies Record<ErrorCode, MessageKey>`)로 본다. 재시도는 5xx와 네트워크만.
  - 401과 WS close 4401은 `auth`가 받아 로그인으로 보낸다.
- **검증.** 화면 PR 수준. `vitest`의 `error_catalog_covers_all_codes`, `login_redirect_on_401`. 단계 끝 시연에서 가입·승인 흐름.
- **끝.** 브라우저에서 첫 관리자 생성, 가입 신청, 승인, 로그인, 비밀번호 변경이 Studio 앱 안에서 된다.

#### S0-05 simi-dev 바이너리

- **기능.** 없음(기반).
- **의존.** S0-03.
- **만든다.**
  - `apps/simi-dev`. GCS 영역 crate(운용, 플릿, 카탈로그, 도우미)와 Studio 영역 crate를 한 프로세스에 담는다. 화면은 GCS 앱과 Studio 앱을 둘 다 붙인다(`/gcs/`, `/studio/`). 포트 8000.
  - 개발용 시드 관리자는 여기에서만 허용한다(`SIMI_DEV_ADMIN_PASSWORD`).
  - `sim-api` 호스트 포트의 프로세스 안 구현 자리 `apps/simi-dev/src/sim_host.rs`. 지금은 GCS 링크 관리자와 등록부를 직접 부르는 빈 구현이고 S1-14가 채운다.
- **검증.** 모든 PR 수준. `apps/simi-dev/tests/boot.rs`. 두 앱 정적 파일과 두 묶음 라우터가 함께 뜬다. Windows CI에서도 돈다.
- **끝.** Windows 개발 PC에서 `simi-dev`가 뜨고 GCS 앱과 Studio 앱을 같은 로그인으로 오간다.

#### S0-06 부품 항목표와 항공전자 종류 (simi-gcs 저장소)

- **기능.** STU-01, STU-08.
- **의존.** S0-01. GCS 계획의 `catalog` crate.
- **만든다.** simi-gcs 저장소에 내는 PR이다. 저장소 건너기 흐름(`[patch]`)으로 Studio에서 먼저 확인한다.
  - `catalog::kinds::PartKind` 닫힌 enum에 `FlightController`, `Gnss`, `Radio`, `CompanionComputer`를 더한다. 항목은 질량, 치수, 장착 위치, 평균 전력, 최대 전력.
  - `catalog::fields::FieldSpec { key, ty, unit, range, choices, label_key, help_key, evidence_required }`. 항목표 전체를 이 표 하나에서 만들고 OpenAPI에 종류별 입력 타입으로 낸다.
  - `mesh_asset_id`에 glTF 외형 파일 참조를 실제로 둔다(`MeshAssetRef { blob, bbox }`). 질량·관성·충돌 계산은 치수로 한다.
  - simi-gcs 태그 릴리스 뒤 Studio의 공용 태그를 올린다.
- **검증.** 계약 PR 수준. simi-gcs 쪽 `catalog::fields::tests::every_kind_has_units_and_labels`, `new_kinds_round_trip`. Studio 쪽 생성 클라이언트에 새 종류 타입이 생기는지 `tsc`. 독립 검토 에이전트(공용 crate 변경).
- **끝.** 공용 태그가 올라가고, Studio 생성 클라이언트가 13개 종류의 입력 타입을 가진다.

#### S0-07 부품 쓰기, 조회, 버전, 물리 검사

- **기능.** STU-02, STU-03, STU-04.
- **의존.** S0-03, S0-06.
- **만든다.**
  - `crates/catalog-edit`. `CatalogEditor` 서비스와 라우터.
  - 연산. `POST /api/catalog/v1/parts`(종류, 제조사, 모델명, 값과 근거), `PATCH /parts/{id}/name`(충돌은 `part_name_taken`), `POST /parts/{id}/archive`, `DELETE /parts/{id}`(참조가 없을 때만 지운다. 참조가 있으면 `part_referenced`로 거절하고 화면이 보관을 권한다), `POST /parts/{id}/versions`(`base_version` 낙관적 잠금, 낡으면 409 `part_outdated`), `POST /parts/check-draft`(저장 없이 물리 검사), `POST /parts/resolve`(여러 `PartRef`를 한 번에 푼다).
  - 참조 판정 `PartReferences` trait. 사양 버전(`vehicle-model`), 보정 프로필, 스냅샷 내보내기 기록이 참조자로 등록한다.
  - 물리 일관성 검사 `physical::check(kind, values) -> Vec<Finding { level: Error|Warning|Unverified, items }>`와 프로펠러 계수 어림. 버전 저장 때 한 번 계산해 함께 저장한다.
  - 오류 enum `CatalogEditError { InvalidPart { items }, PartNameTaken, PartCatalogReadOnly, PartNotFound, PartOutdated, PartReferenced }`.
- **검증.** 계산 PR 수준. `parity/fixtures/dump_physical_checks.py`가 옛 `physical_consistency_checks.py` 출력을 뜨고 `catalog_edit::tests::physical_checks_match_python`이 비교한다. 단위 시험 `rename_conflict`, `referenced_part_archives_not_deletes`, `outdated_base_version_409`, `resolve_many_refs_one_query`.
- **끝.** API로 부품을 만들고 버전을 올리고 보관하며, 물리 검사 결과가 옛 Python과 같다.

#### S0-08 부품 사진

- **기능.** STU-06.
- **의존.** S0-07.
- **만든다.**
  - `catalog_edit::photos`. jpeg·png·webp, 부품당 최대 8장, 장당 10 MB. 원본과 썸네일, 대표 사진. 메타데이터는 SQLite, 파일은 `var/part-photos/`.
  - 연산 `GET/POST /api/catalog/v1/parts/{id}/photos`, `PUT/DELETE /photos/{photo_id}`, `GET /photos/{photo_id}/file`, `GET /photos/{photo_id}/thumbnail`, `POST /photos/{photo_id}/primary`. 카탈로그 부품은 실려 온 사진만 쓴다.
  - 화면 `PartPhotoPanel`(올리기, 바꾸기, 지우기, 대표 정하기).
- **검증.** 모든 PR 수준. `photos::tests::ninth_photo_rejected`, `oversize_rejected`, `catalog_part_read_only`. 화면 단위 시험.
- **끝.** 부품 상세에서 사진 8장을 다루고 9장째가 막힌다.

#### S0-09 카탈로그 판 묶음, 적재, 전환

- **기능.** STU-05.
- **의존.** S0-07.
- **만든다.**
  - `catalog_edit::bundle::CatalogBundle { version, content_hash, parts, photos }`. 판 번호와 내용 해시가 있는 묶음 파일이다.
  - 기본 판은 GCS의 첫 카탈로그와 같은 원천(옛 저장소의 부품 데이터 JSON 12개, 사진 168장)을 한 번 변환해 만든다(`tools/build_default_bundle.py`). 두 제품의 기본 판 내용 해시가 같아야 한다. 원천 데이터를 쓰는 것이지 옛 설치본을 옮기는 일이 아니다.
  - 기동 때 멱등 적재. 같은 종류·제조사·모델명의 사용자 부품이 가린 카탈로그 항목은 적재 요약 `LoadSummary { added, unchanged, shadowed: Vec<PartId> }`과 목록 필터 `shadowed=true`로 보인다.
  - 새 판 들여오기 `POST /api/catalog/v1/bundles`. 부품 버전은 `from_bundle: CatalogBundleId`를 적는다.
  - 전환 `POST /parts/{id}/switch-to-catalog`. 옛 사용자 부품은 참조가 있으면 보관한다.
- **검증.** 모든 PR 수준. `bundle::tests::load_is_idempotent`, `shadowed_listed`, `switch_archives_referenced_user_part`, `bundle_hash_stable`.
- **끝.** 기본 판이 적재되고, 같은 판을 두 번 들여와도 변화가 없으며, 가려진 항목이 목록 필터로 보인다.

#### S0-10 카탈로그 스냅샷 내보내기

- **기능.** STU-09.
- **의존.** S0-08, S0-09.
- **만든다.**
  - `catalog_edit::snapshot::export() -> CatalogSnapshot`. 형식은 `catalog-api`의 스냅샷 형식이다(카탈로그 판, 사용자 부품 전 버전, 사진, 내용 해시).
  - 연산 `POST /api/catalog/v1/snapshots`(만들기), `GET /snapshots/{hash}/file`(내려받기). USB로 옮길 파일 하나다.
  - 들여오기 미리보기는 GCS 쪽 기능이다. Studio는 같은 형식의 `snapshot::preview(file)`를 시험용으로만 둔다.
- **검증.** 계약 PR 수준. `snapshot::tests::round_trip_through_catalog_api`, `hash_covers_photos`. GCS 계획의 카탈로그 스냅샷 들여오기로 실제 GCS가 Studio 파일을 미리보기하고 추가만 하는지 `parity/e2e/catalog_snapshot_to_gcs.rs`로 확인한다.
- **끝.** Studio에서 만든 카메라 부품이 스냅샷 파일로 GCS에 들어가고, GCS의 기존 `PartRef` 값은 그대로다.

#### S0-11 Vehicle 부품 화면

- **기능.** STU-02, STU-03, STU-04.
- **의존.** S0-04, S0-07, S0-08.
- **만든다.**
  - 화면 `/studio/vehicle/parts`(종류·출처·보관·가림 필터, 최신 버전 요약, 물리 검사 배지), `/parts/:id`(값 편집, 이름 변경, 보관, 버전 이력, 두 버전 값 비교, 이 버전을 쓴 사양 버전 역참조, 사진 패널). 역참조는 `PartReferences`로 그린다. 사양 저장소(S0-14)가 합쳐지기 전에는 빈 목록이다.
  - 입력 중 초안 검사. 입력이 멈추면 `check-draft`를 불러 칸 옆에 결과를 보인다.
  - 항목표에서 입력 칸을 그린다. 범위, 단위, 선택지 사본을 화면에 두지 않는다.
- **검증.** 화면 PR 수준. `vitest` `PartForm renders from FieldSpec`, `version_diff`. 단계 끝 시연.
- **끝.** 엔지니어가 부품 하나를 만들고 값을 고쳐 두 버전을 비교하고, 참조된 부품은 지우기 대신 보관된다.

#### S0-12 vehicle-model 질량 특성과 fixture 덤프

- **기능.** STU-13.
- **의존.** S0-01.
- **만든다.**
  - `parity/fixtures/dump_vehicle_model.py`. 옛 `vehicle_spec_composition`, `sim_vehicle_model`의 공개 함수를 대표 조합 20개(`dev/sim_benchmark/vehicles.json` 기체 포함)로 불러 JSON으로 쓴다. 질량, 무게중심, 관성 텐서, 로터 동작점, 호버 할당, 호버 전류, 간격·겹침, 시야 가림, 추정 범위, SDF, airframe.
  - `crates/vehicle-model`. 순수 계산 모듈 `mass::{MassProperties, compose}`, `geometry::RotorLayout`(X형 quad·hexa·octo).
  - 입력 타입 `Composition { frame, motors, propellers, battery, esc, rotor_overrides, accessories: Vec<_> /* 최대 16 */, payloads, manual }`.
- **검증.** 계산 PR 수준. `vehicle_model::tests::mass_properties_match_python`(무게중심 1 mm, 관성 1e-6 kg·m² 허용).
- **끝.** fixture 20개가 저장소에 있고 질량 특성 비교가 통과한다.

#### S0-13 vehicle-model 추진계, 호버 할당, 조합 계산 응답

- **기능.** STU-13.
- **의존.** S0-12.
- **만든다.**
  - `propulsion::operating_point`, `hover::allocate`(모멘트 균형), `power::hover_current`(항공전자·동반 컴퓨터 부품을 고르면 그 전력, 고르지 않으면 지금 어림값과 `estimated` 표시), `clearance::check`(프로펠러 간격·겹침), `fov::occlusion`, `uncertainty::sample(seed)`.
  - 환경 입력 `EnvironmentConditions`는 이 단계에서 기본값 하나(지금 상수 밀도)를 받는다. S3-01이 계산식을 바꾼다.
  - 응답 `CompositionPreview`. 화면에 보일 모든 값을 싣는다. 추력/무게비, 무게중심 비율, 이전 버전 대비 차이, 문턱 판정 `Threshold { metric, value, limit, verdict }`.
  - 연산 `POST /api/design/v1/compositions/preview`.
- **검증.** 계산 PR 수준. `propulsion_matches_python`, `hover_allocation_matches_python`, `current_matches_python`(상대 0.5%), `unselected_avionics_equals_legacy`.
- **끝.** 같은 조합의 미리보기 응답이 옛 Python과 허용오차 안에서 같고 문턱 판정이 응답에 있다.

#### S0-14 기체 사양 저장소

- **기능.** STU-11, STU-12.
- **의존.** S0-13.
- **만든다.**
  - `vehicle_model::specs`. 표 `vehicle_specs`, `vehicle_spec_versions`. 값 사양(프레임, 팔 길이, 질량, 관성, 최대 회전수, 추력, 배터리, 기동 제한, 항력, 치수, 값마다 근거 등급)과 부품 조합 사양 두 모양을 `SpecSource::{Values, Parts}`로.
  - 연산 `GET /api/design/v1/specs`(최신 버전 요약 한 번에. 출처, 시뮬 모델 가능 여부, 마지막 점검 결과 자리), `GET /specs/{id}`, `POST /specs`, `POST /specs/{id}/versions`(`base_version` 409), `PATCH /specs/{id}/name`, `POST /specs/{id}/archive`.
  - 오류는 구조로만 `InvalidVehicleSpec { items: Vec<ItemKey> }`. 로터 값이 없으면 x500 상수를 쓰지 않는다(이슈 #729).
  - 참조된 사양(시뮬 실행, 검증 기록, 실기체 배정 사본)은 지우지 않는다.
- **검증.** 모든 PR 수준. `specs::tests::list_has_latest_summary_no_n_plus_one`, `values_spec_without_rotor_values_rejected`, `archive_keeps_referenced`.
- **끝.** API로 값 사양을 만들고 버전을 올리며 목록이 질의 한 번으로 요약을 준다.

#### S0-15 VehicleDesign 문서와 부품 조합 저장

- **기능.** STU-16, STU-14.
- **의존.** S0-14. GCS 계획의 `design-api` VehicleDesign 형식.
- **만든다.**
  - `vehicle_model::design::build(spec_version) -> VehicleDesign`. 사양 값, 부품표(`PartRef`와 그때 값 사본), 로터 계산값, 환경 기준값, 계산 코드 판, 카탈로그 판. 정규 JSON 해시가 ID다. 사양 버전을 저장할 때마다 만든다.
  - 부품 조합 저장 `POST /api/design/v1/specs/from-parts`, `POST /specs/{id}/versions/from-parts`. 충돌하면 `SlotConflict { slot, theirs, mine }` 목록을 돌려준다. 화면이 슬롯 단위로 고른다.
  - 파일 연산 `GET /api/design/v1/designs/{hash}/file`, `POST /designs/import`(해시를 다시 계산해 맞지 않으면 거부).
- **검증.** 계약 PR 수준. `design::tests::id_is_canonical_hash`, `import_rejects_tampered`, `same_spec_same_hash`, `slot_conflict_lists_slots`. GCS 계획의 설계 연결(FLT-16)이 Studio 파일을 받는지 `parity/e2e/design_file_to_gcs.rs`.
- **끝.** 부품 조합 사양을 저장하면 VehicleDesign 파일이 생기고 GCS가 그 파일을 실기체에 배정한다.

#### S0-16 SimModel과 Gazebo SDF, PX4 airframe 출력기

- **기능.** STU-17.
- **의존.** S0-15.
- **만든다.**
  - `vehicle_model::sim::SimModel { body, rotors, sensors, limits, battery, payloads }`. 값마다 `Provenance::{Design, Estimated, EngineDefault}`. 엔진 출력기는 이것만 읽는다.
  - `exporters::gazebo`(feature `gazebo`). `model.sdf`(SDF 1.9). 본체 질량·관성·무게중심, 로터별 위치·방향·추력 상수·모멘트 상수·시정수, 몸체 항력, 짐벌 카메라 화각. 센서 세트와 노이즈는 설계의 센서 사양에서 오고, 없으면 엔진 기본과 `EngineDefault` 표시.
  - `exporters::px4`. airframe(`param set-default`), 파라미터 목록. 자세 이득 x500 비례 어림은 `Estimated`로 표시한다(이슈 #728).
  - 반영 표 `Reflection { key, value, provenance, unreflected_reason }`과 생성물 내려받기 `GET /api/design/v1/designs/{hash}/sim-model`, `/sim-model/{engine}/files`.
- **검증.** 계산 PR 수준. `parity/fixtures/sdf/*.json`, `airframe/*.json`과 비교하는 `gazebo_sdf_matches_python`(XML 정규화 뒤 수치 1e-6 상대), `px4_airframe_matches_python`. 옛 `tests/fleet/test_sim_model_consistency.py`의 판정을 `sim_model_consistency`로 옮긴다.
- **끝.** fixture 기체 20개의 SDF와 airframe이 옛 생성물과 같고 반영 표가 API로 나온다.

#### S0-17 ArduPilot 파라미터 출력기와 실기체 설정 제안

- **기능.** STU-20, STU-36.
- **의존.** S0-16.
- **만든다.**
  - `exporters::ardupilot`(feature `ardupilot`). ArduPilot SITL 파라미터(`FRAME_CLASS`, `FRAME_TYPE`, 모터 위치, 배터리, 기동 제한)를 SimModel에서 만든다. 설계 기반 ArduPilot 시뮬의 바탕이다.
  - `proposal::from_design(design, firmware) -> ParamProposal { items: Vec<{ name, value, reason, source }> }`. 실기체에 뜻이 있는 값만(PX4 `CA_ROTORn_*`, 호버 추력, 배터리 셀 수·용량, 기동 제한). `SIM_*`와 시뮬 이득 보정은 뺀다.
  - 연산 `GET /api/design/v1/designs/{hash}/param-proposal?firmware=px4|ardupilot`. 파일로도 내보낸다. 적용은 GCS 설정 마법사가 한다.
- **검증.** 계산 PR 수준. `ardupilot_params_for_quad_hexa_octo`(SITL 기동은 S1-19가 본다), `proposal_excludes_sim_only`. GCS 계획의 설정 제안 적용이 파일을 나란히 보이는지 `parity/e2e/param_proposal_to_gcs.rs`.
- **끝.** 같은 설계에서 PX4와 ArduPilot 파라미터가 나오고, 제안 파일이 GCS 설정 마법사에 뜬다.

#### S0-18 사양 목록과 값 편집 화면

- **기능.** STU-11, STU-12.
- **의존.** S0-04, S0-14, S0-15.
- **만든다.**
  - 화면 `/studio/vehicle/specs`(이름, 최신 버전, 프레임, 질량, 시뮬 모델 가능 여부, 마지막 점검), `/specs/:id`(값 편집 `SpecValuesForm`, 근거 등급 고르기, 버전 이력, 이름 변경, 보관, VehicleDesign 내려받기).
  - 409는 값 단위 병합 화면으로 보인다. 오류 문장은 `InvalidVehicleSpec.items`로 i18n이 만든다.
- **검증.** 화면 PR 수준. `vitest` `spec_values_form_merge_on_conflict`.
- **끝.** 값 사양을 화면에서 만들고 고치며 충돌을 병합한다.

#### S0-19 부품 조합 편집기와 시뮬 모델 탭 화면

- **기능.** STU-13, STU-14.
- **의존.** S0-11, S0-16, S0-18.
- **만든다.**
  - 화면 `/specs/:id/compose`. 슬롯별 부품 고르기(부속 여러 개, 항공전자·동반 컴퓨터 포함), 미리보기 패널(서버 응답 그대로), 3D 조립(`scene3d`, glTF 외형이 있으면 쓰고 없으면 치수 도형), 슬롯 단위 충돌 해결.
  - 화면 `/specs/:id/sim-model`. 반영 표, 생성물 내려받기(SDF, airframe, ArduPilot 파라미터, 설정 제안).
- **검증.** 화면 PR 수준. `vitest` `compose_sends_all_accessories`, `slot_conflict_picker`. 단계 끝 시연(부품 조합 저장, 3D, 생성물 내려받기).
- **끝.** 부품 조합으로 사양을 저장하고 같은 화면에서 SDF와 airframe을 내려받는다.

## S1. 엔진 포트, Gazebo, simi-aero, 링크 에뮬레이터, 두 PC 짝짓기, 자원 스케줄러

### 목표

- 엔진 포트를 두 엔진 전제로 정하고 Gazebo를 첫 구현으로 만든다.
- `simi-aero`를 Rust 라이브러리 하나로 만들고 Gazebo가 C ABI로 부른다. 설계 계산도 같은 함수를 부른다.
- 시뮬 PC와 GCS PC를 Wi-Fi로 짝짓고, 시뮬 기체를 실기체와 똑같이 GCS에 붙인다. 동반 컴퓨터와 영상이 함께 간다.
- 시뮬 PC의 모든 GPU·CPU 작업이 대기열 하나를 지난다.

### 끝 조건

- Wi-Fi 너머 GCS가 동반 포함 시뮬 기체를 운용한다. 임무를 올리고 날리고, 영상을 보고, 동반 페어링이 된다(S1-19 `two_pc_companion_mission`).
- 표준 비행 점검이 대기열에서 무인으로 돈다.
- Gazebo 단독 엔진 수용 기준 셋(lockstep 유지, 기체 2대 실시간 배수 0.95 이상, 표준 비행 점검 지표 합격)이 시뮬 PC 야간 CI에서 통과한다. GSD 확인은 S4-07에서 더한다.
- `simi-aero` fixture가 Rust, C ABI, C++ 플러그인 세 곳에서 같은 벡터로 통과한다.

### 만드는 crate와 화면

- crate. `sim-core`, `scenario-api`(최소판), `simi-aero`, `linkemu`, `apps/simi-linkemu`, `sim-host-http`, `validation-api`, `validation`(비행 점검 판정).
- C++. `plugins/gz-simi-aero`, `plugins/gz-simi-truth`. 이미지. `containers/gz-world`, `containers/linkemu`, `containers/vcam`.
- 화면. Sim > 실행 시작·목록·상세·로그, Sim > 연결된 GCS, Sim > 대기열.

### 위험

- PX4 lockstep과 플러그인의 매 스텝 힘 계산이 실시간 배수를 깎을 수 있다. S1-06이 스텝당 시간을 재고, S1-19가 기체 2대 RTF를 상시 시험으로 건다.
- 공유기 클라이언트 격리, Windows 공용 네트워크, 방화벽은 사람이 원인을 알기 어렵다. 연결 점검(S1-13)이 원인별 코드를 내야 끝이다.
- 동반 컨테이너를 LAN에 여는 것은 옛 코드가 막던 구성이다. 드론 쪽에 고칠 일이 있는지 S1-09에서 확인하고 부록 C-7에 적는다.
- 지금 드론 SW(`dx-sky_drone`)의 동반 이미지를 그대로 쓴다. 드론 wire 계약은 바이트 단위로 지금 그대로이고, Studio는 그 계약을 바꾸지 않는다.

#### S1-01 sim-core 데이터, 상태 기계, 엔진 포트

- **기능.** STU-29, STU-38.
- **의존.** S0-15.
- **만든다.**
  - `crates/scenario-api` 최소판. `Scenario { world, slots, environment, mission, events: vec![] }`, `ScenarioSlot`. 이벤트와 바람은 S3에서 채운다.
  - `crates/sim-core`. `run::{SimRun, RunState, RunEvent, Effect, Degraded, RunFailure}`와 순수 전이 `run::step`. `slot::{EngineSlot, SlotPorts::for_index, SlotState, AttachState}`.
  - 저장 표 `sim_runs`, `sim_slots`, `sim_run_events`(전이 기록).
  - 엔진 포트 `engine::Engine` trait. `load(design_files, world_files)`, `spawn(slot)`, `remove(slot)`, `clock() -> ClockMode::Lockstep`, `sensor_routes(slot) -> SensorRoutes`, `truth() -> TruthStream`, `events() -> EngineEvents`, `aero_binding() -> AeroBinding`, `labels(slot, LabelKinds)`. 같은 trait을 Gazebo와 Isaac Sim이 구현한다.
  - 시험용 `engine::fake::FakeEngine`.
- **검증.** 모든 PR 수준. `run::tests` 전이표 시험(모든 상태×이벤트 쌍을 표에서 돌린다), `slot_ports_formula`(n=0..15), `start_is_idempotent_by_run_id`, `failure_carries_stage`.
- **끝.** 가짜 엔진으로 SimRun이 준비부터 정지까지 전이하고, 포트가 47100 + 4n 규칙 하나에서만 나온다.

#### S1-02 컨테이너 런타임과 이미지 판 목록

- **기능.** STU-36.
- **의존.** S1-01.
- **만든다.**
  - `sim_core::runtime::DockerRuntime`(`bollard`). 컨테이너 생성·시작·정지·제거, 이벤트 구독, 로그 스트림, GPU 요청(`DeviceRequest`), 메모리 상한. 라벨은 구조체 `RunLabels { run_id, slot, role }`를 JSON 하나로 싣는다. 쉼표로 쪼개지 않는다.
  - `sim_core::images::ImageCatalog`(`images.toml`). 항목 `{ kind: Px4Sitl|ArduPilotSitl|GzWorld|LinkEmu|Vcam|Companion, version, tag, sha256, image_id, patches }`. 첫 항목은 PX4 1.17.0 + Gazebo Jetty SITL 이미지(옛 `dx-sky-gcs-px4-sitl:1.17.0-8`와 같은 구성)와 ArduPilot SITL 이미지.
  - 시뮬 PC 자체 호스트 러너. 설정 절차 `docs/runbooks/sim-pc-runner.md`(Ubuntu 24.04, NVIDIA 드라이버, Container Toolkit, Docker, 러너 라벨 `sim-pc`)와 워크플로 `.github/workflows/sim-pc.yml`. 이후 운용 PR의 e2e가 이 러너에서 돈다.
  - 이미지 준비 단계. 없으면 묶음 파일을 sha256 확인 뒤 `docker load`. 이미지가 없다고 시작을 거절하지 않고 `Images` 상태로 넣는다.
  - 실행에 펌웨어 종류와 판을 기록한다. 시작 선택지에 판 목록을 낸다.
- **검증.** 모든 PR 수준. `runtime::tests`는 시뮬 PC CI에서 실제 Docker로 `labels_round_trip`, `event_subscription_sees_exit`. `images::tests::digest_mismatch_fails`.
- **끝.** 시뮬 PC에서 이미지 묶음을 확인하고 싣고, 실행 기록에 펌웨어 판이 남는다.

#### S1-03 Gazebo 엔진 구현

- **기능.** STU-38.
- **의존.** S1-02, S0-16.
- **만든다.**
  - `containers/gz-world/Dockerfile`. PX4 SITL 이미지 위에 `libSimiAeroSystem.so`, `libSimiTruthSystem.so`, `libsimi_aero.so`를 얹는다(플러그인은 S1-04·S1-06에서 채우고, 여기서는 빈 자리).
  - `sim_core::engine::gazebo::GazeboEngine`. 월드 컨테이너 하나(실행마다), 슬롯마다 PX4 컨테이너(`PX4_GZ_STANDALONE=1`, 같은 `GZ_PARTITION`). 설계의 `model.sdf`와 airframe을 슬롯 볼륨에 넣는다. 월드는 S2 전까지 내장 `empty`다.
  - 기체 생성·제거는 `gz service /world/<w>/create`의 응답 메시지(`gz.msgs.Boolean`)를 판정한다. 출력 문자열을 읽지 않는다. 판정은 월드 컨테이너 안의 작은 도구 `simi-gz-ctl`(C++, `plugins/gz-simi-truth`와 같은 CMake 프로젝트)가 JSON으로 돌려준다.
  - lockstep. PX4와 Gazebo가 lockstep으로 돈다. Wi-Fi 지연은 물리에 닿지 않는다.
  - CPU 렌더링으로 떨어지면 `Degraded::CpuRendering`.
- **검증.** 운용 PR 수준. `parity/e2e/gazebo_single_slot.rs`. 오케스트레이터(S1-08) 전이라 시험이 `GazeboEngine`을 직접 부른다. linkemu(S1-07) 전이라 관찰자는 PX4 컨테이너의 두 번째 MAVLink UDP 출구에 바로 붙는다. 슬롯 하나를 띄우고 독립 관찰자가 HEARTBEAT와 GLOBAL_POSITION_INT를 받고, 이륙 명령 뒤 고도가 오른다.
- **끝.** 시뮬 PC에서 Gazebo 월드와 PX4 기체 하나가 lockstep으로 뜨고 관찰자가 이륙을 본다.

#### S1-04 지상진실 플러그인과 실시간 배수

- **기능.** STU-41.
- **의존.** S1-03.
- **만든다.**
  - `plugins/gz-simi-truth`. Gazebo 시스템 플러그인 `SimiTruthSystem`. `PostUpdate`마다(설정 주기, 기본 50 Hz) 기체·짐벌 링크·탐지 대상의 실제 자세, sim 시각, 벽시계를 UDP로 낸다.
  - 규약 `sim_core::truth::wire::TruthFrame`(리틀 엔디언 고정 길이, 판 번호 머리). 바이트 벡터 `crates/sim-core/fixtures/truth_frames.bin`을 C++ 시험과 Rust 시험이 함께 쓴다.
  - `sim_core::truth::Collector`. 받은 프레임을 실행 폴더 `runs/<id>/truth.bin`에 쓰고 구독자에게 낸다.
  - 플러그인은 `containers/gz-world`의 빌드 단계에서 PX4 이미지에 든 Gazebo Jetty 개발 헤더로 빌드한다. CI의 C++ 작업은 같은 Dockerfile 빌드 단계를 돈다. 로컬 개발도 같은 단계를 `scripts/build_plugins.sh`로 부른다.
  - `sim_core::rtf::Monitor`. 1 s 창마다 RTF를 계산한다. 0.95 아래가 10 s를 넘으면 `Degraded::RealtimeFactorLow`를 띄우고 구간을 기록한다. 무인 실행은 배수에 묶이지 않고 두 시계를 적는다.
- **검증.** 운용 PR 수준. 플러그인 `ctest`의 `truth_frame_bytes_match_fixture`. `rtf::tests::low_for_10s_raises_degraded`, `short_dip_does_not`. e2e `truth_matches_observer_position`(지상진실과 관찰자 위치 차이가 EKF 오차 범위 안).
- **끝.** 실행 폴더에 지상진실이 두 시계로 쌓이고, 일부러 CPU를 묶으면 degraded가 뜬다.

#### S1-05 simi-aero 공력 모델

- **기능.** STU-18.
- **의존.** S0-13.
- **만든다.**
  - `crates/simi-aero`. 모듈 `atmosphere`(ISA, 기온·기압·습도로 밀도), `wind::sample(field, point, t) -> Vec3`(이 PR은 균일풍과 A0만. A1·A2는 S3), `drag`(방향별 투영 면적·항력 계수·공력 중심으로 힘과 토크), `ground_effect`(로터별 지면 높이로 Cheeseman-Bennett), `interference`(이웃 로터 간격·겹침 손실 계수, 겹침 없으면 1), `inflow`(상대 공기속도에 따른 추력·토크·전류 보정).
  - 진입 함수 `step(&AeroState, &AeroParams) -> AeroOutput { body_force, body_torque, rotor_scale: [f64; 8] }`. 순수, 할당 없음.
  - 공력 중심과 투영 면적은 `vehicle-model`이 부품 조합에서 추정해 `AeroParams`로 넘기고 `Estimated`로 표시한다(이슈 #813).
  - `vehicle-model`의 호버 전류와 몸체 항력이 이 함수를 부른다. 겹침 없고 지면 효과 없는 고도에서는 S0-13 결과와 같다.
- **검증.** 계산 PR 수준. 해석식 fixture `crates/simi-aero/fixtures/*.json`(지면 효과 z/R = 0.5, 1, 2, 4, 항력 축별, 간섭 겹침 0·10·20%). `aero::tests::matches_analytic`. 회귀 `vehicle_model::tests::preview_unchanged_without_ground_effect`. 결과를 `Implementation` 검증 기록 형식으로 남기는 것은 S4-01 뒤 자동이 된다.
- **끝.** 해석식 fixture 전부 통과, 설계 계산 결과는 기본 조건에서 그대로.

#### S1-06 simi-aero C ABI와 Gazebo 플러그인

- **기능.** STU-18.
- **의존.** S1-04, S1-05.
- **만든다.**
  - `simi-aero` feature `capi`. `crate-type = ["rlib", "cdylib"]`, `cbindgen`으로 `include/simi_aero.h`. 함수 `simi_aero_abi_version()`, `simi_aero_new(params_json) -> *mut Ctx`, `simi_aero_step(ctx, *const State, *mut Output) -> i32`, `simi_aero_set_wind(ctx, field_json)`, `simi_aero_free(ctx)`. 패닉은 경계에서 잡아 오류 코드로 바꾼다.
  - `plugins/gz-simi-aero`. `SimiAeroSystem`(`ISystemConfigure`, `ISystemPreUpdate`). 링크 자세·속도·로터 각속도·로터 지면 높이(레이캐스트)를 모아 `simi_aero_step`을 부르고, 몸체에 렌치를 걸고, 로터 추력 배율을 모터 모델에 넘긴다. 파라미터는 SimModel에서 만든 `aero.json`.
  - Gazebo SDF 출력기가 이 플러그인을 넣는다. 기본 `WindEffects`는 쓰지 않는다.
  - 스텝당 시간 측정을 플러그인 통계로 낸다.
- **검증.** 계산 PR 수준. C ABI 시험 `capi_matches_rust`(같은 fixture), 플러그인 `ctest` `plugin_wrench_matches_fixture`(가짜 ECM으로 한 스텝). e2e `hover_current_with_ground_effect`(저고도 호버 전류가 고고도보다 낮다). 스텝당 시간 p99를 시험 출력에 남긴다.
- **끝.** 같은 fixture가 Rust, C ABI, C++에서 통과하고 Gazebo 기체에 `simi-aero` 힘이 걸린다.

#### S1-07 링크 에뮬레이터

- **기능.** STU-26.
- **의존.** S1-01.
- **만든다.**
  - `crates/linkemu`. 모델 `LinkModel { delay_ms, jitter_ms, loss_ratio, bandwidth_kbps, outage: Option<Interval> }`과 큐 `Shaper`. 기본은 이상적(C0).
  - `apps/simi-linkemu`. 슬롯마다 하나. 바깥 UDP 47100 + 4n(GCS 쪽)과 안쪽 PX4의 GCS MAVLink 인스턴스(슬롯 네트워크 안 UDP 14550)를 잇는다. PX4가 다른 GCS 주소로 직접 내보내지 않도록 시작 스크립트가 MAVLink 대상을 linkemu로 고정한다(드론 벤치가 겪은 이중 링크 사고를 막는다). GCS 주소는 처음 받은 패킷으로 배운다. 바이트는 바꾸지 않는다. HEARTBEAT 수신 시각과 방향별 통계를 낸다.
  - 제어 규약. 컨테이너 안 유닉스 소켓의 JSON 줄 `{"set": LinkModel}`, `{"stats": {}}`. sim-core가 시나리오 이벤트로 부른다.
  - 무인 실행용 두 번째 바깥 출구. 시나리오 실행기가 GCS 역할로 붙는 컨테이너 내부 포트다. 실행기는 자기 실행의 이 포트에만 보낸다.
  - 관찰자 출구. 시험 때만 여는 읽기 전용 내부 포트다. GCS 계획의 독립 관찰자(`parity/observer`)가 여기에 붙는다. 이 출구로 들어온 패킷은 PX4로 보내지 않는다.
  - `containers/linkemu/Dockerfile`. 옛 mavp2p 사이드카 자리를 대신한다.
- **검증.** 모든 PR 수준. `linkemu::tests::loss_ratio_statistics`(10만 패킷, 손실 30%에서 ±1%), `delay_applied`, `outage_drops_all`, `bytes_unchanged`. e2e `gcs_link_loss_seen_by_observer`.
- **끝.** 슬롯 링크에 손실·지연·끊김을 걸 수 있고 MAVLink 바이트는 그대로 지난다.

#### S1-08 SimRun 오케스트레이터

- **기능.** STU-29.
- **의존.** S1-03, S1-07.
- **만든다.**
  - 입장 포트 `Admission` trait. S1-15 전까지는 언제나 들이는 구현이고, S1-15가 스케줄러로 바꾼다.
  - `sim_core::orchestrator::Orchestrator`. `run::step`의 `Effect`를 실행한다. 준비(입력 확인, 포트 할당, 스케줄러 입장) → 이미지 → 컨테이너(월드, 슬롯별 PX4·linkemu) → HEARTBEAT 대기(`simi-mavlink`로 linkemu 내부 포트 구독, PX4 180 s, ArduPilot 90 s) → 실행 → 정지 중 → 정지. 기동 중 정지는 되돌린다.
  - 재기동 맞추기 `reconcile()`. DB와 컨테이너 라벨을 비교해 실행 전체를 되살리거나 정리한다. 항목은 `ReconcileStep` 표에 등록한다. 이 PR은 출발점, 모델, 컨테이너를 넣고, 뒤 PR이 영상·카메라 등록(S1-10)과 붙이기(S1-14)를 같은 표에 더한다.
  - 연산 `POST /api/sim/v1/runs`(멱등 키 `run_id`, 202), `POST /runs/{id}/stop`, `GET /runs`, `GET /runs/{id}`, `GET /runs/{id}/logs/{role}`. WS `/api/sim/v1/events`(상태 전이, 단계 진행, degraded 항목, 생성 스키마).
  - GCS 없이도 돈다. GCS가 없으면 붙이지 않고 시나리오만 돈다.
- **검증.** 운용 PR 수준. e2e `start_stop_cycle`, `stop_during_containers_rolls_back`, `restart_studio_reconciles_running_run`(Studio 프로세스를 죽였다 살려도 관찰자가 본 기체가 같은 위치에서 계속 난다), `heartbeat_timeout_fails_with_code`.
- **끝.** API로 실행을 시작·정지하고, Studio 재기동 뒤에도 실행이 그대로 이어진다.

#### S1-09 시뮬 동반 컨테이너

- **기능.** STU-31.
- **의존.** S1-08. GCS 계획의 시뮬 기체 붙이기 API(동반 페어링 연산).
- **만든다.**
  - `sim_core::companion`. 동반 이미지는 드론 저장소 커밋 하나에서 온다. `images.toml`의 `Companion` 항목이 드론 커밋과 sha256을 고정한다. `tools/build_companion_image.sh <commit>`이 드론 저장소의 `dev/build_sim_companion_image.py`를 그 커밋에서 돌려 `dx-sky-drone-<판>-sim-companion-amd64-gpu.tar.gz`와 manifest를 만든다. 드론 릴리스가 같은 파일을 서명해 내면 그것을 받는다. 어느 쪽이든 sha256 확인 뒤 싣는다. 커밋 태그 이미지만 쓰고, 밀린 커밋 이미지는 지운다.
  - 슬롯 동반 컨테이너. 포트 47101 + 4n을 LAN에 연다. GCS 주소와 슬롯 MAVLink 경로를 환경 변수로 넣는다. 영상 relay도 이 컨테이너가 한다.
  - 페어링은 GCS가 한다. Studio는 호스트 포트 `pair_companion`을 부르고 결과 코드만 받는다. 다시 시도는 멱등이다. 같은 실행의 동반은 같은 장치로 맞추고, 신원이 바뀌었으면 옛 장치를 먼저 해제한다(GCS 쪽 규칙).
  - 실패는 `Degraded::CompanionPairingFailed`.
- **검증.** 운용 PR 수준. e2e `companion_pairs_across_lan`(두 PC 러너에서 GCS 장치 목록에 시뮬 동반이 나타난다), `retry_pair_is_idempotent`. 드론 wire 계약은 GCS의 계약 벡터가 이미 지키므로 Studio는 바이트를 만지지 않는다.
- **끝.** 다른 PC의 GCS가 시뮬 동반 컴퓨터와 실기체와 같은 길로 페어링한다.

#### S1-10 시뮬 카메라, 짐벌, 영상 경로

- **기능.** STU-33.
- **의존.** S1-09.
- **만든다.**
  - `containers/vcam`. 드론 저장소 `sitl/vcam`(gzcam, gzjoint, vsiyi)을 동반 이미지와 같은 커밋으로 묶는다(부록 C-6 전까지 Studio가 만든다).
  - 짐벌 Level 2. `vehicle-model`이 설계의 장착 위치·방향, 등록 무게로 짐벌 링크 질량·관성, 축별 토크 한계, 2차 응답과 지연을 SDF에 넣는다(이슈 #802).
  - 영상. GCS가 시뮬 PC의 47102 + 4n에서 RTSP로 당긴다. 슬롯마다 해상도와 비트레이트를 고른다(기본 720p). 경로는 호스트 포트 `register_video_relay`, 시뮬 카메라 탑재 등록은 `mount_sim_camera`로 알린다. 실패는 degraded.
- **검증.** 운용 PR 수준. e2e `video_pulled_by_gcs`(GCS API가 스트림 수신을 되돌려 준다), `gimbal_command_reaches_joint`(GCS 짐벌 명령 뒤 지상진실의 짐벌각이 목표 ±1°).
- **끝.** GCS 영상 카드에 시뮬 카메라가 나오고 짐벌 명령이 지상진실에서 확인된다.

#### S1-11 공유 월드 슬롯

- **기능.** STU-32.
- **의존.** S1-08.
- **만든다.**
  - 공간 구분을 없앤다. 실행 하나에 슬롯 N개다. 독립 공간은 슬롯 하나짜리 실행이다.
  - 연산 `POST /api/sim/v1/runs/{id}/slots`, `DELETE /runs/{id}/slots/{n}`. 실행 중 더하고 빼는 것은 슬롯 변경이다.
  - 출발점 검사 `spawn::validate(slots, world) -> Vec<SpawnIssue>`. 간격 3 m 이상, 원점 2 km 이내, 지면 높이에 붙임. 서버 한 곳에서 하고 화면은 결과만 보인다.
  - PX4만 같은 월드에 여럿 둔다. ArduPilot은 엔진 제약(같은 월드 1 ms 물리)이 풀릴 때까지 슬롯 하나다.
- **검증.** 운용 PR 수준. e2e `two_slots_collide`(두 기체를 같은 점으로 보내면 지상진실에 접촉이 남는다), `add_slot_while_running`. 단위 `spawn_too_close_rejected`.
- **끝.** 실행 중 기체를 더하고 빼며 기체끼리 보이고 부딪친다.

#### S1-12 GCS 짝짓기

- **기능.** STU-49.
- **의존.** S0-03. GCS 계획의 서비스 토큰, 짝짓기 코드 발급과 교환, mDNS 광고.
- **만든다.**
  - `crates/sim-host-http`. `GcsDirectory`(mDNS `_simi-gcs._tcp` 찾기, `mdns-sd`), `pair(address, code) -> PairedGcs { gcs_id: CertFingerprint, token, last_address }`. GCS의 제품 사이 TLS 리스너 8443에 붙는다. 처음 연결은 지문만 받고, 코드로 양쪽 지문을 묶는 scrypt 증명(`simi-identity` 페어링 함수)을 주고받는다. 코드는 기체 짝짓기와 같은 10자 Crockford base32(50비트)다. 입력은 `simi-identity` `PairingCode::parse`로 읽는다. 대소문자와 구분선을 가리지 않고 O는 0, I와 L은 1로 읽는다. 맞으면 토큰을 받는다.
  - 저장 표 `paired_gcs`. 토큰은 Studio DB에 암호화해 둔다(`simi-identity` 봉투, 키는 `/var/lib/simi-studio/keys`).
  - 이후 연결은 지문 고정 TLS(`simi-identity` pin verifier). IP가 바뀌면 mDNS로 다시 찾는다.
  - Studio 광고 `_simi-studio._tcp`(GCS의 "Studio 열기"용).
  - 두 PC 러너. 설정 절차 `docs/runbooks/two-pc-runners.md`(시뮬 PC 러너 `sim-pc`, Windows GCS PC 러너 `gcs-pc`에 simi-gcs 설치본, 같은 공유기, 시험용 GCS 관리자 계정)와 워크플로 `.github/workflows/two-pc.yml`(야간과 수동).
  - 연산 `GET /api/sim/v1/gcs/discovered`, `POST /api/sim/v1/gcs/pair`, `GET /gcs`, `DELETE /gcs/{id}`.
- **검증.** 안전·계약 PR 수준. `pairing::tests::wrong_code_rejected`, `fingerprint_mismatch_rejected`, `token_never_logged`(로그 출력 검사). 두 PC 러너 `pair_with_real_gcs`. 독립 검토 에이전트.
- **끝.** Studio가 같은 망의 GCS를 찾아 코드 하나로 짝짓고, 토큰을 복사하는 단계가 없다.

#### S1-13 연결 점검, Wi-Fi 기준값, 시계 차이

- **기능.** STU-49.
- **의존.** S1-07, S1-12. GCS 계획의 연결 점검 응답 API와 시계 왕복 API.
- **만든다.**
  - `sim_host_http::check::run(gcs, slot_plan) -> ConnectionReport`. 연결마다 양쪽 확인. Studio가 시험 슬롯의 linkemu로 HEARTBEAT를 내고 GCS가 "47100에서 받았다"를 API로 되돌린다. 동반 포트와 RTSP 포트도 같은 방식이다.
  - 원인 분류 `CheckCause { ClientIsolation, WindowsPublicNetwork, FirewallRuleMissing, GcsUnreachable, PortInUse }`. 둘 다 공유기에 닿는데 서로 안 닿으면 클라이언트 격리, GCS가 보고한 네트워크 프로필이 공용이면 공용 네트워크, 시뮬 PC ufw 규칙이 없으면 방화벽.
  - Wi-Fi 기준값 `WifiBaseline`(손실, 지연 p50·p95, 처리량). 처리량으로 동시 영상 수를 미리 경고한다.
  - 시계 차이. 붙일 때와 1분마다 왕복 시각 교환(NTP 식 4시각)으로 차이와 RTT를 재서 실행 기록에 남긴다. 5분 넘게 못 재면 `Degraded::ClockOffsetStale`.
  - 짝지을 때와 실행 시작 전에 돈다. 연산 `POST /api/sim/v1/gcs/{id}/check`.
- **검증.** 안전·계약 PR 수준. 단위 `classify_cause` 표 시험. 두 PC 러너 `check_reports_ok`, `firewall_missing_detected`(러너가 ufw 규칙을 잠시 지운다).
- **끝.** 막힌 원인이 코드로 나오고, 정상 망에서는 기준값과 시계 차이가 실행 기록에 남는다.

#### S1-14 GCS에 시뮬 기체 붙이기

- **기능.** STU-34.
- **의존.** S1-09, S1-10, S1-13. GCS 계획의 시뮬 기체 붙이기 API, 시뮬 기체 표시.
- **만든다.**
  - `sim_host_http::GcsHostPort`가 `sim-api`의 `SimHostPort` trait을 구현한다. HTTP 호출은 `sim-api` feature `client`를 쓰고, 이 crate는 지문 고정 TLS, 재시도, 재접속, 멱등 키를 더한다. sysid 할당과 라이브 링크 충돌 검사, 링크 열기·닫기(UDP, 시뮬 PC 주소의 47100 + 4n), 동반 페어링, 시뮬 카메라 등록, 영상 시작, relay 경로 등록, 등록부 정리.
  - `apps/simi-dev/src/sim_host.rs`가 같은 trait을 프로세스 안에서 구현한다.
  - 붙이기는 `RunId` 기준 멱등이다. GCS가 재기동하면 Studio가 다시 붙인다. Studio가 사라지면 GCS는 링크 침묵 규칙으로 끊긴 것으로 본다(`docs/architecture.md` 부록 A 20).
  - sysid가 충돌하면 붙이지 않는다(`docs/architecture.md` 부록 A 15). `AttachFailed { code: SysidConflict }`.
- **검증.** 안전·계약 PR 수준. 두 PC 러너 `attach_shows_sim_badge`, `gcs_restart_reattaches`, `sysid_conflict_refuses`, `studio_killed_gcs_sees_silence_only`. simi-dev 단위 `in_process_host_port`. 독립 검토 에이전트.
- **끝.** GCS 운용 화면에 시뮬 표시가 붙은 기체가 나타나고 실기체와 같은 명령 안전 규칙으로 난다.

#### S1-15 자원 스케줄러

- **기능.** STU-37.
- **의존.** S1-08.
- **만든다.**
  - `sim_core::scheduler::Scheduler`. `Job`, `JobClass`, `ResourceEstimate`, `NodeCapacity`(GPU 메모리·사용률은 NVML, CPU·RAM은 `/proc`).
  - S1-08의 `Admission` 구현을 이 스케줄러로 바꾼다.
  - 정책. 실시간 실행이 언제나 먼저다. 실시간 실행이 들어오면 다른 작업은 멈추지 않는다. 진행 중 단계는 끝내고 다음 단계 시작을 미루며 동시 수를 줄인다(`Yielding`).
  - 입장 어림 `admission::predict_rtf(estimate, running) -> f64`. 0.95 아래면 시작 응답에 `RealtimeAtRisk` 경고를 싣는다.
  - 모든 실행과 작업(무인 실행, 재구성, Splat 학습, 합성 데이터)이 이 대기열을 지난다. 연산 `GET /api/sim/v1/jobs`, `POST /jobs/{id}/cancel`.
- **검증.** 모든 PR 수준. `scheduler::tests::realtime_preempts_next_step`, `running_step_not_killed`, `predict_rtf_warns`. 시뮬 PC e2e `realtime_starts_during_reconstruction`(S2-07 뒤 실제 재구성으로 다시 돈다).
- **끝.** 대기열이 우선순위와 양보 규칙대로 작업을 돌리고 위험한 조합을 미리 알린다.

#### S1-16 표준 비행 점검

- **기능.** STU-39.
- **의존.** S1-08, S1-15.
- **만든다.**
  - `crates/validation-api`. `AcceptanceCriteria { id, version, metrics }`, `ValidationRecord`(스키마 v2), `FidelityProfile`.
  - `crates/validation`. `flight_check::verdict(flown, criteria) -> Verdict { pass, reason, step, violations, metrics }`. 옛 `flight_check_criteria.py`의 지표 19개와 실패 사유(arm 거부, 시작 실패, 추력 부족, 시간 초과, 불안정, 이동 실패, 착륙 실패)를 옮긴다. 기준은 버전 있는 파일 `criteria/flight_check@1.json`.
  - `sim_core::scenario::runner` 최소판. 내장 시나리오 `std_flight_check`. 이륙 10 m, 호버 30 s, 북쪽 20 m 왕복, 착륙. linkemu의 실행기 출구로만 보낸다. 시동은 SITL 이미지 슬롯으로만 한다.
  - 연산 `POST /api/validation/v1/flight-checks`(설계 해시), 결과는 실행 id로 조회. 대기열로 돌고 동시에 여럿 돈다(고정 컨테이너 이름 없음).
- **검증.** 계산 PR 수준과 운용 PR 수준. `parity/fixtures/flight_check/*.json`(옛 판정 입출력)과 `verdict_matches_python`. e2e `std_flight_check_passes_x500`, `two_checks_in_parallel`.
- **끝.** 설계 하나의 표준 비행 점검이 무인으로 돌고 판정이 옛 Python과 같다.

#### S1-17 시작 선택지, 실행 목록·상세, 로그 화면

- **기능.** STU-28, STU-30.
- **의존.** S1-08, S1-11, S0-04.
- **만든다.**
  - 연산 `GET /api/sim/v1/options`. Studio 것만 준다. 설계, 월드 버전, 시나리오, 엔진과 판, 펌웨어와 판, GPU 상태, 연결된 GCS, 서버 기본값. 운용 텔레메트리와 GCS 등록부 이름을 섞지 않는다.
  - 화면 `/studio/sim/runs`(목록, 시작 창), `/sim/runs/:id`(상태 기계 진행, 단계별 실패 코드, degraded 항목, 슬롯과 포트, 붙이기 상태, 컨테이너별 로그 보기와 내려받기). 상태는 WS로 받는다. 폴링하지 않는다.
  - 공유 월드 참여 기체 위치는 지상진실에서 온다.
- **검증.** 화면 PR 수준. `vitest` `run_detail_renders_failure_code`, `degraded_list`. 단계 끝 시연.
- **끝.** 화면에서 실행을 시작하고 진행과 실패 코드와 로그를 본다.

#### S1-18 연결된 GCS와 대기열 화면

- **기능.** STU-49.
- **의존.** S1-13, S1-15, S1-17.
- **만든다.**
  - 화면 `/studio/sim/gcs`. mDNS 목록, 코드 입력, 짝지은 GCS, 연결 점검 결과(연결별 양쪽 확인, 원인별 안내 문구, Wi-Fi 기준값, 동시 영상 경고), 시계 차이.
  - 화면 `/studio/sim/queue`. 작업 목록, 클래스, 상태, 양보 중 표시, 취소.
- **검증.** 화면 PR 수준. `vitest` `cause_messages_cover_enum`. 단계 끝 시연(짝짓기와 점검).
- **끝.** 엔지니어가 화면에서 GCS를 짝짓고 막힌 원인을 읽고 대기열을 본다.

#### S1-19 S1 수용 시험

- **기능.** 없음(기반).
- **의존.** S1-14, S1-16, S1-17, S1-18, S0-17.
- **만든다.**
  - `parity/e2e/two_pc/two_pc_companion_mission.rs`. 시뮬 PC와 GCS PC 러너. 짝짓기, 연결 점검, 실행 시작(동반 포함), 붙이기, GCS API로 임무 업로드와 시작, 독립 관찰자가 도착점 3 m 안을 확인, GCS가 동반 페어링과 영상 수신을 되돌려 준다.
  - `parity/engine/gazebo_acceptance.rs`. lockstep 유지(PX4 lockstep 경보 없음), 기체 2대 RTF ≥ 0.95(10분), 표준 비행 점검 합격. 야간 작업 `.github/workflows/sim-pc-nightly.yml`.
  - `parity/e2e/ardupilot_design_sitl.rs`. S0-17의 ArduPilot 파라미터로 SITL이 뜨고 HEARTBEAT를 낸다.
- **검증.** 단계 끝 수준. 위 시험 전부 skip 0. 사용자에게 화면 시연(스크린샷과 짧은 영상).
- **끝.** S1 끝 조건이 시험 셋으로 초록이다.

## S2. 월드 캡처 임무 연계, 재구성, 편집과 Blender 왕복, 정확도 보고서, Gazebo 월드 출력

### 목표

- Universal Real-to-Sim World Generation Engine을 만든다(사용자 승인 2026-12-09). 시뮬레이터 하나에 묶이지 않는다. 장면은 한 번 재구성하고 모든 시뮬레이터 출력은 저장된 재구성(UWP)을 다시 쓴다.
- 월드를 버전 있는 개체로 저장하고, 서로 독립이면서 한 좌표틀과 축척을 공유하는 층으로 나눈다.
- 월드 캡처 임무(MIS-34, MIS-47)로 찍은 사진으로 W2 월드를 만들고 정확도 보고서를 붙인다. 처리 모드는 Preview, Standard, High Fidelity, Benchmark다.
- 어떤 크기의 작업도 12 GB와 8 GB GPU에서 OOM 없이 끝낸다(적응 타일, out-of-core, 체크포인트).
- 재구성이 놓친 전선·기둥·유리·수면을 편집과 Blender·CAD 왕복으로 채운다.
- UWP 쓰기와 Gazebo 출력기를 만든다. Gazebo가 첫 대상, Isaac Sim이 둘째(S6), AirSim 계열은 인터페이스만(S6-08)이다.

### 끝 조건

- 기준 현장 월드가 UWP만으로 Gazebo에서 뜨고 정확도 보고서가 나온다. 현장이 정해지기 전에는 `public_eurosdr_rpas`로 판정한다.
- 전선 하나를 편집으로 넣고 시뮬 기체가 그 전선에 부딪친다(지상진실에 접촉).
- UWP `Gcs` 프로필을 GCS가 들여와 임무 계획 지형과 장애물로 쓴다.
- 벤치마크 하네스(S2-33)가 Ubuntu와 WSL2에서 기록을 낸다. 예산을 낮춘 8 GB 시험 `vram_constrained_budget_completes`가 통과한다.
- Gazebo Gaussian 카메라 렌더러(S2-35)는 R&D 트랙이라 끝 조건에 넣지 않는다.

### 만드는 crate와 화면

- crate. `world`, `world-export`, `job-proto`. 이미지. `containers/colmap`, `containers/openmvs`, `containers/3dgrut`, `containers/gsplat`, `containers/gluemap`, Gaussian 표면 후보 넷, `containers/predictor`.
- 화면. World 목록, 새 월드(촬영으로 만들기, 공개 데이터, SDF 가져오기), 재구성 진행, 월드 상세와 정확도 보고서, 월드 편집.

### 위험

- 국내 기준 현장은 공개 데이터셋 `kr_skku_library`다(사용자 2026-12-09). 검사점과 1 km² 규모는 이 데이터로 잴 수 없어 항우연 첫 실제 촬영을 `reference_site_v1`로 지정해 잰다. 그 전에는 `public_eurosdr_rpas` 검사점으로 기하 정확도를 잰다. 데이터셋은 `sim-to-real.md`의 벤치마크 데이터셋 절이 정한다.
- 연구 코드(GLUEMAP, Pi3X, CityGaussianV2, GOF, GeoGS, TopoGS)는 판 고정이 느슨하고 GPU 구조별 CUDA 빌드가 필요하다. 엔진마다 판 고정 컨테이너 하나로 가두고 Rust crate에 링크하지 않는다. 후보는 벤치마크를 이겨야 기본 사슬에 들어가므로 빌드가 깨져도 기본 파이프라인은 멈추지 않는다.
- 1 km², 4K 2,000장은 한 번에 VRAM에 올라가지 않는다. 감지한 VRAM에서 예산을 정하고 적응 타일, out-of-core, 체크포인트로 끝까지 돈다(S2-22~S2-29).
- 사진 고도(타원체고)와 공개 DEM(정표고)을 섞으면 지면이 수십 m 어긋난다(추정). 수직 datum 변환은 S2-21 한 곳이 한다. KNGeoid18 격자 파일 배포 조건은 국토지리정보원 약관 확인 뒤 정한다.
- GPU 메모리가 큰 단계(조밀 재구성, Gaussian 학습)는 실시간 실행과 부딪친다. 모든 단계가 스케줄러 작업이고 S2-29가 체크포인트에서 양보한다.
- 라이선스는 엔진을 들이는 관문이 아니다. 엔진과 가중치의 라이선스는 레지스트리와 UWP 출처에 정보로 싣고 항우연 납품 전에 검토한다(사용자 2026-12-09).

#### S2-01 world 저장소와 월드 층 모델

- **기능.** STU-21.
- **의존.** S0-03. GCS 계획의 `world-api` WorldPackage 형식, `simi-geo` 수직 datum 계약.
- **만든다.**
  - `crates/world`. 표 `worlds`, `world_versions`, `world_layers`, `world_provenance`. 월드 버전은 불변이다. 실행과 검증 기록은 월드 버전을 가리킨다.
  - 층 종류는 UWP `ArtifactKind`(G4-06)와 같다. `Dtm`, `Dsm`, `SensorMesh`, `CollisionMesh`, `Gaussian { engine }`, `Ortho`, `SurfaceClass`, `Roughness`, `Semantic`, `Obstacles`. 물리 층은 엔진 중립이다.
  - 모든 층이 하나의 `WorldFrame`(지리 원점 + 지역 ENU, 단위 m, 축척 1)을 쓴다. 저장 기준은 WGS84 타원체고이고 층마다 수직 datum을 싣는다. 맞지 않으면 `WorldError::DatumMismatch`.
  - `world::geoid::KnGeoid18`. 타원체고와 정표고를 격자 보간으로 바꾼다. KNGeoid18은 정확도 보고와 국내 검사점 비교에 쓴다. 변환 전체는 S2-21이 한 모듈로 묶는다.
  - 내장 월드 `empty`(W0). 기본 월드는 Studio 설정 표에 둔다. 없거나 자산이 빠지면 `empty`로 돌아가고 이유를 알린다.
  - 연산 `GET /api/world/v1/worlds`, `GET /worlds/{id}/versions/{v}`, `PUT /api/world/v1/default-world`.
  - `GazeboEngine`이 `empty` 대신 월드 버전을 받게 한다.
- **검증.** 모든 PR 수준. `world::tests::versions_immutable`, `datum_mismatch_rejected`, `default_world_falls_back_with_reason`. `geoid::tests::matches_reference_points`(NGII 공개 검사점 10개, 허용 2 cm).
- **끝.** 월드 버전이 저장되고 실행이 월드 버전을 가리킨다.

#### S2-02 SDF 월드 가져오기

- **기능.** STU-22, STU-23.
- **의존.** S2-01.
- **만든다.**
  - `world::sdf_import`. `.world` XML(16 MiB 이하)과 모델 묶음 zip(512 MiB, 풀면 2 GiB 이하)을 한 번의 가져오기, 한 버전으로 받는다. DOCTYPE·엔티티·여러 world 거절, 경로 탈출 거절, heightmap 충돌 pos 보정, `model://` 참조가 모두 풀려야 한다.
  - 이미지 안 모델 목록은 이미지 판과 함께 오는 목록 파일(`images.toml`의 `gz_models`)에서 읽는다.
  - 오류 `InvalidWorld { missing: Vec<String> }`. 실행 중 시뮬은 자기 버전을 계속 쓰므로 바꾸기·삭제 충돌이 없다. 참조된 버전은 지우지 않고 보관한다.
  - 연산 `POST /api/world/v1/worlds/import-sdf`(multipart, 파일 둘), `POST /worlds/{id}/archive`.
- **검증.** 모든 PR 수준. 옛 `tests/fleet/test_sitl_world_library.py`의 사례를 `sdf_import::tests`로 옮긴다(엔티티, 다중 world, 경로 탈출, 누락 모델). e2e `imported_world_runs_in_gazebo`.
- **끝.** SDF와 모델 묶음을 한 번에 올려 새 버전이 되고 그 월드로 실행이 뜬다.

#### S2-03 공개 데이터 바탕 W1

- **기능.** STU-53.
- **의존.** S2-01. GCS 계획의 `simi-geo::raster`(G4-05). VWorld 건물 조회는 이 PR이 `world::base::vworld`로 만든다.
- **만든다.**
  - `world::base::build(extent: Polygon) -> WorldVersion`. 국토지리정보원 공개 DEM 파일, GLO-30, VWorld 건물 윤곽·높이로 W1 월드를 만든다.
  - 지형 래스터는 GCS 지형 패키지 형식 그대로다. 오프라인에서는 이미 받은 지형 패키지와 건물 캐시로 만든다.
  - 건물은 윤곽을 높이만큼 올린 메시와 충돌 형상이다. VWorld 3D 건물(glb)을 받을 수 있으면 시각 층으로 쓴다.
  - 연산 `POST /api/world/v1/worlds/from-public`(범위, 원천 선택).
- **검증.** 모든 PR 수준. `base::tests::terrain_package_round_trip`, `building_height_extruded`. 고정 범위 하나의 출력 해시 시험 `base_world_hash_stable`.
- **끝.** 지도에서 고른 범위로 지형과 건물이 있는 W1 월드가 생긴다.

#### S2-04 Gazebo 월드 출력기

- **기능.** STU-24.
- **의존.** S2-03, S1-03, S2-15.
- **만든다.**
  - 새 crate `crates/world-export`(허용 의존 `world-api`, `simi-geo`). `trait WorldExporter { fn target(&self) -> ExportTarget; fn needs(&self) -> LayerNeeds; fn export(&self, uwp: &UwpReader, out: &Path) -> Result<ExportReport, ExportError>; }`.
  - `world_export::gazebo`. UWP만 읽는다. 충돌은 `CollisionMesh`, 보이는 것은 `SensorMesh`와 정사영상이다. 지형 메시(타일 분할, 단순화는 `meshopt`), 건물 메시, 편집한 장애물, `<spherical_coordinates>` 원점. 큰 좌표는 원점 기준 지역 좌표로 바꾼다. 큰 월드는 타일 색인(S2-22)을 따른다.
  - 전선은 지름이 있는 원기둥 사슬로, 평면(유리·수면)은 상자로 충돌을 만든다.
  - 공유 월드 규칙(원점 2 km)을 넘는 월드는 타일을 나눠 싣는다.
  - `GazeboEngine::load`가 이 출력물을 쓴다. 시뮬 기체의 GNSS가 실제 좌표를 낸다.
- **검증.** 계산 PR 수준. `gazebo_world::tests::origin_round_trip`(원점 위경도 1e-7도), `collision_present_for_each_obstacle`, `gazebo_world_from_uwp_only`, crate 그래프의 `every_exporter_reads_only_uwp`. e2e `w1_world_gnss_matches_origin`(관찰자 GLOBAL_POSITION_INT가 출발점 위경도와 0.5 m 안).
- **끝.** W1 월드가 Gazebo에서 뜨고 시뮬 기체 GNSS가 실제 좌표를 낸다.

#### S2-05 작업 컨테이너 규약과 재구성 이미지

- **기능.** 없음(기반).
- **의존.** S1-15.
- **만든다.**
  - `crates/job-proto`. 입력 `JobManifest { job_id, step, inputs: Vec<BlobRef>, params: Value, out_dir }`, 진행 줄 `Progress { step, fraction, message_key }`(stdout JSON 줄), 종료 코드 enum `JobExit { Ok = 0, InputInvalid = 10, NotEnoughOverlap = 20, RegistrationFailed = 30, DenseFailed = 40, OutOfGpuMemory = 50, Internal = 99 }`.
  - `containers/colmap/Dockerfile`. COLMAP 4.x를 CUDA와 CGAL을 넣어 소스 빌드하고 판을 고정한다. 우리 단계 바이너리(`simi-recon-raster`, `simi-recon-texture` 진정사영상, Rust)를 함께 넣는다.
  - `containers/openmvs/Dockerfile`, `containers/3dgrut/Dockerfile`, `containers/gsplat/Dockerfile`. 나머지 엔진 컨테이너는 각 엔진 단위가 더한다. 이미지마다 레지스트리 항목(S2-18)을 싣는다.
  - 모든 CUDA 이미지는 CUDA 12.8 이상이고 `sm_86;sm_89;sm_120`을 포함해 빌드한다. 같은 이미지가 Ubuntu 네이티브 Docker Engine과 WSL2 Ubuntu 안의 Docker Engine 양쪽에서 돈다. 설치 스크립트 하나가 두 환경을 맡는다.
  - 라이선스 목록 `containers/LICENSES.md`는 정보다. 빼는 규칙은 없다. 납품 전 검토가 읽는다.
  - `sim_core::jobs::ContainerJob`. 스케줄러 작업으로 컨테이너 단계를 돌리고 진행 줄을 WS로 낸다.
- **검증.** 모든 PR 수준. `job_proto::tests::exit_codes_stable`. 시뮬 PC `colmap_image_runs_feature_extractor`(작은 사진 묶음), `gpu_arch_supported`(이미지마다 `torch.cuda.get_arch_list()`와 COLMAP 빌드 정보에 sm_120).
- **끝.** 재구성 이미지 넷이 시뮬 PC에서 대기열 작업으로 돌고 진행이 보인다.

#### S2-06 촬영 들여오기와 겹침 미리 보기

- **기능.** STU-24.
- **의존.** S2-05. GCS 계획의 소티 아카이브 내보내기, 월드 캡처 임무, 사진별 촬영 기록(G6-18).
- **만든다.**
  - `world::recon::ingest`. 입력 `CaptureSource::{SortieArchive, SortieVideo, Photos}`. 기대 품질을 입력마다 기록한다.
    - 소티 아카이브. 사진마다 `CaptureRecord`(위치, 자세, 시각, 보정, 노출과 각 값의 신뢰도).
    - 소티 영상. 프레임을 뽑아(ffmpeg CLI) 채널의 위치·자세 시계열을 시각으로 붙인다.
    - 그 밖의 사진·영상. EXIF GPS만 있거나 없다. 지상 기준점이나 공개 DEM 정합으로 축척과 위치를 맞춘다.
  - 사진 고도는 타원체고로 받고 datum을 표시한다.
  - 겹침과 빈 곳 미리 보기 `coverage::estimate(poses, terrain) -> CoverageMap`. 임무 파일은 내지 않는다. 보충 촬영은 현장 GCS(G6-20)가 먼저 내고, 사무실에서는 S2-31이 같은 `ReshootRequest`로 낸다.
  - 연산 `POST /api/world/v1/captures`(파일 올리기 또는 소티 아카이브), `GET /captures/{id}/coverage`.
- **검증.** 모든 PR 수준. `ingest::tests::sortie_archive_poses_parsed`, `capture_records_carry_confidence`, `video_frames_get_interpolated_pose`. `parity/recon/survey_archive_01`(기존 측량 아카이브)의 겹침 지도 해시.
- **끝.** 측량 소티 아카이브를 들여와 사진별 촬영 기록과 겹침 지도를 본다.

#### S2-07 COLMAP 4.x 기본 SfM과 품질 문턱

- **기능.** STU-24.
- **의존.** S2-06, S2-17, S2-18.
- **만든다.**
  - `world::recon::sfm`. 특징 추출, 매칭(사진 위치로 이웃 후보를 좁힌다), 정합은 COLMAP 4.x global mapper가 기본이고 incremental mapper를 레지스트리 대체로 둔다. 위치 사전 값의 가중치는 `CaptureRecord.position.sigma`다. 지상 기준점이 있으면 넣는다.
  - 출력은 `SfmModel` 산출물(카메라, 사진 자세, 희소 점)과 품질 지표 `SfmQuality { registered_ratio, reproj_px_median, track_len_median, prior_residual_m: (h, v), components }`, 문턱 판정이다. 결과 자세와 RTK 위치 잔차를 저장한다.
  - 문턱을 못 넘으면 레지스트리 대체 사슬(S2-18, GLUEMAP은 S2-34)로 간다.
  - 조밀 재구성, 메시, `simi-recon-raster`는 S2-20으로 옮겼다.
- **검증.** 계산 PR 수준. `parity/recon/survey_archive_01`과 `public_eurosdr_rpas`에서 `registered_ratio ≥ 0.95`, RTK 촬영이면 카메라 위치 잔차 중앙값 0.1 m 이하. `sfm_gate_fails_on_low_registration`(사진 절반을 지운 합성 입력), `prior_weight_follows_sigma`. 시뮬 PC 주간 작업.
- **끝.** 측량 아카이브와 공개 데이터셋이 COLMAP 4.x로 정합되고 품질 지표가 산출물에 붙는다.

#### S2-08 지표 분류와 거칠기

- **기능.** STU-24.
- **의존.** S2-20.
- **만든다.**
  - `world::recon::classify`. 규칙 기반 분류기. nDSM 높이, 평면성, 법선, 색 지수(ExG), 재구성 신뢰도 구멍을 쓴다. 클래스 `Ground, Building, Vegetation, Water, Glass, WireCandidate`. 클래스마다 신뢰도를 둔다.
  - 유리·수면 후보는 평면으로 바꿀 것을, 전선 후보는 편집에서 확인할 것을 표시한다. 움직이는 물체 흔적은 일관성 낮은 영역으로 표시한다.
  - 거칠기 `roughness::from_classes -> Raster<z0>`. 클래스별 z0 표(문헌 값과 출처)를 데이터로 둔다. 바람 고도 분포(A1)의 입력이다.
  - 촬영 시각을 월드에 기록한다. 그림자가 텍스처에 굳은 것을 결과에 표시하는 근거다.
- **검증.** 모든 PR 수준. `classify::tests` 합성 장면(건물 상자, 나무 원뿔, 수면 평면). `parity/recon/survey_archive_01`의 손 표시 영역 대비 정확도를 시험 출력에 남긴다.
- **끝.** 월드에 지표 분류 층과 거칠기 층이 생긴다.

#### S2-09 진정사영상과 gsplat 기준선

- **기능.** STU-24.
- **의존.** S2-20, S2-19.
- **만든다.**
  - 텍스처 메시는 OpenMVS `TextureMesh`(이음새 보정 포함, S2-20)가 만든다. 우리 텍스처 아틀라스 단계는 만들지 않는다.
  - `simi-recon-texture`에는 진정사영상만 남는다. DSM 셀을 가장 좋은 사진으로 역투영해 만든다.
  - `world::recon::splat`. gsplat은 기준선과 대체 엔진으로 남는다. Gaussian 층의 첫 엔진은 3DGRUT(S2-19)이고, 벤치마크(S2-33)에서 같은 보류 사진으로 둘을 비교한다.
  - 작업은 스케줄러의 `Reconstruction`, `SplatTraining` 클래스다.
- **검증.** 모든 PR 수준. `true_ortho::tests::dsm_cell_picks_most_nadir_view`. 시뮬 PC `splat_training_completes`(gsplat, 작은 장면, 학습 반복 수 낮춤).
- **끝.** 월드에 진정사영상과 gsplat 기준선 층이 생긴다.

#### S2-10 바탕 이어 붙이기와 월드 버전 저장

- **기능.** STU-24.
- **의존.** S2-03, S2-04, S2-08, S2-09, S2-23, S2-25, S2-26, S2-28.
- **만든다.**
  - `world::recon::stitch`. 촬영 범위 경계를 공개 DEM과 VWorld 건물에 맞춘다. 경계 띠에서 높이를 섞고, 촬영 범위 안 건물은 재구성 메시를 쓴다.
  - 재구성 전체를 한 흐름으로 묶는다. `ReconPipeline`의 단계 목록은 처리 모드(S2-17)가 정한다. 단계마다 진행과 실패 코드를 WS로 낸다. 재개, 산출물 캐시, 의존 추적은 S2-25, S2-26, S2-28이 만든 것을 쓴다.
  - 저장 결과는 W2 월드 버전이다. 층마다 출처가 남는다.
  - 연산 `POST /api/world/v1/worlds/from-capture`(capture id, 바탕 범위).
- **검증.** 운용 PR 수준. e2e `capture_world_runs_in_gazebo`(측량 아카이브로 만든 월드에서 기체가 뜨고 출발점 지면 높이가 DSM과 0.3 m 안). `pipeline::tests::resume_from_failed_step`.
- **끝.** 촬영 하나에서 W2 월드 버전까지 한 번에 가고, 중간 실패는 그 단계부터 다시 돈다.

#### S2-11 월드 정확도 보고서

- **기능.** STU-52.
- **의존.** S2-10, S1-16.
- **만든다.**
  - `world::accuracy::report(world_version) -> AccuracyReport`. 기준은 있는 것 중 가장 좋은 것을 쓰고 등급으로 적는다.
    1. 재구성에 쓰지 않은 RTK 검사점(선택). 수평·수직 RMSE.
    2. 기체 RTK 위치와 재구성 카메라 위치의 차이.
    3. 공개 DEM·VWorld 건물 높이와의 차이 지도.
  - 촬영 범위, 빈 곳, 해상도, 편집한 영역, 층마다 출처를 함께 낸다.
  - 기하 지표는 벤치마크 하네스(S2-33)와 같은 함수를 쓴다. 검사점은 S2-33 분할 규칙에 따라 재구성에서 빠진다.
  - 보고서는 월드 버전에 붙고 `ValidationRecord { kind: WorldAccuracy }`로도 남는다. 검사점이 없다고 월드를 막지 않는다. 등급이 낮게 적히고 그 월드로 낸 결과의 충실도 근거에 등급이 따라간다.
  - 연산 `GET /api/world/v1/worlds/{id}/versions/{v}/accuracy`, `POST .../checkpoints`(검사점 CSV).
- **검증.** 계산 PR 수준. `accuracy::tests::grade_follows_best_reference`, `rmse_computation`. `parity/recon/`의 보고서 수치가 이전 실행보다 나빠지면 실패.
- **끝.** 재구성 월드마다 등급이 적힌 정확도 보고서가 붙는다.

#### S2-12 월드 편집 연산과 Blender·CAD 왕복

- **기능.** STU-57.
- **의존.** S2-10.
- **만든다.**
  - `world::edit::EditOp`. `AddWire { polyline, height_agl, diameter }`, `AddPole { point, height, diameter }`, `AddFence { polyline, height }`, `ReplaceWithPlane { polygon, height }`(유리·수면), `Erase { polygon }`(흔적), `Crop { polygon }`. 편집 묶음을 적용하면 새 월드 버전이 되고 바뀐 영역과 "수동 편집" 출처가 남는다.
  - 내보내기 `export::gltf | obj`. 원점 이동량과 좌표 정보(수평 CRS, 수직 datum)를 옆 파일 `world-frame.json`으로 낸다.
  - 들여오기 `import::modified(file, sidecar)`. 옆 파일을 대조하고 맞지 않으면 `FrameMismatch`. 바뀐 영역을 이전 메시와 비교해 기록한다.
  - CAD 도면 들여오기. DXF의 폴리라인·3D 면을 장애물로 바꾼다(`dxf` crate). 아직 없는 시설을 미리 시험한다.
  - Blender(GPL)는 묶지 않는다. 사용자가 설치한 Blender를 외부 편집기로 쓴다.
  - 연산 `POST /api/world/v1/worlds/{id}/edits`, `GET /worlds/{id}/versions/{v}/export?format=gltf|obj`, `POST /worlds/{id}/import-modified`, `POST /worlds/{id}/import-cad`.
- **검증.** 모든 PR 수준. `edit::tests::wire_adds_collision`, `frame_mismatch_rejected`, `round_trip_without_change_keeps_geometry`(내보내고 그대로 들여오면 바뀐 영역 없음).
- **끝.** 전선을 넣으면 새 버전에 충돌 형상이 생기고, Blender 왕복이 좌표를 잃지 않는다.

#### S2-13 월드 목록, 새 월드, 재구성 진행, 정확도 보고서 화면

- **기능.** STU-21.
- **의존.** S2-02, S2-10, S2-11, S0-04.
- **만든다.**
  - 화면 `/studio/world`(월드 목록, 버전, 충실도 단계, 기본 월드 정하기), `/world/new`(촬영으로 만들기, 공개 데이터로 만들기, 고급 SDF 가져오기), 재구성 진행(단계별 진행, 실패 코드, 다시 시작), `/world/:id/v/:ver`(층 보기, 정확도 보고서, 차이 지도, 촬영 시각).
  - 지도는 `map` 패키지, 3D 미리보기는 `scene3d`.
- **검증.** 화면 PR 수준. `vitest` `recon_progress_resume_button`, `accuracy_grade_badge`. 단계 끝 시연.
- **끝.** 엔지니어가 화면에서 촬영으로 월드를 만들고 보고서를 읽는다.

#### S2-14 World 편집 화면

- **기능.** STU-57.
- **의존.** S2-12, S2-13.
- **만든다.**
  - 화면 `/studio/world/:id/edit`. 3D와 지도 두 보기. 전선·기둥·울타리 그리기(선과 높이), 평면 바꾸기, 지우기, 잘라 내기, 지표 분류 후보(전선 후보, 유리·수면) 확인 목록, 편집 미리보기와 적용, glTF·OBJ 내보내기, 고친 파일과 CAD 들여오기.
- **검증.** 화면 PR 수준. `vitest` `wire_tool_builds_edit_op`. 단계 끝 시연.
- **끝.** 화면에서 전선을 그려 넣고 새 버전을 만든다.

#### S2-15 Universal World Package 쓰기와 읽기

- **기능.** STU-27.
- **의존.** S2-01. GCS 계획의 UWP 형식(G4-06). 재구성 층은 각 층 단위가 합쳐지면 따라 실린다.
- **만든다.**
  - `world::package`. 재구성 한 번의 모든 산출물을 UWP 파일(`.simiworld`, manifest + `blobs/sha256/`)로 낸다. 원본 촬영 목록과 촬영 기록, 카메라 보정, SfM 모델, 정렬 변환, DTM, DSM, 정사영상, 센서 메시, 충돌 메시, Gaussian 층(3DGRUT, gsplat), 지표 분류, 거칠기, 의미 층, 장애물과 편집, 건물·도로, 타일 색인, 정확도 보고서, 충실도·벤치마크 보고서, 시나리오(불투명), 출처. 산출물마다 종류, 스키마 판, sha256, 크기, 만든 단계·엔진·매개변수 해시, 의존 산출물을 싣는다. `UwpReader`가 읽는다.
  - 프로필. `Full`은 전부, `Gcs`는 EGM2008 지형·장애물·건물·도로·정사영상만 포함하고 나머지를 외부 항목으로 적는다. `Engine(kind)`는 출력기가 선언한 필요 층만 포함한다. W1 월드도 UWP로 나간다.
  - 라이선스 정보. 의존 사슬의 모든 엔진과 가중치의 `LicenseInfo`를 manifest `licenses`에 모은다. 거부 규칙은 없다.
  - 연산 `POST /api/world/v1/packages`(`{ world_version, profile }`), `GET /packages/{hash}/file`, `POST /packages/import`(Studio 사이 이동용). USB로도 옮긴다.
- **검증.** 계약 PR 수준. `package::tests::id_is_manifest_hash`, `gcs_profile_terrain_is_egm2008`, `licenses_list_covers_every_engine_in_chain`, `external_artifact_listed_with_hash`, `reader_rejects_bad_blob_hash`. `parity/e2e/world_package_to_gcs.rs`(GCS가 들이고 지형 표고 조회가 패키지 값을 준다). 형식 시험 파일 `world-api/tests/fixtures/minimal.simiworld`.
- **끝.** W1 월드와 재구성 월드가 같은 형식으로 나가고, GCS가 `Gcs` 프로필을 들인다.

#### S2-16 S2 수용 시험

- **기능.** 없음(기반).
- **의존.** S2-11, S2-14, S2-15, S2-32, S2-33.
- **만든다.**
  - `parity/recon/reference_site.rs`. 기준 현장 촬영 아카이브(`reference_site_v1`, 정해지기 전에는 `public_eurosdr_rpas`)로 월드를 만들고 정확도 보고서가 나오는지, 등급과 수치를 기록한다.
  - UWP 왕복 `gazebo_world_from_uwp_only`(Gazebo 출력기가 UWP만으로 월드를 띄운다)와 `benchmark_record_exists`(같은 작업의 벤치마크 기록 하나).
  - `parity/e2e/wire_collision.rs`. 기준 현장 월드에 편집으로 전선 하나를 넣고, 시나리오 실행기가 기체를 전선 쪽으로 보내 지상진실에 접촉이 남는지 본다.
  - `realtime_starts_during_reconstruction`을 실제 재구성으로 돌린다.
- **검증.** 단계 끝 수준. skip 0. 사용자에게 화면 시연.
- **끝.** S2 끝 조건이 시험 셋으로 초록이다.

#### S2-17 처리 모드

- **기능.** STU-58.
- **의존.** S2-05. GCS 계획의 `capture-quality`(G6-19).
- **만든다.**
  - `world::recon::mode`. 모드 이름, 촬영 크기, 기계 프로필(감지한 VRAM, RAM)을 받아 `ModeProfile { image_scale, steps, params_per_stage, layers_required, gates, time_budget }`을 낸다. 모드 표는 데이터 파일 `modes@1.toml`이다.
  - Preview. `capture-quality`의 `preview@1.toml`을 그대로 가리킨다. SfM과 희소 덮기, 희소 DTM. Gaussian 없음. 사무실 분석(S2-31)이 쓴다.
  - Standard. 사진 1/2, 납품 층 전부, OpenMVS 메시, 3DGRUT 하나, DA3-Large 깊이 사전 값.
  - High Fidelity. 원본 해상도, 반복 수를 늘리고 Gaussian 엔진 둘과 들어온 표면 기하 후보(S2-36)를 다 돌릴 수 있다. DA3-Giant.
  - Benchmark. seed와 판을 고정하고 레지스트리의 지정 엔진을 모두 돌려 지표를 모은다. 결과는 월드로 올리지 않고 벤치마크 기록이 된다.
- **검증.** 모든 PR 수준. `mode_table_parses`, `preview_has_no_gaussian`, `preview_table_shared_with_capture_quality`, `benchmark_pins_seed_and_versions`.
- **끝.** 같은 촬영을 모드만 바꿔 넣으면 단계 목록과 필요한 층이 표대로 바뀐다.

#### S2-18 엔진 레지스트리와 품질 실패 대체

- **기능.** STU-58.
- **의존.** S2-05, S2-17.
- **만든다.**
  - `world::engines`. `EngineEntry`, `SelectionPolicy`, `EngineDecision`(핵심 데이터 모양). 이미지 목록(`images.toml`)과 엔진 항목 표를 읽는다. `license`는 정보 칸이고 고르기에 쓰지 않는다.
  - 기본 사슬에 들어가는 조건. 기준 데이터셋 벤치마크 기록(S2-33) 하나가 같은 단계의 지금 기본보다 낫거나, 기본이 실패하는 경우를 고친다는 기록.
  - 대체 규칙. 기본 엔진 실행 → 문턱 판정 → 실패하면 사슬의 다음 엔진. 사슬은 처리 모드마다 다르다. 시도와 결과가 모두 `EngineDecision`으로 출처에 남는다.
  - 처음 항목. SfM은 COLMAP 4.x global mapper(기본), COLMAP incremental(대체), GLUEMAP(S2-34). 조밀·메시는 OpenMVS(기본), COLMAP PatchMatch+Poisson·Delaunay(기준선). 텍스처는 OpenMVS `TextureMesh`. Gaussian은 3DGRUT(기본), gsplat(기준선·대체). 깊이 사전 값은 DA3-Large(8 GB 기계), DA3-Giant(High Fidelity), DA3 Metric-Large(축척이 필요할 때). 표면 기하는 후보만(S2-36). 품질 예측은 G6-21과 같은 모델.
  - 연산 `GET /api/world/v1/engines`(판, 플랫폼, VRAM 하한, 라이선스 정보).
- **검증.** 모든 PR 수준. `fallback_runs_only_after_gate_failure`, `decision_recorded_in_provenance`, `entry_without_benchmark_not_in_default_chain`, `license_info_carried_to_provenance`.
- **끝.** 문턱을 일부러 높인 시험에서 대체 엔진이 돌고 그 결정이 출처에 남는다. 모드와 레지스트리로 STU-58이 끝난다.

#### S2-19 3DGRUT Gaussian 엔진

- **기능.** STU-24.
- **의존.** S2-07, S2-18, S2-22.
- **만든다.**
  - `containers/3dgrut/Dockerfile`. 판 고정, CUDA 12.8, `sm_86;sm_89;sm_120` 포함 빌드.
  - `world::recon::gaussian`. `SfmModel`, 사진(모드의 해상도), 타일 색인, 감지한 VRAM 예산을 받아 `Gaussian { engine: 3dgrut }` 산출물(타일마다 PLY와 USD)과 학습 지표를 낸다. 학습은 3DGUT(래스터 경로)가 기본이고 반복 수와 해상도는 모드가 정한다. 타일 단위로 학습해 VRAM 예산 안에 든다.
  - USD 내보내기는 3DGRUT가 주는 길을 판 고정 뒤 이 PR이 확인한다. 없으면 우리 변환기를 `world_export::isaac`에 둔다.
  - 3DGRUT는 왜곡 카메라(어안, 롤링 셔터)를 다루고 USD 길이 있어 Isaac 대상과 맞는다. 벤치마크가 gsplat이 보류 사진 PSNR과 시간에서 모두 낫다고 보이면 사슬 순서를 바꾼다.
- **검증.** 시뮬 PC. `grut_training_completes_small_scene`, `grut_adapts_to_detected_vram`(8 GB 프로필), `grut_vs_gsplat_heldout_psnr`(벤치마크 기록으로 남김). 데이터 `public_pistachio_oblique`.
- **끝.** 공개 데이터셋에서 3DGRUT 층이 나오고 gsplat과 같은 보류 사진으로 비교한 기록이 남는다.

#### S2-20 기하 엔진. OpenMVS 조밀·메시·텍스처, 센서 메시와 충돌 메시

- **기능.** STU-24.
- **의존.** S2-07, S2-22.
- **만든다.**
  - `containers/openmvs`. COLMAP 결과를 `InterfaceCOLMAP`으로 넘기고 `DensifyPointCloud` → `ReconstructMesh` → `RefineMesh` → `TextureMesh`를 타일마다 돈다. COLMAP PatchMatch+Poisson·Delaunay를 기준선 항목으로 두고, OpenMVS가 실패한 타일을 대체한다. 기본은 S2-33 기록으로 다시 본다.
  - 출력은 `Dsm`, `Dtm`, `SensorMesh`(텍스처 포함), `CollisionMesh`(타일마다 닫힌 메시, 단순화, 오차 상한 표기)다.
  - 질감 없는 면과 겹침 낮은 곳은 DA3-Large(Standard)나 DA3-Giant(High Fidelity) 깊이를 사전 값으로 채울 수 있다. 깊이로 채운 면은 신뢰도 표시를 단다.
  - 충돌 메시. 지면은 DTM 높이장, 건물·구조물은 닫힌 메시, 가는 장애물은 편집(S2-12)의 기본 도형. `meshopt`로 모드별 오차 상한 ε(Standard 0.1 m, High Fidelity 0.05 m. 시작 값)까지 줄인다.
  - `simi-recon-raster`(조밀 점군에서 DSM 격자 0.1~0.5 m, DTM 점진 형태학 필터)를 옛 S2-07에서 여기로 옮긴다.
- **검증.** 계산 PR 수준. `collision_within_epsilon_of_sensor_mesh`(한쪽 Hausdorff ≤ ε), `collision_tiles_watertight`, `depth_filled_faces_flagged`, `texture_mesh_has_no_untextured_faces_in_covered_area`, `dtm::tests::flat_ground_with_box`. `public_eurosdr_rpas` DSM이 검사점에서 기준선(COLMAP Poisson)보다 나빠지지 않는다.
- **끝.** 한 월드에 텍스처 센서 메시와 충돌 메시가 따로 생기고 둘의 차이가 ε 안이다.

#### S2-21 층 정렬과 공통 CRS·축척

- **기능.** STU-24.
- **의존.** S2-01, S2-07.
- **만든다.**
  - `world::frame`. `SfmModel`, `CaptureRecord` 위치, 지상 기준점, 공개 DEM(RTK가 없을 때)으로 SfM 좌표에서 `WorldFrame`(지역 ENU, 단위 m)으로 가는 Sim(3)을 한 번 푼다. 산출물 `Alignment { sim3, residuals, source: Rtk | Gnss | Gcp | PublicDem, grade }`. 모든 층의 `LayerCrs.to_frame`이 그 하나를 가리킨다. 층끼리 서로를 가리키지 않는다.
  - 축척은 정렬 뒤 1로 고정하고 축척 잔차를 정확도 보고서에 적는다.
  - 수직 datum 변환(타원체고, EGM2008, KNGeoid18)은 이 모듈 하나가 한다. 저장은 타원체고, GCS로 가는 지형은 EGM2008, 국내 보고는 KNGeoid18이다(계획에서 정한 것 15). EGM2008 격자는 G4-05가 쓰는 것을 같이 쓴다.
- **검증.** 계산 PR 수준. `sim3_round_trip`, `layers_share_one_alignment`, `egm2008_and_kngeoid18_conversions_match_reference`(공개 검사점), `scale_residual_reported`.
- **끝.** 한 월드의 모든 층이 같은 정렬 하나를 가리키고, 층 하나를 다시 만들어도 다른 층이 바뀌지 않는다.

#### S2-22 적응 타일 분할

- **기능.** STU-24.
- **의존.** S2-07, S2-29.
- **만든다.**
  - `world::tiling`. 사진 밀도와 감지한 VRAM 예산에 맞춰 범위를 타일로 나눈다. 산출물 `TileIndex { tiles: Vec<Tile { id, bounds, overlap_m, images, budget_mb }> }`.
  - 사진 수와 점 밀도로 사분 나무를 나누고, 타일마다 어림 VRAM이 예산 안이 될 때까지 쪼갠다. 가장 작은 타일로도 넘으면 타일 안 사진 해상도를 낮추거나 학습 사진을 묶음으로 나눠 돈다. 크기로 작업을 거부하지 않는다. 겹침 띠 폭은 모드 표 값이다.
  - VRAM 규칙. 작업 시작 때 NVML로 남은 VRAM을 재고(WSL2에서도 같은 값을 읽는다) 화면 여유분을 뺀 값을 예산으로 쓴다. 고정 기계 프로필 값은 쓰지 않는다. 시험은 `SIMI_VRAM_BUDGET_MB`로 예산을 낮춰 작은 GPU를 흉내 낸다.
- **검증.** 계산 PR 수준. `tiles_fit_detected_budget`(4, 8, 12 GB 예산), `dense_area_gets_smaller_tiles`, `never_refuses_job_for_size`, `index_hash_stable`.
- **끝.** 기준 작업이 8 GB 예산 타일로 나뉘고 거부되는 타일이 없다.

#### S2-23 겹침과 경계 융합

- **기능.** STU-24.
- **의존.** S2-22, S2-20, S2-19.
- **만든다.**
  - `world::fuse`. 타일 경계에서 메시, DSM, Gaussian을 이음새 없이 합친다. 래스터는 겹침 띠 가중 혼합, 메시는 경계 잘라 붙이기와 꼭짓점 맞추기, 텍스처는 경계 면을 한 타일이 소유, Gaussian은 소유 타일 규칙으로 중복을 지운다. 이음새 지표를 낸다.
- **검증.** 계산 PR 수준. `seam_height_step_below_threshold`, `no_duplicate_gaussians_in_overlap`, `collision_mesh_closed_across_tiles`.
- **끝.** 경계 높이 단차가 문턱(시작 값 5 cm) 안이다.

#### S2-24 out-of-core 처리

- **기능.** STU-24.
- **의존.** S2-22.
- **만든다.**
  - 사진, 점, Gaussian을 RAM과 VRAM에 다 올리지 않고 처리한다. 사진 디코드 캐시 상한, 점군과 메시는 타일 단위 스트림 읽기·쓰기, 학습은 타일별 사진만 올린다. RAM 예산도 감지한 값에서 정한다. WSL2는 `.wslconfig` 상한을 읽는다. 최대 메모리를 기록한다.
- **검증.** 계산 PR 수준. `peak_ram_under_detected_budget`, `streamed_mesh_equals_in_memory`.
- **끝.** 기준 작업이 감지한 RAM 안에서 끝난다.

#### S2-25 체크포인트와 재개

- **기능.** STU-24.
- **의존.** S2-05, S2-26.
- **만든다.**
  - `job-proto`에 `Checkpoint { step, unit, path }`를 더한다. SfM은 부분 모델, 조밀은 끝난 타일, 학습은 반복 수 단위다. 스케줄러가 양보할 때 체크포인트를 쓴다. 8 GB 기계의 긴 작업이 끊겨도 처음부터 다시 하지 않는다.
- **검증.** 계산 PR 수준. `resume_after_kill_matches_uninterrupted`(해시 같음 또는 지표 허용 안), `pipeline::tests::resume_from_failed_step`.
- **끝.** 학습 중 컨테이너를 죽여도 마지막 체크포인트부터 이어 같은 결과가 나온다.

#### S2-26 산출물 캐시

- **기능.** STU-24.
- **의존.** S2-05.
- **만든다.**
  - 같은 입력·엔진·매개변수의 산출물은 다시 만들지 않는다. 키는 `sha256(입력 산출물 해시들, 엔진 이미지 digest, 매개변수 해시, 모드)`이고 저장은 `blobs/sha256/`이다. 디스크 상한과 오래된 것부터 지우기를 두되, 월드 버전이 가리키는 것은 지우지 않는다.
- **검증.** 모든 PR 수준. `same_inputs_hit_cache`, `engine_version_change_misses`, `referenced_blob_never_evicted`.
- **끝.** 같은 작업을 두 번 돌리면 둘째는 단계를 건너뛴다.

#### S2-27 증분 재구성

- **기능.** STU-59.
- **의존.** S2-07, S2-28.
- **만든다.**
  - 재촬영 사진을 기존 모델에 붙이고 닿은 타일만 다시 만든다. 새 사진은 처음 트랙에 PnP로 정합한다(COLMAP image registrator). 그다음 국소 BA. 닿은 타일만 조밀·메시·학습을 다시 돈다. 회차마다 기록한다.
- **검증.** 계산 PR 수준. `pnp_registers_new_images`, `only_touched_tiles_rebuilt`, `round_two_improves_gap_metric`.
- **끝.** 재촬영 한 회차가 전체 재구성 없이 들어간다.

#### S2-28 의존 추적

- **기능.** STU-24.
- **의존.** S2-01.
- **만든다.**
  - 월드 저장소에 산출물 그래프 표를 둔다. 입력이나 편집이 바뀌면 아래로 낡음 표시를 하고 낡은 산출물과 다시 할 단계 계획을 낸다. UWP의 `depends_on`이 같은 그래프다.
- **검증.** 모든 PR 수준. `edit_invalidates_only_downstream`, `graph_matches_package_depends_on`.
- **끝.** 전선 하나를 편집하면 충돌 메시와 출력만 다시 돈다.

#### S2-29 재구성 자원 스케줄러

- **기능.** STU-24.
- **의존.** S1-15, S2-17.
- **만든다.**
  - S1-15 스케줄러 위에 감지한 VRAM 예산, 타일 동시 수, 단계 크기 어림을 더한다. `ResourceEstimate`를 단계·타일·모드·엔진별 어림 표로 채우고 벤치마크 실측으로 고친다.
  - 큰 작업은 거부하지 않고 동시 타일 수를 줄여 순서대로 돈다. 실시간 실행이 오면 다음 타일을 미루고 체크포인트에서 양보한다. 그래도 OOM이 나면 그 타일을 반으로 나눠 다시 돌고, 그 일을 어림 표 오류로 기록해 벤치마크가 실패로 보인다.
- **검증.** 운용 PR 수준. `estimate_from_benchmark_table`, `large_job_admitted_with_lower_concurrency`, `realtime_starts_during_reconstruction`(실제 재구성), `oom_splits_tile_and_flags_estimate`. 합격 시험 `vram_constrained_budget_completes`(12 GB 기계에서 예산을 6 GB와 4 GB로 낮춰 `reference_site_mini` 전체 작업이 끝나고 최대 VRAM이 예산 안). 측정 `full_reference_job_completes_on_8gb`(RTX 4060 8 GB에서 기준 작업 전체의 시간, VRAM, RAM을 기록. 끝나는 것만 보고 시간은 판정하지 않는다).
- **끝.** 실시간 실행이 재구성 중에 시작되고 재구성은 OOM 없이 이어진다.

#### S2-30 실행 중 타일 스트리밍

- **기능.** 없음(기반).
- **의존.** S2-04, S2-22.
- **만든다.**
  - 시뮬 실행 중 기체 위치에 따라 UWP 타일을 싣고 내린다. Gazebo는 우리 플러그인이 타일 모델을 넣고 뺀다. 충돌 타일은 기체 둘레 반경을 늘 싣는다. Isaac은 S6-04가 같은 규칙을 쓴다.
- **검증.** 운용 PR 수준. `collision_tile_loaded_before_vehicle_arrives`, `memory_flat_on_long_flight`, e2e `vehicle_crosses_tile_boundary`.
- **끝.** 2 km를 넘는 월드를 기체가 건너도 충돌이 끊기지 않는다.

#### S2-31 사무실 품질 분석 경로 (보조)

- **기능.** STU-59.
- **의존.** S2-06, S2-07, S2-17. GCS 계획의 G6-19, G4-34, 예측기 단계는 G6-21.
- **만든다.**
  - `world::recon::quality`. 현장에서 분석하지 못한 촬영이나 다시 볼 촬영을 Preview SfM 결과를 `SparseModel`로 읽어 `capture_quality::assess`와 `plan_reshoot`에 넣는다. 분석 코드를 새로 쓰지 않는다.
  - GPU가 있으므로 예측기 단계(G6-21과 같은 ONNX 모델, `containers/predictor`)를 기본으로 켠다.
  - 요청(출처 `Studio`)은 S1-12 연결로 짝지은 GCS의 G4-34에 보낸다. 현장 분석 결과가 이미 있으면 그 요청의 다음 회차로 번호를 잇는다. Studio는 비행할 수 있는 임무를 만들지 않는다.
- **검증.** 계산 PR 수준. `studio_uses_capture_quality_unchanged`(같은 입력에서 GCS와 같은 요청), `round_number_continues_field_round`. `survey_archive_01`에서 일부러 뺀 띠 자리가 상위 대상으로 나온다.
- **끝.** 띠 하나를 뺀 아카이브에서 그 자리가 대상으로 나오고 요청이 짝지은 GCS의 승인 대기에 선다.

#### S2-32 재방문 회차와 증분 반영

- **기능.** STU-59.
- **의존.** S2-27, S2-31. GCS 계획의 G4-34.
- **만든다.**
  - 승인되어 날아 온 재촬영 사진을 PnP로 붙이고(S2-27) 품질 지도를 다시 계산해 회차 기록 `RevisitRound { round, request, accepted, new_images, before, after }`과 갱신된 월드 버전을 낸다.
  - 현장 회차와 사무실 회차를 한 줄로 잇는다. 회차 상한은 설정(기본 3)이고 이득이 문턱 아래면 다음 요청을 내지 않는다.
  - 연산 `GET /api/world/v1/captures/{id}/rounds`.
- **검증.** 계산과 e2e. `round_stops_when_gain_below_threshold`, `field_rounds_imported_in_order`. e2e `reshoot_round_trip`(가짜 GCS가 승인하고 SITL 사진을 돌려줌).
- **끝.** 한 회차가 요청 → GCS 승인 → 사진 → 증분 정합 → 전후 지표까지 돈다.

#### S2-33 벤치마크와 충실도 검증 하네스

- **기능.** 없음(기반).
- **의존.** S2-17, S2-18. 엔진 단위가 합쳐질 때마다 항목이 는다.
- **만든다.**
  - `parity/recon/bench/`. 모든 엔진과 모드를 같은 기준 데이터셋과 보류 평가로 잰다. 단계마다 벽시계 시간, 최대 VRAM·RAM, 디스크. 품질은 SfM 지표, 기하(검사점 수평·수직 RMSE, DSM 차이, 카메라 잔차, 충돌·센서 메시 Hausdorff), 겉모습(보류 사진 PSNR·SSIM·LPIPS), 출력 시간(Gazebo, Isaac), 렌더 FPS. 결과는 `ValidationRecord { kind: ReconBenchmark }`와 UWP `BenchmarkReport`다.
  - 데이터셋. `parity/recon/datasets.toml`에 사진마다 sha256과 출처를 적는다. 데이터는 저장소 밖 시뮬 PC에 둔다. `kr_skku_library`(국내 기준 현장), `public_eurosdr_rpas`(주간 주 데이터셋, 검사점), `public_pistachio_oblique`(연직·사선 섞기, 야간 축소판), `survey_archive_01`(내부), 정해지면 `reference_site_v1`(항우연 첫 실제 촬영). 내려받기와 sha256 확인 스크립트, CC BY 출처 표기를 `BenchmarkReport`에 싣는다.
  - 보류 분할 `parity/recon/split.toml`(seed 고정). 보간 보류는 띠마다 8장에 1장, 외삽 보류는 프로필마다 띠 하나와 고리 고도 하나(공개 데이터셋은 비행 하나), 기하 보류는 검사점이다. 보류 사진은 SfM, 조밀, 학습 어디에도 들어가지 않는다. 보류 자세는 언 모델에 PnP로 따로 구한다. `kr_skku_library`는 공통 시험 사진 200장이 보류 집합이다.
  - 두 환경. Ubuntu 24.04 네이티브와 Windows 11 + WSL2 Ubuntu 24.04에서 같은 명령(`cargo xtask bench`)으로 돈다. 시작 때 `bench doctor`가 GPU 전달(`nvidia-smi`, 컨테이너 안 `torch.cuda.get_arch_list()`, COLMAP 빌드의 sm 목록), 작업 폴더 파일 시스템, Docker 종류, WSL 메모리 상한을 보고 문제가 있으면 이유와 함께 멈춘다.
  - 기록은 기계 프로필(GPU, VRAM, CPU, RAM, OS, 환경 `UbuntuNative | Wsl2 { kernel, docker }`, 드라이버, CUDA)과 엔진 판을 싣는다. 회귀 비교는 같은 환경의 이전 기록과만 하고, 나빠지면 실패다.
  - 초기 목표(계획에서 정한 것 16)를 매주 추적한다. 합격 판정에 쓰지 않는다.
- **검증.** 모든 PR 수준과 시뮬 PC 주간. `split_is_deterministic`, `heldout_never_in_training`(학습 입력과 보류 목록의 교집합이 비어 있음. 모든 실행에서 먼저 돌고 섞이면 그 실행은 무효), `regression_flagged`, `machine_profile_records_environment`, `doctor_refuses_dataset_on_9p_mount`, `doctor_refuses_benchmark_under_docker_desktop`, `regression_compares_same_environment_only`.
- **끝.** 공개 데이터셋에서 COLMAP+OpenMVS+3DGRUT와 COLMAP+gsplat의 기록이 Ubuntu와 WSL2 각각에서 나오고, 보류 사진이 학습에 들어가면 시험이 실패한다.

#### S2-34 GLUEMAP 대체 SfM

- **기능.** 없음(기반).
- **의존.** S2-07, S2-18, S2-33.
- **만든다.**
  - `containers/gluemap`(판 고정, 기본 백본 Pi3, LightGlue 등 기본 의존). 레지스트리에 S2-07의 대체로 둔다. COLMAP 4.x가 품질 문턱을 넘지 못하는 촬영에서만 돈다.
  - 같은 컨테이너에서 백본 VGGT-1B, VGGT-1B-Commercial(신청제 후보), `map-anything` 판을 벤치마크로 비교하고 가장 나은 백본을 기본으로 고른다. 국방 고객이 없으므로 VGGT-1B-Commercial의 군사 용도 제외 조건은 걸리지 않는다. 판단 기록 `docs/decisions/alt-sfm.md`에 백본별 수치를 남겨 납품 전 검토에서 백본을 바꿀 수 있게 한다.
- **검증.** 벤치마크 기록. `alt_sfm_only_on_gate_failure`, `gluemap_recovers_synthetic_repetitive_scene`(COLMAP이 문턱을 못 넘는 반복 무늬 합성 입력).
- **끝.** COLMAP이 실패하는 시험 입력에서 GLUEMAP이 문턱을 넘고, 백본별 수치가 판단 기록에 남는다.

#### S2-35 Gazebo Gaussian 카메라 렌더러 (R&D 트랙)

- **기능.** 없음(기반).
- **의존.** S2-19, S2-04, S1-10. S2 끝 조건과 Studio 끝 정의에 넣지 않는다.
- **만든다.**
  - gz-sim 렌더링 센서 플러그인. gsplat CUDA 래스터라이저로 UWP `Gaussian` 층의 배경 색과 깊이를 그리고, Gazebo(Ogre) 장면의 깊이와 픽셀마다 앞뒤를 가린다. 센서 시각과 lockstep을 맞춘다. Gazebo 판은 S1-03이 고정한 판 줄기를 따른다.
  - 단계는 오프라인 렌더 → 실시간 30 FPS → 그림자·노출 맞추기 순이다. 단계마다 판단 기록을 남기고, 목표에 못 미치면 멈추는 결정도 기록한다.
- **검증.** 시뮬 PC. `gaussian_camera_fhd_fps`(초기 목표 30 이상. 합격 기준이 아니라 추적 지표), `vehicle_occludes_background_correctly`, `heldout_view_psnr_vs_isaac`.
- **끝.** 기준 현장 월드에서 Gazebo FHD Gaussian 카메라 수치가 기록되고, 기체가 배경 앞에 바르게 그려진다. 합격하면 Gazebo W3를 다시 정한다.

#### S2-36 Gaussian 표면 기하 후보 (CityGaussianV2, GOF, GeoGS, TopoGS)

- **기능.** 없음(기반).
- **의존.** S2-20, S2-22, S2-33.
- **만든다.**
  - 엔진마다 판 고정 컨테이너 하나(`containers/citygs2`, `containers/gof`, `containers/geogs`, `containers/topogs`). 모두 `sm_120`을 넣어 다시 빌드한다. 타일 단위로 돌려 S2-23 융합을 지난다. CityGaussianV2를 먼저 넣는다(도시 규모를 겨냥한다). GOF와 GeoGS는 벽면·질감 없는 면 비교용, TopoGS는 벤치마크 후보다. Urban-GS는 코드가 공개되면 같은 자리에 더한다.
  - 지표는 검사점 RMSE, OpenMVS 메시와의 Hausdorff, 얇은 구조 재현, 시간, VRAM이다. 판단 기록 `docs/decisions/gaussian-surface.md`.
- **검증.** 시뮬 PC 주간. `surface_candidate_runs_per_tile_within_budget`, `surface_candidate_beats_openmvs_or_not_admitted`.
- **끝.** 네 후보의 수치가 공개 데이터셋에서 나오고, OpenMVS를 이긴 후보만 High Fidelity 사슬에 들어간다.

## S3. 바람 A1·A2, 환경, 시나리오

### 목표

- 환경 조건(기온, 기압, 습도, 바람)을 설계 계산과 시뮬이 같은 값으로 쓴다.
- 매개변수 바람(A1)과 실비행 바람 추정 재생(A2)을 `simi-aero`에 넣는다.
- 시나리오를 월드 버전, 슬롯, 환경, 시간 이벤트, 합격 기준으로 정의하고 실행한다.

### 끝 조건

- 실비행 바람 추정을 재생한 시뮬에서 기체의 바람 추정이 같은 경향을 보인다. 풍속 상관계수 0.8 이상, 평균 풍향 차 20° 이내를 시작 문턱으로 둔다. 문턱은 S3-08이 첫 실측 뒤 기준 파일로 고정한다.
- 시나리오 이벤트(바람 변경, 링크 손실, GNSS 끊김, 탑재 장비 고장)가 sim 시각에 맞춰 걸리고 실행 기록에 남는다.

### 만드는 crate와 화면

- crate. `scenario-api`(전체), `simi-aero`(A1·A2), `simi-ulog`, `world`(환경), `sim-core`(시나리오 실행기).
- 화면. World > 시나리오, 환경 조건과 바람.

### 위험

- PX4 기본 로그 설정에 바람 추정 주제(`wind`)가 들어 있는지 확인되지 않았다. 없으면 A2가 그 비행에 쓰이지 않는다. S3-03이 확인하고 부록 C-1에 적는다.
- 탑재 장비 고장은 지금 드론 벤치에서 시작 때 환경 변수로만 켠다. 실행 중 켜는 것은 부록 C-8 전까지 안 된다.

#### S3-01 환경 조건과 공기 밀도 통일

- **기능.** STU-25.
- **의존.** S1-05, S2-01.
- **만든다.**
  - `scenario_api::EnvironmentConditions { temperature_c, pressure: Pressure::{Measured(hpa), Isa { altitude_m }}, humidity_pct, wind: WindField }`.
  - 공기 밀도는 `simi_aero::atmosphere::density`에서만 나온다. `vehicle-model`의 조합 계산(STU-13)이 환경을 입력으로 받고, SimModel의 `aero.json`이 같은 값을 싣는다. 기본값은 지금 결과와 같다(이슈 #811).
  - VehicleDesign의 `environment_baseline`이 이 값이다.
- **검증.** 계산 PR 수준. `atmosphere::tests::isa_table`(고도 0~3000 m 표준 대기 표). `preview_default_env_equals_previous`, `hot_high_reduces_hover_margin`.
- **끝.** 설계 계산과 시뮬이 같은 밀도 함수를 부른다.

#### S3-02 A1 매개변수 바람과 기상청 파일

- **기능.** STU-25.
- **의존.** S3-01, S2-08.
- **만든다.**
  - `simi_aero::wind`에 A1. 균일풍 × 고도별 로그 분포(z0는 고정 값이나 월드 거칠기 층), 1-cosine 돌풍, Dryden 난류(MIL-F-8785C 형태, `rand_chacha` seed). 로터 위치마다 바람을 계산한다.
  - 거칠기는 `world`가 출발점 주변 z0를 골라 시나리오에 넣는다. `simi-aero`는 월드를 모른다.
  - 기상청 지상 관측(AWS) 파일 들여오기 `world::weather::import_aws_csv -> Vec<Observation>`. 관측소 10 m 풍속·풍향, 기온, 기압, 습도로 A1 환경을 채운다. 원자료 API 연동은 하지 않는다.
  - 난류 seed를 실행 기록에 남긴다.
- **검증.** 계산 PR 수준. 해석식 fixture `log_profile`, `gust_shape`, `dryden_psd`(긴 표본의 PSD가 이론 스펙트럼과 대역별 10% 안), `same_seed_same_series`. C ABI·플러그인 fixture 확장. 
- **끝.** A1 바람이 Gazebo 기체에 걸리고 같은 seed는 같은 바람을 낸다.

#### S3-03 ULog 읽기와 A2 바람 재생

- **기능.** STU-25.
- **의존.** S3-02.
- **만든다.**
  - `crates/simi-ulog`. ULog 정의·데이터 메시지 파싱, 주제별 시계열 `Topic<T>`, 다중 인스턴스, 로그 시각.
  - `validation::wind::extract(ulog) -> Result<WindSeries, NoWindTopic>`. PX4 `wind` 주제(EKF2 바람 추정)를 읽고 고도와 위치를 붙인다. 주제가 없으면 `NoWindTopic`으로 알리고 그 비행은 A2를 쓰지 않는다(부록 C-1).
  - `simi_aero::wind`에 A2. 시계열을 시각으로 보간해 다시 분다. 고도가 다른 구간은 로그 분포로 옮긴다.
  - 바람 추정은 재현의 입력으로만 쓴다. 바람 정확도의 정답으로 쓰지 않는다. `WindSeries`에 `use: ReplayInputOnly`를 박아 비교 지표 입력으로 넘기면 타입 오류가 나게 한다.
- **검증.** 계산 PR 수준. `simi_ulog::tests`는 PX4 공개 예제 ULog와 기존 측량 소티의 ULog로 메시지 수와 주제 목록을 확인한다. `wind::tests::replay_interpolates`, `altitude_shift_log_law`.
- **끝.** 실비행 ULog에서 바람 시계열을 뽑아 시뮬에 다시 분다.

#### S3-04 시나리오 정의

- **기능.** STU-26.
- **의존.** S3-01.
- **만든다.**
  - `scenario-api` 전체. `Scenario`, `ScenarioSlot`, `TimedEvent { at_sim_s, event }`, 닫힌 enum `ScenarioEvent`(바람 변경, 링크 지연·손실·대역·끊김, GNSS 오차·끊김, 탑재 장비 고장, 배터리 상태, 탐지 대상 배치·이동). 탐지 대상 이벤트는 S7-01에서 자산을 채운다.
  - `world::scenarios`. 표 `scenarios`, `scenario_versions`. 검사 `validate(scenario, world) -> Vec<ScenarioIssue>`(출발점 지면, 이벤트 시각 순서, 임무 파일 파싱).
  - 임무는 Ordered Mission Schema 0.2 파일이다. 사람이 몰 때는 GCS가 몬다.
  - 연산 `GET/POST /api/world/v1/scenarios`, `POST /scenarios/{id}/versions`.
- **검증.** 모든 PR 수준. `scenario::tests::event_enum_round_trip`, `issue_on_buried_spawn`, `mission_schema_02_parsed`.
- **끝.** 시나리오를 버전으로 저장하고 검사 결과를 받는다.

#### S3-05 시나리오 실행기와 이벤트

- **기능.** STU-26.
- **의존.** S3-03, S3-04, S1-16.
- **만든다.**
  - `sim_core::scenario::runner` 전체. sim 시각을 지상진실 스트림에서 받아 이벤트를 건다. 바람은 `simi_aero_set_wind`(플러그인 제어 토픽), 링크는 linkemu 제어 소켓, GNSS는 PX4 `MAV_CMD_INJECT_FAILURE`(`SYS_FAILURE_EN=1`), 배터리는 PX4 SITL 배터리 파라미터, 탑재 장비 고장은 vcam 환경 변수(시작 때만, 부록 C-8).
  - 무인 실행이면 임무를 MAVLink로 올리고 시작한다. 실행기는 자기 실행 슬롯의 실행기 출구에만 보낸다.
  - 걸린 이벤트를 `RunRecord.events`에 sim 시각과 함께 남긴다.
  - 실행 중 시작 때만 되는 이벤트를 요청하면 `EventRequiresRestart`로 거절한다.
- **검증.** 운용 PR 수준. e2e `wind_change_event_moves_drift`(바람 변경 뒤 호버 위치를 지키는 자세가 바뀐다), `gnss_outage_triggers_failsafe`(관찰자가 PX4 페일세이프 모드를 본다), `link_outage_seen_as_silence_by_gcs`(두 PC).
- **끝.** 시나리오 이벤트가 정한 sim 시각에 걸리고 독립 관찰자가 결과를 본다.

#### S3-06 World 시나리오와 환경 화면

- **기능.** STU-25, STU-26.
- **의존.** S3-05, S2-13.
- **만든다.**
  - 화면 `/studio/world/scenarios/:id`. 월드 버전 고르기, 슬롯(설계, 출발점 지도 찍기, 기수, 펌웨어 판, 동반, 영상 해상도), 환경 조건(기온, 기압 또는 고도, 습도), 바람(A0·A1·A2, 기상청 파일 들여오기, 비행 고르기), 이벤트 시간표 편집, 합격 기준 고르기, 검사 결과.
  - 바람 미리보기. 서버가 계산한 고도별 풍속 곡선과 시간 표본을 그린다.
- **검증.** 화면 PR 수준. `vitest` `event_timeline_sorted`, `wind_mode_switch`. 단계 끝 시연.
- **끝.** 화면에서 바람과 이벤트가 있는 시나리오를 만들고 바로 실행한다.

#### S3-07 카메라 후처리와 SIYI 어댑터

- **기능.** STU-33.
- **의존.** S1-10.
- **만든다.**
  - 카메라 후처리. Gazebo Jetty가 못 하는 센서 비율, 렌즈 왜곡(Brown-Conrady), 노이즈, 디지털 줌, 모션 블러를 vcam의 프레임 경로에서 GPU 필터(ffmpeg `lenscorrection`, `noise`, 크롭 확대, 프레임 혼합)로 넣는다. 값은 카탈로그 카메라 사양과 설계에서 온다(이슈 #803).
  - 제조사 프로토콜 어댑터. 카탈로그 `control_protocol`로 고른다. SIYI가 먼저다. 드론 벤치의 vsiyi(가상 A8 mini)를 그대로 쓴다.
  - 반영 표에 후처리 값이 들어간다.
- **검증.** 운용 PR 수준. `vcam_pipeline::tests::distortion_params_from_catalog`. e2e `siyi_gimbal_command_tracks`(SIYI 0x0E 절대각 명령 뒤 지상진실 ±1°), `capture_via_siyi_reaches_companion`. GSD가 후처리 뒤에도 맞는지는 S4-07이 본다.
- **끝.** 시뮬 카메라가 설계 사양의 왜곡·노이즈·줌을 내고 SIYI 명령으로 짐벌과 촬영이 된다.

#### S3-08 S3 수용 시험

- **기능.** 없음(기반).
- **의존.** S3-05, S3-06.
- **만든다.**
  - `parity/e2e/wind_replay_trend.rs`. 기준 현장(또는 그 전에는 기존 측량 소티)의 ULog 바람 추정을 A2로 재생한 무인 실행을 돌리고, 시뮬 기체 PX4 `wind` 주제와 원래 추정을 비교한다. 풍속 상관과 평균 풍향 차를 기록하고 문턱을 `criteria/wind_replay_trend@1.json`으로 고정한다.
  - `parity/e2e/scenario_events_all.rs`. 이벤트 종류마다 하나씩 걸고 실행 기록에 남았는지 본다.
- **검증.** 단계 끝 수준. skip 0. 사용자에게 화면 시연.
- **끝.** 재생 바람에서 기체 바람 추정이 같은 경향을 보인다는 수치가 기준 파일로 남는다.

#### S3-09 GCS 리허설 요청 실행

- **기능.** MIS-44.
- **의존.** S3-05, S2-03, S1-12.
- **만든다.**
  - `sim_core::rehearsal`. GCS가 보낸 `sim_api::RehearsalRequest`(GCS G4-27)를 받는 연산 `POST /api/studio/v1/rehearsals`. 짝지은 GCS 인증서만 받는다(상호 TLS). 진행과 결과는 `GET /api/studio/v1/rehearsals/{id}`.
  - 실행. 월드는 요청의 패키지 id가 Studio에 있으면 그것, 없으면 `world::base::build(extent)`(S2-03)다. 기체는 `design_ref`의 설계와 같은 펌웨어 SITL이다. wire 항목과 안전 설정을 그대로 올리고 S3-05 실행기로 무인 시작한다. GCS에 붙이지 않는다.
  - 결과. 지상진실 궤적과 월드 지형·건물 사이 최소 여유, 요청에 실린 펜스·공역 도형 침범, 착륙 때 배터리 잔량, 실패 사건을 `RehearsalResult`로 돌려준다.
- **검증.** 운용 PR 수준. e2e `rehearsal_reports_terrain_clearance`(능선 월드), `rehearsal_failure_reported`(배터리 부족 시나리오).
- **끝.** GCS가 보낸 지형 추종 임무를 Studio가 날리고 최소 여유와 결과를 돌려준다.

## S4. 비행 기록 들여오기, 지상진실, 검증 기록, 재현 비행, 실행 보기

### 목표

- 검증을 개발 스크립트에서 제품으로 올린다. 모든 결과가 어느 부품 판·설계·월드·엔진·기준에서 나왔는지 따라간다.
- 실비행 소티를 들여와 같은 월드, 그날 바람, 같은 임무, 같은 기체로 재현하고 차이를 잰다.
- 실행을 3D로 보고 다시 본다.

### 끝 조건

- 기준 현장 실비행 하나의 재현 비행 오차(위치 p95, 자세 RMS, 전류 RMS, 비행 시간 상대 오차)가 검증 기록으로 나온다.
- 실시간 배수가 떨어진 구간이 비교에서 빠지고 빠졌다고 표시된다.
- 시뮬 카메라 GSD 확인이 엔진 수용 기준에 들어가 야간 CI에서 돈다.

### 만드는 crate와 화면

- crate. `validation`(기록, 들여오기, 재현, 보고서), `sim-core`(실행 기록), `catalog-edit`·`vehicle-model`(신뢰 정보).
- 화면. Validation > 기록, 비행 기록 들여오기와 재현, Sim > 실행 보기, Vehicle > 신뢰 탭.

### 위험

- GCS 소티 시각과 시뮬 지상진실을 같은 시간축에 두려면 두 PC 시계 차이가 있어야 한다. S1-13이 남긴 값을 S4-08이 쓴다.
- 실비행 전류·전압은 FC 로그 품질에 달렸다. 보정되지 않은 전류 센서는 비교를 흐린다. 그 비행은 한계 칸에 적는다.

#### S4-01 검증 기록 저장소와 합격 기준

- **기능.** STU-40.
- **의존.** S1-16.
- **만든다.**
  - `validation::records`. 표 `validation_records`, `criteria_versions`. 기록 한 건은 지표 하나의 비교 하나다. 스키마 v2 필드 그대로다.
  - 기준 데이터가 없으면 `NoReferenceData`이고 합격이 아니다. 기준 없이 통과·실패를 만들려 하면 거부한다(이슈 #809).
  - 기준은 시험 전에 정한다. 바꾸면 이유와 이전 값을 남긴다. 바꾼 기준으로 같은 데이터를 다시 평가한 결과는 합격으로 치지 않는다(`CriteriaChangedOnSameData`).
  - `ValidationRecords` trait 구현을 조립 코드가 카탈로그·설계·월드에 넘긴다.
  - 연산 `GET /api/validation/v1/records`(주체, 지표, 종류, 충실도 필터), `GET /records/{id}`, `GET /records/export?subject=...`(파일), `GET/POST /criteria`.
  - `simi-aero` 해석식 fixture 결과와 S1-16 비행 점검을 이 형식으로 저장한다.
- **검증.** 모든 PR 수준. 옛 `tests/test_sim_verification_records.py`, `tests/test_sim_acceptance_criteria.py` 사례를 `records::tests`로 옮긴다. `pass_without_reference_rejected`, `criteria_change_requires_new_data`.
- **끝.** 검증 기록이 SQLite에 남고 파일로 나가며, 기준 없는 합격이 만들어지지 않는다.

#### S4-02 지상진실 기록과 RunRecord

- **기능.** STU-41.
- **의존.** S1-04, S1-13, S4-01.
- **만든다.**
  - `sim_core::record::RunRecordWriter`. 실행이 끝나면 `RunRecord`를 닫는다. 충실도 조합(월드 W와 정확도 등급 근거, 바람 A와 seed, 기체 V와 보정 판, 통신 C와 기준값, 센서 S), 1 s 시계 표본, RTF 제외 구간, GCS 시계 차이, Wi-Fi 기준값, 지상진실 blob, 컨테이너 로그, 걸린 이벤트.
  - 지상진실 조회 `GET /api/sim/v1/runs/{id}/truth?from&to&slot`(다시 보기와 검증용). 탐지 대상 자세도 같은 스트림이다.
  - 실행 기록은 시뮬 실행의 검증 기록 기준 데이터가 된다.
- **검증.** 모든 PR 수준. `record::tests::rtf_excluded_intervals_recorded`, `fidelity_profile_complete`. e2e `run_record_closed_after_stop`.
- **끝.** 끝난 실행마다 충실도 조합과 두 시계와 지상진실이 있는 실행 기록이 남는다.

#### S4-03 비행 기록 들여오기

- **기능.** STU-42.
- **의존.** S3-03, S4-01. GCS 계획의 소티 아카이브 내보내기, 시뮬 소티 구분.
- **만든다.**
  - `validation::flights::import_sortie_archive`. 형식은 `record-api`의 소티 아카이브 형식이다. GCS 소티 아카이브(`sortie.json`, `events.jsonl`, `channels/*.jsonl`, FC 로그, 임무, 출발점, 사진)를 형식 그대로 들여온다. 시뮬 소티 표시를 읽는다.
  - `validation::flights::standardize(ulog) -> FlightSeries`. 자세·속도·위치, 액추에이터 출력, 배터리 전압·전류, 짐벌 자세, 바람 추정을 시간축 맞춘 표준 시계열로 바꾼다.
  - 외부 센서 CSV(`time_s,<열>...` 머리)를 같은 시간축에 붙인다.
  - 기록마다 실기체, VehicleDesign, 보정 프로필 참조를 달고 보정용·검증용을 정한다(S5-01 장부의 입력).
  - 연산 `POST /api/validation/v1/flights`(아카이브 파일), `POST /flights/ulog`, `POST /flights/{id}/csv`, `GET /flights`, `PATCH /flights/{id}`(설계·보정 참조).
- **검증.** 모든 PR 수준. GCS가 만든 실제 SITL 소티 아카이브로 `import_archive_round_trip`. `standardize::tests::actuator_outputs_aligned`, `csv_attached_on_same_axis`.
- **끝.** GCS 소티 아카이브와 ULog를 들여와 표준 시계열로 본다.

#### S4-04 비행 점검 검증 기록과 바람 변형

- **기능.** STU-39.
- **의존.** S4-01, S3-05.
- **만든다.**
  - 표준 비행 점검이 내장 시나리오다. 결과를 모두 검증 기록으로 보관한다. 기준 id·버전을 적는다.
  - 약풍·강풍 점검을 같은 시나리오의 A1 변형으로 둔다(`std_flight_check_wind_light`, `_wind_strong`).
  - 버전 간 비교 `GET /api/validation/v1/flight-checks/compare?a=<design>&b=<design>`.
  - 진행은 시뮬 WS로 받는다. 폴링하지 않는다.
- **검증.** 운용 PR 수준. e2e `wind_variants_recorded`, `compare_two_design_versions`.
- **끝.** 설계 버전마다 점검 이력이 남고 두 버전을 지표별로 비교한다.

#### S4-05 무인 자동 실행 묶음

- **기능.** STU-37.
- **의존.** S4-02, S4-04.
- **만든다.**
  - `sim_core::batch::Batch { designs, scenarios, seeds }`. 곱을 대기열 작업으로 펼친다. 동시 실행 수는 스케줄러 자원으로 정한다.
  - 결과는 검증 기록이다. 실행 시간 배수와 sim 시각·벽시계를 함께 적는다.
  - 연산 `POST /api/sim/v1/batches`, `GET /batches/{id}`(진행, 결과 표).
- **검증.** 운용 PR 수준. e2e `batch_2x2x3_completes`(설계 2 × 시나리오 2 × seed 3).
- **끝.** 설계를 바꿀 때 시나리오 묶음을 한 번에 돌려 비교한다.

#### S4-06 설계 대비 평가 보고서

- **기능.** STU-43.
- **의존.** S4-03, S4-05.
- **만든다.**
  - `validation::design_eval::evaluate(design, flight_or_run) -> DesignEvalReport`. 호버 전류, 비행시간, 호버 명령, 자세 응답(계단 응답 상승 시간·초과량)을 VehicleDesign 계산값과 비교한다. 지표마다 검증 기록 하나다.
  - 값마다 설계 해시, 부품 판, 월드 버전, 엔진 판, 기준 판을 끝까지 적는다(이슈 #825).
  - 보고서 파일(HTML 한 장, 검증 기록 JSON 동봉). 연산 `POST /api/validation/v1/design-evals`, `GET /design-evals/{id}/report`.
  - 옛 `dev/scripts/check_spec_sim_hover.py`의 비교(호버 추력 합, 반토크, 배터리 소모)를 이 안으로 옮긴다.
- **검증.** 계산 PR 수준. `parity/fixtures/spec_sim_hover/*.json`과 `hover_comparison_matches_python`. e2e `design_eval_on_sim_run`.
- **끝.** 시뮬 실행이나 실비행에서 설계 대비 평가 보고서가 나온다.

#### S4-07 GSD, 촬영 범위, 지오태그 응용 검증

- **기능.** STU-48.
- **의존.** S4-01, S3-07.
- **만든다.**
  - 표준 표적 월드 `targets_gsd`(크기 아는 표적 판 배열)와 측량 시나리오를 내장한다.
  - `validation::application::gsd(run) -> ValidationRecord`. 사진에서 표적 크기를 재 GSD·촬영 범위를 공식값과 대조한다. 옛 `dev/scripts/check_sim_camera_gsd.py`를 옮긴다.
  - 지오태그 검증. 촬영 순간의 지상진실 카메라 위치와 동반 컴퓨터가 붙인 지오태그를 대조한다(드론 벤치의 독립 세 기록 대조와 같은 방식).
  - 엔진 수용 시험에 GSD 확인을 더한다.
- **검증.** 계산 PR 수준. `gsd_matches_python`. e2e `geotag_error_within_bench_values`(호버 촬영 수평 오차 0.1 m 이하). `parity/engine/gazebo_acceptance.rs`에 GSD 항목.
- **끝.** 카메라 후처리 뒤 GSD가 맞는지 제품 안에서 보고, 엔진 수용 기준 넷이 모두 돈다.

#### S4-08 재현 시나리오 생성과 비교

- **기능.** STU-50.
- **의존.** S4-03, S4-05, S3-03, S2-10.
- **만든다.**
  - `validation::replay::scenario_from_flight(flight) -> Scenario`. 그 현장의 월드 버전(출발점이 든 월드를 고르고, 없으면 오류), 그 비행의 바람 추정 재생(A2), 같은 임무와 출발점, 배정된 VehicleDesign과 보정 프로필.
  - 무인으로 seed만 바꿔 N번(기본 5) 돌린다.
  - `validation::replay::compare(flight, runs) -> ReplayComparison`. 위치·자세 궤적(임무 진행 기준 정렬과 시각 정렬 둘 다), 모터 출력, 전류·전압, 비행 시간을 비교한다. RTF 제외 구간은 빼고 표시한다. 지표마다 `Replay` 검증 기록이고 seed 분산을 싣는다.
  - 바람 추정은 비교 지표에 넣지 않는다(타입으로 막음).
  - 연산 `POST /api/validation/v1/replays`(flight id), `GET /replays/{id}`.
- **검증.** 운용 PR 수준. 시뮬로 만든 소티를 다시 재현하는 자기 일치 시험 `replay_of_sim_sortie_matches`(같은 조건이면 위치 p95 오차 0.5 m 이하). `rtf_gap_excluded`.
- **끝.** 소티 하나에서 재현 시나리오가 자동으로 생기고 오차 지표가 검증 기록으로 나온다.

#### S4-09 실행 보기

- **기능.** STU-51.
- **의존.** S4-02, S2-13.
- **만든다.**
  - 화면 `/studio/sim/runs/:id`에 실행 보기. `scene3d` 장면에 월드 지형·건물(시각 층 메시)과 기체를 그린다. 위치·자세는 지상진실 스트림이다.
  - 기체가 보고한 위치(실행기 출구의 GLOBAL_POSITION_INT)를 겹쳐 그려 차이가 보이게 한다.
  - 시뮬 카메라 영상(브라우저용 WebRTC 또는 HLS 변환은 Studio가 MediaMTX 없이 `ffmpeg` HLS로 낸다), 바람장 단면(서버가 계산한 격자), 시나리오 이벤트 시간표를 같은 화면에 둔다.
  - 끝난 실행은 같은 화면에서 시간 막대로 다시 재생한다. 엔진 화면을 띄우지 않는다.
  - 연산 `GET /api/sim/v1/runs/{id}/wind-slice?t&alt`, `/runs/{id}/video/{slot}/index.m3u8`.
- **검증.** 화면 PR 수준. `vitest` `truth_and_reported_overlay`, `replay_scrubs`. 단계 끝 시연.
- **끝.** 무인 실행을 GCS 없이 3D로 보고 끝난 뒤 다시 본다.

#### S4-10 검증 기록, 소티 재현, 보고서 화면

- **기능.** STU-50.
- **의존.** S4-06, S4-08.
- **만든다.**
  - 화면 `/studio/validation/records`(필터, 충실도 조합 배지, 상태, 근거 이동), `/validation/replay`(들여온 비행 목록, 설계·보정 참조, 보정용·검증용 표시), `/validation/replay/:flight`(재현 시작, seed별 결과, 궤적 겹침 그림, 지표 표, 제외 구간 표시, 보고서 내려받기).
- **검증.** 화면 PR 수준. `vitest` `excluded_interval_marked`. 단계 끝 시연.
- **끝.** 엔지니어가 화면에서 소티를 들여와 재현하고 비교를 읽는다.

#### S4-11 신뢰 정보를 검증 기록에서

- **기능.** STU-07, STU-15.
- **의존.** S4-01, S0-11, S0-18.
- **만든다.**
  - `catalog_edit::credibility::profile(part) -> CredibilityProfile`. 네 축(모델 상세도, 데이터 신뢰도, 구현 검증, 실측 검증)을 합치지 않고 보인다. 구현 검증과 실측 검증은 `ValidationRecords`에서 읽고 칸마다 근거 기록으로 이동한다. 기준 없으면 합격 아님.
  - 모델 상세도는 엔진 출력기마다 선언한다(`EngineFidelity` 표를 `vehicle-model` 출력기가 낸다).
  - `vehicle_model::credibility::spec_profile(spec_version)`. 그 사양 버전으로 실제로 돈 기록(점검, 설계 대비 평가)을 보인다. 기록 없는 칸은 미실행이다.
  - 화면 부품 상세 신뢰 섹션, `/specs/:id/credibility`.
  - 연산 `GET /api/catalog/v1/parts/{id}/credibility`, `GET /api/design/v1/specs/{id}/credibility`.
- **검증.** 모든 PR 수준. `credibility::tests::no_record_is_not_run`, `axes_not_merged`, `profile_updates_after_new_record`.
- **끝.** 새 검증 기록이 생기면 부품과 사양의 신뢰 정보가 바로 바뀐다.

#### S4-12 S4 수용 시험

- **기능.** 없음(기반).
- **의존.** S4-07, S4-09, S4-10.
- **만든다.**
  - `parity/e2e/replay/reference_flight.rs`. 기준 현장 실비행 소티 아카이브를 들여와 재현하고 오차 지표를 기록한다. 이후 회귀 기준이 된다(나빠지면 실패).
  - 엔진 수용 시험(GSD 포함)이 야간에 초록인지 확인한다.
- **검증.** 단계 끝 수준. skip 0. 사용자에게 화면 시연.
- **끝.** 기준 현장 실비행의 재현 비행 오차가 숫자로 나온다.

## S5. 보정, System Identification, S2·C2, 물리 재현

### 목표

- 실기체마다 다른 물리 값을 보정 프로필로 시뮬에 넣는다.
- 들여온 비행으로 보정 후보를 최적화로 낸다.
- 센서 노이즈 추정(S2)과 거리 기반 링크(C2)를 더한다.
- 보정에 쓰지 않은 비행으로 독립 검증해 신뢰 범위 표를 낸다.

### 끝 조건

- 보정에 쓰지 않은 비행으로 독립 검증한 신뢰 범위 표가 나온다. 표의 각 행은 기체, 월드, 충실도 조합, 조건 범위, 지표, 경계, 검증 비행 수를 가진다.
- 같은 비행이 보정과 검증에 함께 쓰이면 시스템이 거절한다.

### 만드는 crate와 화면

- crate. `vehicle-model`(보정 프로필 적용), `validation`(SysID, 물리 재현, 신뢰 범위 표, 장부), `sim-core`(물리 재현 모드), `linkemu`(C2).
- 화면. Vehicle > 보정, Validation > 신뢰 범위 표.

### 위험

- 식별 가능성. 비행 하나로 관성과 항력을 함께 못 정할 수 있다. SysID가 신뢰구간과 경고를 내고 사람이 확인한다.
- 기준 현장 반복 비행 수가 모자라면 신뢰 범위 표가 `InsufficientData`로 남는다. 필요한 비행 수를 S5-05가 계산해 화면에 보인다.

#### S5-01 보정 프로필과 데이터 분리 장부

- **기능.** STU-19.
- **의존.** S4-03, S0-16.
- **만든다.**
  - `vehicle_model::calibration`. 표 `calibration_profiles`. `CalibrationProfile`(대상 실기체 또는 탑재 장비 개체, 바꾸는 파라미터와 값, 근거, 적용 범위, 버전). 층은 카탈로그 → VehicleDesign → 보정 프로필 → 시뮬 모델이다.
  - SimModel 생성이 프로필을 받아 값을 덮고 반영 표에 `Provenance::Calibrated { profile, version }`을 적는다.
  - `validation::ledger::DataSplitLedger`. 비행 하나는 보정 또는 검증 하나에만 쓴다. 보정에 쓰인 비행을 검증 입력으로 넘기면 `FlightUsedForCalibration`으로 거절한다.
  - 연산 `GET/POST /api/design/v1/calibrations`, `POST /calibrations/{id}/versions`.
- **검증.** 안전·계약 PR 수준(데이터 분리가 신뢰 범위의 근거다). `ledger::tests::same_flight_both_uses_rejected`, `calibrated_value_in_reflection`. 독립 검토 에이전트.
- **끝.** 보정 프로필이 시뮬 모델에 들어가고, 데이터 분리 규칙이 타입과 저장소에서 지켜진다.

#### S5-02 물리 재현

- **기능.** STU-46.
- **의존.** S4-03, S1-06.
- **만든다.**
  - 엔진 포트에 물리 재현 모드 `ClockMode::ActuatorReplay`. Gazebo는 PX4 대신 모터 명령 재생 플러그인(`SimiActuatorReplaySystem`, `plugins/gz-simi-aero` 프로젝트 안)이 들여온 비행의 액추에이터 출력을 그대로 넣는다. 측정 바람(A2)을 함께 분다.
  - `validation::physics_replay::compare -> Vec<ValidationRecord>`. 자세, 가속도, 전류를 실측과 비교한다. 결과는 보정용·검증용으로 구분해 기록한다.
  - 연산 `POST /api/validation/v1/physics-replays`.
- **검증.** 운용 PR 수준. 자기 일치 시험 `physics_replay_of_sim_flight`(시뮬 비행의 모터 명령을 재생하면 자세 RMS 오차가 2° 이하). `records_marked_by_use`.
- **끝.** 제어기 영향 없이 물리만 실측과 비교한다.

#### S5-03 System Identification

- **기능.** STU-47.
- **의존.** S5-01, S5-02.
- **만든다.**
  - `validation::sysid::identify(flights, design, params: Vec<SysIdParam>) -> SysIdResult`. 관성, 모터 시정수, 항력 계수, 배터리 내부 저항을 물리 재현 잔차 최소화로 추정한다(`argmin` Levenberg-Marquardt, 물리 모델은 `simi-aero`와 `vehicle-model`의 같은 식을 Rust 안에서 적분).
  - 결과는 값, 95% 신뢰구간, 식별 가능성 경고(야코비안 조건수, 상관 0.9 이상 쌍)다. 보정 프로필 후보로 낸다. 사람이 확인한 뒤 저장한다.
  - 쓰인 비행은 장부에 보정용으로 적힌다.
  - 스케줄러 작업이다. 연산 `POST /api/validation/v1/sysid`, `GET /sysid/{id}`, `POST /sysid/{id}/accept`(프로필 생성).
- **검증.** 계산 PR 수준. 합성 시험 `recovers_known_params`(알려진 값으로 만든 시뮬 비행에서 관성 5%, 시정수 10% 안으로 찾는다), `warns_on_unidentifiable_pair`.
- **끝.** 들여온 비행에서 보정 후보와 신뢰구간이 나온다.

#### S5-04 센서 노이즈 S2와 거리 기반 링크 C2

- **기능.** STU-26.
- **의존.** S4-03, S3-05.
- **만든다.**
  - S2. `validation::sensor_noise::estimate(flight) -> SensorNoiseProfile`. 정지·호버 구간에서 IMU·기압계·GNSS 노이즈 밀도와 지연을 추정한다(Allan 분산). SimModel의 센서 항목이 이 프로필을 받으면 `S2Estimated`.
  - C2. `linkemu::distance::DistanceModel { antenna: GeoPoint, terrain: TerrainSampler, tx_power_dbm, freq_mhz, loss_curve }`. 거리와 지형 가시선(프레넬 영역 침범)으로 손실과 지연을 정한다. 기체 위치는 지상진실로 받는다. 시나리오 `gcs_antenna`가 있으면 켠다.
  - 링크가 끊겨도 GCS는 침묵 규칙으로만 두절을 판정한다(`docs/architecture.md` 부록 A 20). Studio는 바이트를 버릴 뿐이다.
- **검증.** 계산 PR 수준. `allan_variance_known_noise`, `los_blocked_by_ridge`. e2e `c2_link_drops_behind_building`(건물 뒤로 간 기체의 링크 손실이 오른다).
- **끝.** 센서 단계 S2와 통신 단계 C2가 실행 기록의 충실도 조합에 나타난다.

#### S5-05 신뢰 범위 표

- **기능.** STU-50.
- **의존.** S5-01, S4-08.
- **만든다.**
  - `validation::trust::build(subject, world, flights_holdout, criteria) -> Vec<TrustRow>`. 검증용 비행만 받는다. 비행마다 재현을 seed N번 돌리고 지표의 통계(p95, 평균, 상대 오차)와 경계를 낸다. 조건 범위(풍속, 고도)는 비행들의 실제 범위에서 정한다.
  - 표는 충실도 조합과 함께 낸다. W1로 검증한 결과를 W2 결과처럼 쓰지 않는다. 조합이 다른 행은 합치지 않는다.
  - 비행 수가 모자라면 `InsufficientData`와 필요한 추가 비행 수를 보인다.
  - 연산 `POST /api/validation/v1/trust-tables`, `GET /trust-tables/{id}`, 파일 내보내기.
- **검증.** 계산 PR 수준. `trust::tests::calibration_flight_rejected`, `rows_split_by_fidelity`, `insufficient_flags_needed_count`.
- **끝.** 독립 검증 비행으로 만든 신뢰 범위 표가 나온다.

#### S5-06 보정과 SysID 화면

- **기능.** STU-19, STU-47.
- **의존.** S5-03, S5-05, S4-10.
- **만든다.**
  - 화면 `/studio/vehicle/calibration`. 대상별 프로필 목록, 버전, 덮은 값과 근거, 반영 표 연결.
  - SysID 화면. 비행 고르기(보정용으로 표시된 것만), 파라미터 고르기, 진행, 결과(값, 신뢰구간, 경고), 확인하고 저장.
  - 화면 `/studio/validation/trust`. 신뢰 범위 표, 행마다 근거 기록, 충실도 배지, 모자란 비행 수.
- **검증.** 화면 PR 수준. `vitest` `holdout_flights_not_selectable_for_sysid`. 단계 끝 시연.
- **끝.** 엔지니어가 화면에서 보정 후보를 확인해 저장하고 신뢰 범위 표를 읽는다.

#### S5-07 S5 수용 시험

- **기능.** 없음(기반).
- **의존.** S5-04, S5-06.
- **만든다.**
  - `parity/e2e/replay/holdout_trust_table.rs`. 기준 현장 반복 비행을 보정용과 검증용으로 나누고, 보정용으로 SysID와 프로필, 검증용으로 신뢰 범위 표를 만든다. 표가 `Established` 행을 하나 이상 가지는지, 보정 비행이 표에 섞이지 않았는지 본다.
- **검증.** 단계 끝 수준. skip 0. 사용자에게 화면 시연.
- **끝.** 독립 검증으로 만든 신뢰 범위 표가 기준 현장 데이터로 나온다.

## S6. Isaac Sim, W3, 엔진 비교

### 목표

- 엔진 포트의 두 번째 구현으로 Isaac Sim을 더한다.
- 촬영으로 만든 Gaussian Splatting 월드(W3)를 Isaac Sim이 그린다.
- 같은 설계·월드·시나리오·seed를 두 엔진에서 돌려 동등성을 상시 시험으로 건다.

### 끝 조건

- 같은 월드·설계에서 두 엔진이 엔진 동등성 수용 기준을 통과한다.

### 만드는 crate와 화면

- crate. `sim-core`(`engine::isaac`), `vehicle-model`(feature `isaac`), `world-export`(`isaac`, AirSim 인터페이스), `validation`(엔진 비교, 카메라 충실도). Python. `isaac/simi_isaac_ext`. 이미지. `containers/isaac`.
- 화면. Sim 시작 선택지에 엔진, Validation > 엔진 비교.

### 위험

- PX4와 Isaac Sim을 잇는 브리지 후보(Pegasus Simulator, rs_isaac_uav_sim)는 지원 판이 Isaac Sim 판보다 늦게 따라온다. S6-01이 측정으로 고른다.
- Isaac Sim 재배포는 NVIDIA AI Enterprise 라이선스가 걸린다. 그래서 `containers/isaac`은 Isaac Sim 자체를 싣지 않고, 설치기는 시뮬 PC에서 고객이 받은 Isaac Sim 이미지를 가리킨다.
- NuRec·Isaac 약관은 사용자가 법무 검토 없이 진행하기로 했다(2026-12-09). 법무 결정을 기다리는 관문은 없다. 기본 경로는 우리 출력기(3DGRUT USD)이고 NuRec은 선택 경로다.

#### S6-01 Isaac Sim 브리지 측정과 결정

- **기능.** 없음(기반).
- **의존.** S1-19.
- **만든다.**
  - `parity/engine/isaac_bridge_eval/`. 두 후보를 같은 시험으로 잰다. PX4 lockstep 유지, 표준 비행 점검 완주, 기체 2대 RTF, 지원 Isaac Sim 판, 라이선스, 우리 엔진 포트(센서 경로, 지상진실, 힘 연결)에 맞는 정도.
  - 판단 기록 `docs/decisions/isaac-bridge.md`. 고른 브리지, 판 고정, 드라이버 판 줄기.
  - 이것은 PoC가 아니다. 결과 코드는 버리지 않고 S6-02의 시험 틀이 된다.
- **검증.** 모든 PR 수준. 측정 스크립트를 다시 돌릴 수 있다. 판단 기록에 수치 표.
- **끝.** 브리지와 판이 근거와 함께 정해진다.

#### S6-02 Isaac Sim 엔진 구현

- **기능.** STU-38.
- **의존.** S6-01.
- **만든다.**
  - `containers/isaac/Dockerfile`(고객이 받은 Isaac Sim 이미지를 바탕으로 `simi_isaac_ext`와 브리지를 얹는다).
  - `isaac/simi_isaac_ext`. Isaac Sim 확장. 기체 생성·제거, lockstep 진행, 센서 출력 경로(카메라 RTSP, 짐벌), 지상진실 UDP(같은 `TruthFrame` 규약), 상태 이벤트. sim-core와는 gRPC가 아니라 JSON 줄 제어 소켓으로 말한다.
  - `sim_core::engine::isaac::IsaacEngine`이 `Engine` trait을 구현한다. 시작 선택지에 엔진과 판이 생긴다.
- **검증.** 운용 PR 수준. e2e `isaac_single_slot_takeoff`(독립 관찰자), `truth_frames_same_wire`(Python 쪽이 같은 바이트 벡터를 낸다).
- **끝.** 같은 Studio 흐름으로 Isaac Sim 실행이 뜨고 GCS에 붙는다.

#### S6-03 Isaac Sim simi-aero 연결과 기체 USD 출력기

- **기능.** STU-38.
- **의존.** S6-02.
- **만든다.**
  - `simi_isaac_ext.aero`. ctypes로 `libsimi_aero.so`의 C ABI를 불러 물리 스텝마다 힘을 건다. Gazebo와 같은 fixture를 지난다.
  - `vehicle_model::exporters::isaac`(feature `isaac`). SimModel에서 기체 USD(강체, 관절, 로터, 카메라, 짐벌)를 만든다. 모델 상세도를 출력기가 선언한다.
- **검증.** 계산 PR 수준. `isaac_ext/tests/test_aero_fixture.py`(Rust와 같은 벡터). `usd_exporter::tests::mass_inertia_match_simmodel`.
- **끝.** Isaac Sim 기체가 설계의 질량·관성·로터와 같은 `simi-aero` 힘으로 난다.

#### S6-04 Isaac Sim 월드 출력기 W3

- **기능.** STU-38.
- **의존.** S6-03, S2-19, S2-15.
- **만든다.**
  - `world_export::isaac`. UWP만 읽는다. 3DGRUT의 USD 산출물(`Gaussian { 3dgrut }`)을 시각 층으로 싣고, 충돌은 `CollisionMesh`와 `Dtm`을 USD로 낸다. 원점은 지리 좌표 기준이다. 큰 월드는 S2-30 타일 규칙을 같이 쓴다.
  - NuRec 컨테이너는 선택 경로로 쓸 수 있다. 기본 경로는 우리 출력기다. gsplat → USD 길은 3DGRUT 산출물이 품질 문턱을 넘지 못할 때의 대체로 남긴다.
  - Isaac Sim 자체는 기존 결정대로 설치본에 넣지 않는다.
  - 월드 충실도 W3를 실행 기록에 적는다. Gazebo는 W2까지다. S2-35가 합격하면 Gazebo W3를 다시 정한다.
- **검증.** 운용 PR 수준. e2e `w3_world_loads_and_collides`(Gaussian이 그려지고 충돌은 메시로 된다), `origin_round_trip_isaac`, `isaac_export_reads_only_uwp`.
- **끝.** 기준 현장 월드가 Isaac Sim에서 3DGRUT Gaussian으로 그려지고 충돌한다.

#### S6-05 엔진 간 비교

- **기능.** STU-45.
- **의존.** S6-04, S4-05.
- **만든다.**
  - `validation::engine_compare::run(design, world, scenario, seeds) -> Vec<ValidationRecord>`. 같은 입력을 두 엔진에서 돌려 지표별 차이를 `EngineCompare` 기록으로 남긴다.
  - 화면 `/studio/validation/records`에 엔진 비교 보기(지표별 두 값과 차이).
  - 연산 `POST /api/validation/v1/engine-compares`.
- **검증.** 운용 PR 수준. e2e `engine_compare_std_check`.
- **끝.** 같은 설계·월드·시나리오·seed의 두 엔진 결과 차이가 검증 기록으로 나온다.

#### S6-06 엔진 동등성 상시 시험

- **기능.** STU-38.
- **의존.** S6-05, S4-07.
- **만든다.**
  - `parity/engine/acceptance.rs`를 두 엔진으로 넓힌다. 표준 비행 점검 지표 차이가 합격 기준(`criteria/engine_parity@1.json`) 안, PX4 lockstep 유지, 엔진마다 기체 2대 RTF ≥ 0.95, GSD 확인 통과.
  - 엔진 판이나 출력기(`vehicle-model`, `world-export`, 플러그인)가 바뀌는 PR은 이 시험을 필수 검사로 건다(CI 경로 필터).
- **검증.** 단계 끝 수준의 일부. 야간 작업 초록.
- **끝.** 동등성 수용 기준이 상시 시험으로 돈다.

#### S6-07 S6 수용 시험

- **기능.** 없음(기반).
- **의존.** S6-06.
- **만든다.**
  - 기준 현장 월드와 대표 설계 셋으로 S6-06을 돌리고 결과를 단계 끝 보고로 남긴다.
- **검증.** 단계 끝 수준. skip 0. 사용자에게 화면 시연(Isaac Sim 실행 보기와 엔진 비교).
- **끝.** 같은 월드·설계에서 두 엔진이 동등성 수용 기준을 통과한다.

#### S6-08 AirSim·Project AirSim 출력기 인터페이스

- **기능.** 없음(기반).
- **의존.** S2-04, S2-15.
- **만든다.**
  - 뒤의 대상인 AirSim 계열이 UWP만으로 붙을 수 있게 인터페이스를 정해 둔다(사용자 2026-12-09). `world_export::target::AirSim`이 `WorldExporter`의 `needs`와 좌표 규칙(UE 단위 cm, 원점, 축 방향)만 구현하고 `export`는 `Unsupported`를 돌려준다.
  - 판단 기록 `docs/decisions/airsim-interface.md`. 실제 출력 코드는 없다.
- **검증.** 모든 PR 수준. `airsim_declares_needs_without_export`, `every_exporter_reads_only_uwp`(crate 그래프).
- **끝.** AirSim 대상이 레지스트리에 인터페이스로 보이고 출력은 미지원으로 답한다.

#### S6-09 엔진별 카메라 충실도 비교

- **기능.** 없음(기반).
- **의존.** S6-04, S2-33, S6-06.
- **만든다.**
  - 같은 보류 자세(S2-33 분할)에서 실제 사진과 시뮬 카메라 영상을 비교해 월드 W 축의 근거를 만든다. 시뮬 카메라를 보류 자세에 두고 같은 내부 매개변수로 찍는다. 하늘과 움직이는 물체는 마스크로 뺀다.
  - 결과 `ValidationRecord { kind: SensorFidelity }`. 엔진마다 PSNR, SSIM, GSD 차이, FHD FPS. 실행 기록의 충실도 근거에 붙는다.
- **검증.** 시뮬 PC 야간. `fidelity_record_per_engine`, `gsd_check_matches_plan`, `isaac_gaussian_camera_fhd_fps`(초기 목표 30 FPS. 합격 기준이 아니라 추적 지표).
- **끝.** 기준 현장 월드(정해지기 전에는 공개 데이터셋 보류 자세)에서 두 엔진의 카메라 충실도 기록이 나온다.

## S7. 자산 라이브러리, AI 검증, 벤치마크

### 목표

- 탐지 대상 자산을 하나의 라이브러리로 두고 시나리오, AI 검증, 합성 데이터가 함께 쓴다.
- GCS에서 받은 AI 모델을 시뮬 기체의 동반 컴퓨터에서 실기체와 똑같이 돌려 지상진실로 채점한다.
- 벤치마크 세트와 통합 사례를 제품 안에서 돌린다.

### 끝 조건

- 모델 하나의 시뮬 검증 기록이 서명된 파일로 나가 GCS 승인 화면에 증빙으로 들어간다.

### 만드는 crate와 화면

- crate. `world`(자산), `validation`(AI 지표, 벤치마크), `sim-core`(모델 설치).
- 화면. World > 자산, Validation > AI 검증, Validation > 벤치마크.

### 위험

- 무인 실행에서 모델을 동반 컨테이너에 넣는 진입점은 지금 `dxsky ai install`의 벤치 설치뿐이다. 출력과 출처 표시가 무인 실행에 맞지 않을 수 있다(부록 C-2).
- 탐지 결과의 시각은 동반 컴퓨터 시계다. 지상진실과 맞추려면 시계 관계가 필요하다(부록 C-4).

#### S7-01 탐지 대상 자산 라이브러리와 배치

- **기능.** STU-56.
- **의존.** S2-12, S3-05.
- **만든다.**
  - `world::assets`. 표 `assets`, `asset_versions`. 자산마다 종류(사람, 차량, 구조물), 외형(엔진별 메시·재질, glTF와 USD), 치수, 라벨 클래스, 출처와 라이선스, 버전. 라이선스가 불분명한 자산은 들이지 않는다(`license` 칸이 허용 목록 밖이면 거절).
  - 배치 `place(asset, world, pose) -> Placement`. 월드 지면 높이에 붙인다. 땅에 묻히거나 뜬 배치는 배치 때 `PlacementIssue::{Buried, Floating}`로 막는다(이슈 #556).
  - 월드 편집기에 자산 배치 도구, 시나리오 `TargetPlace`·`TargetMove` 이벤트 구현, 엔진 출력기에 자산 모델.
  - 연산 `GET/POST /api/world/v1/assets`, `POST /worlds/{id}/edits`의 `PlaceAsset`.
  - 화면 `/studio/world/assets`.
- **검증.** 모든 PR 수준. `assets::tests::buried_rejected`, `unknown_license_rejected`. e2e `target_visible_in_truth`(지상진실에 대상 자세가 있다).
- **끝.** 자산을 월드와 시나리오에 놓고 지상진실에서 위치를 본다.

#### S7-02 AI 모델 패키지 들여오기와 시뮬 동반 설치

- **기능.** STU-54.
- **의존.** S1-09. GCS 계획의 모델 목록(G5-21), 모델 파일 내려받기(G5-23).
- **만든다.**
  - `validation::ai::import_package(file) -> ModelRef { digest }`. GCS에서 내려받은 파일을 GCS 목록의 sha256과 맞춰 들여온다. 공용 검사 함수는 없다. 모델은 회사가 사내에서 시험한 뒤에만 올리므로 GCS도 형식과 크기만 본다(사용자 결정, 2026-12-08).
  - 무인 실행. 동반 컨테이너가 건강해지면 Studio가 패키지를 컨테이너 볼륨에 넣고 드론 진입점(`dxsky ai install`, 시뮬 기체라 벤치 설치 허용)을 부른다. 결과 코드를 읽어 실패면 실행을 `Failed { code: ModelInstallFailed }`로.
  - GCS가 붙은 실행은 GCS 배포 경로로 보낸다. Studio는 설치하지 않는다.
  - 연산 `POST /api/validation/v1/ai/models`, `GET /ai/models`.
- **검증.** 계약 PR 수준. `import_rejects_digest_mismatch`. e2e `model_installed_in_sim_companion`(동반 AI 상태가 그 digest를 활성으로 보고한다). 독립 검토 에이전트.
- **끝.** GCS에서 받은 모델이 시뮬 동반 컴퓨터에서 실기체와 같은 런타임으로 돈다.

#### S7-03 AI 검증 실행과 지표

- **기능.** STU-54.
- **의존.** S7-01, S7-02, S4-05.
- **만든다.**
  - AI 검증 묶음. 시나리오 묶음으로 시간대, 조명, 날씨, 고도, 짐벌 각, 바람, 대상 배치를 바꿔 돌린다.
  - `validation::ai::score(detections, truth, camera) -> AiMetrics`. 정답은 지상진실에서 투영한다. 지표는 정밀도, 재현율, 위치 오차(지상 좌표), 추론 지연, 조건별 분해다. 충실도 조합(월드·센서 단계)과 함께 `AiModel` 검증 기록으로 남긴다.
  - 탐지 결과는 동반 컨테이너의 탐지 기록(collect 탐지 형식)에서 읽는다. 시각은 동반 시계 관계로 sim 시각에 맞춘다.
  - 실비행 탐지 기록이 들여온 소티에 있으면 같은 조건 시뮬 결과와 비교한다.
- **검증.** 계산 PR 수준. 합성 시험 `perfect_detector_scores_one`, `offset_detector_position_error`. e2e `ai_validation_batch_small`.
- **끝.** 모델 하나의 조건별 탐지 성능이 라벨 없이 검증 기록으로 나온다.

#### S7-04 서명된 검증 기록 내보내기와 AI 검증 화면

- **기능.** STU-54.
- **의존.** S7-03. GCS 계획의 모델 승인 증빙 들여오기.
- **만든다.**
  - `validation::ai::export_signed(model, records) -> SignedValidationFile`. 파일 형식은 `record-api`의 모델 검증 기록 형식이다. Studio 서명 키(`simi-identity` ed25519)로 서명한다. GCS가 Studio 공개 키를 짝짓기 때 받아 둔다.
  - 화면 `/studio/validation/ai`. 모델 들여오기, 묶음 정의, 진행, 조건별 지표 표, 실비행 비교, 서명 파일 내보내기.
- **검증.** 안전·계약 PR 수준. `signed_file_verifies_with_paired_key`, `tampered_file_rejected`. `parity/e2e/ai_record_to_gcs_approval.rs`(GCS 승인 화면 API가 파일을 증빙으로 받는다). 독립 검토 에이전트.
- **끝.** 서명된 검증 기록이 GCS 승인 화면에 증빙으로 들어간다.

#### S7-05 벤치마크 세트와 통합 사례

- **기능.** STU-44.
- **의존.** S4-05, S4-06.
- **만든다.**
  - 벤치마크 세트를 Studio 데이터로 들여온다. 대표 기체 세트는 옛 `dev/sim_benchmark/vehicles.json`의 카탈로그 부품 이름 정의를 원천으로 쓴다.
  - 무인 실행 묶음으로 돌린다. 기준은 첫 실제 실행 결과로 채우고 손으로 적지 않는다.
  - 통합 사례. 같은 기체를 무풍·약풍·강풍에서 날리는 내장 묶음(이슈 #825).
  - 회귀 판정. 물리 모델이나 PX4 설정이 바뀐 뒤 기체별 지표가 기준을 벗어나면 표시한다.
  - 재구성 벤치마크는 S2-33으로 따로 둔다. 결과 형식(`ValidationRecord`)만 같이 쓴다.
  - 화면 `/studio/validation/benchmarks`. 연산 `POST /api/validation/v1/benchmarks/run`, `GET /benchmarks/{id}`.
- **검증.** 운용 PR 수준. e2e `benchmark_first_run_sets_baseline`, `regression_flagged`.
- **끝.** 벤치마크가 제품 안에서 돌고 기체별 회귀가 보인다.

#### S7-06 S7 수용 시험

- **기능.** 없음(기반).
- **의존.** S7-04, S7-05.
- **만든다.**
  - `parity/e2e/ai_validation_end_to_end.rs`. 기준 모델 하나를 GCS에서 내려받아 Studio로 들여오고, 묶음을 돌리고, 서명 파일을 GCS 승인 화면에 넣는다.
- **검증.** 단계 끝 수준. skip 0. 사용자에게 화면 시연.
- **끝.** 모델 하나의 시뮬 검증 기록이 GCS 승인 화면에 증빙으로 들어간다.

## S8. 합성 데이터

### 목표

- 시나리오와 무작위화 범위로 학습용 합성 데이터를 만든다. 라벨은 엔진이 지상진실에서 낸다.
- 데이터셋을 COCO·YOLO로 내보내고 출처를 검증 기록까지 잇는다.

### 끝 조건

- 데이터셋이 COCO·YOLO로 나가고, 데이터셋 해시에서 월드 버전·충실도·무작위화·seed·엔진 판, 그리고 그 데이터셋으로 학습한 모델의 AI 검증 기록까지 이어진다.

### 만드는 crate와 화면

- crate. `validation`(데이터셋), `sim-core`(라벨 출력), `world`. 이미지. `containers/synth`.
- 화면. Validation > 합성 데이터.

### 위험

- 사실적 렌더러(W3, Isaac Sim)가 기본이다. Isaac Sim 배포 결정이 늦어지면 Gazebo 데이터셋만 나가고 그렇다고 표시된다.

#### S8-01 합성 데이터 작업 정의와 무작위화

- **기능.** STU-55.
- **의존.** S7-01, S6-02.
- **만든다.**
  - `validation::synth::GenerationJob { scenario, randomization: Randomization, frames, seed, engine }`. 무작위화 범위는 시간대, 조명, 날씨, 카메라 사양·자세, 대상 종류·수·자세·배치, 지표 재질이다.
  - 작업은 스케줄러의 `SyntheticData` 클래스로 돈다. 실시간 실행에 양보한다.
  - 연산 `POST /api/validation/v1/datasets/jobs`, `GET /datasets/jobs/{id}`.
- **검증.** 모든 PR 수준. `randomization::tests::same_seed_same_samples`, `ranges_respected`.
- **끝.** 합성 데이터 작업을 정의하고 대기열에 넣는다.

#### S8-02 라벨 출력

- **기능.** STU-55.
- **의존.** S8-01.
- **만든다.**
  - 엔진 포트 `labels(slot, kinds)` 구현. Gazebo는 분할·경계 상자 카메라 센서, Isaac Sim은 Replicator 출력.
  - 라벨 종류. 2D·3D 경계 상자, 분할 마스크, 깊이, 대상 지리 좌표, 카메라 내부·외부 파라미터. 대상 지리 좌표는 지상진실에서 계산한다.
  - 출력은 작업 폴더의 프레임별 파일이고, `containers/synth`가 후처리(마스크 압축, 클래스 매핑)를 한다.
- **검증.** 운용 PR 수준. e2e `gazebo_bbox_contains_projected_truth`, `isaac_labels_same_schema`.
- **끝.** 두 엔진이 같은 형식의 라벨을 낸다.

#### S8-03 COCO·YOLO 내보내기, 출처, 화면

- **기능.** STU-55.
- **의존.** S8-02, S7-04.
- **만든다.**
  - `validation::synth::export(dataset, format: Coco | Yolo)`. 데이터셋에 버전과 내용 해시를 둔다. 월드 버전, 충실도 조합, 무작위화 설정, seed, 엔진 판을 manifest에 적는다. Gazebo 데이터셋은 그렇다고 표시한다.
  - 계보. AI 모델 들여오기(S7-02)가 패키지 manifest의 학습 데이터셋 해시를 읽어 검증 기록에 잇는다. manifest에 해시가 없으면 사람이 화면에서 연결한다.
  - 화면 `/studio/validation/datasets`. 작업 정의, 진행, 표본 보기(라벨 겹침), 내보내기, 계보.
- **검증.** 모든 PR 수준. `coco_schema_valid`(pycocotools로 읽기 시험), `yolo_labels_normalized`, `dataset_hash_stable`.
- **끝.** 데이터셋이 COCO·YOLO로 나가고 출처가 검증 기록까지 이어진다.

#### S8-04 S8 수용 시험과 끝 정의 검사

- **기능.** 없음(기반).
- **의존.** S8-03.
- **만든다.**
  - `parity/e2e/synthetic_dataset_lineage.rs`. 작은 데이터셋을 만들어 내보내고, 그 해시를 단 모델의 AI 검증 기록에서 데이터셋까지 거꾸로 따라간다.
  - `parity/check_studio_done.py`. 이 문서의 끝 정의 일곱 항목을 기계로 확인한다. 부록 A의 PR이 모두 합쳐졌는지(저장소의 PR 표), 각 수용 시험의 최근 야간 결과가 초록인지.
- **검증.** 단계 끝 수준. skip 0. 사용자에게 화면 시연.
- **끝.** Studio 끝 정의 일곱 항목이 검사 하나로 초록이다.

## 계획에서 정한 것

- 명세와 설계가 열어 둔 것 중 이 계획이 정한 것이다. 바꾸려면 해당 PR 전에 정한다.
  1. 웹 공용 패키지는 git submodule로 쓴다. GCS 릴리스의 `pnpm pack` 묶음은 쓰지 않는다(저장소 레이아웃, S0-01).
  2. 시나리오 형식은 Studio의 `scenario-api`가 정한다. WorldPackage 안에서 시나리오는 GCS가 읽지 않는 불투명 항목이다. 시나리오가 S3·S5·S7에서 자주 바뀌는데 그때마다 simi-gcs 판을 올리지 않기 위해서다(S1-01, S2-15).
  3. Studio 저장소에 `*-api` 두 개를 더 둔다. `scenario-api`와 `validation-api`다(crate 표).
  4. 카탈로그 편집은 Studio의 `catalog-edit` crate다. 항목표와 부품 종류는 공용 `catalog`에 있으므로 그 변경은 simi-gcs PR로 낸다(S0-06).
  5. Studio 화면은 시뮬 PC 80번 `http://<시뮬 PC>/studio/`다. 슬롯은 16개(47100~47163)이고 슬롯마다 네 번째 포트(47103 + 4n)는 예약만 한다.
  6. OpenMVS가 조밀 재구성, 메시 다듬기, 텍스처의 첫 엔진이다. 우리 단계는 진정사영상만 만든다(S2-09, S2-20).
  7. Isaac Sim은 설치본에 넣지 않는다. 설치기는 고객이 NVIDIA에서 받은 이미지를 가리킨다(S6-02). 사용자가 법무 검토 없이 진행하기로 했다(2026-12-09).
  8. 지상진실은 우리 C++ 플러그인과 고정 UDP 규약으로 낸다. Isaac Sim 확장도 같은 바이트를 낸다(S1-04, S6-02).
  9. `simi-aero`는 S1에서 만든다. S0의 조합 계산은 지금 상수 밀도를 쓰고, S1-05가 항력·지면 효과·간섭을, S3-01이 밀도를 `simi-aero`로 옮긴다. 기본 조건 결과는 그대로다.
  10. 바람 재생 경향의 문턱(풍속 상관 0.8, 평균 풍향 차 20°)은 시작 값이다. S3-08이 첫 실측 뒤 기준 파일로 고정한다.
  11. AI 검증 기록 파일은 Studio 키로 서명하고, GCS는 짝짓기 때 받은 Studio 공개 키로 확인한다(S7-04).
  12. 무인 실행에서 동반 컨테이너와 지상진실은 같은 시뮬 PC의 벽시계를 쓴다. 그래서 탐지 기록 시각을 따로 맞추지 않아도 된다. GCS가 붙은 실행만 두 PC 시계 차이를 쓴다(S1-13, S7-03).
  13. 월드 엔진(사용자 승인 2026-12-09). 장면은 한 번 재구성하고 모든 출력은 UWP만 읽는다. 출력기는 `world-export`에 두고 허용 의존은 `world-api`, `simi-geo`뿐이다(S2-04). 엔진은 레지스트리 항목으로만 부르고, 기본 엔진이 품질 문턱을 넘지 못할 때만 대체로 간다(S2-18). 남의 연구 코드는 판 고정 컨테이너로만 부른다.
  14. 엔진은 품질, 성능, 맞음새로 고른다. 라이선스는 정보로 싣고 항우연 납품 전에 검토한다(사용자 2026-12-09). 첫 판의 라이선스 관문은 없다.
  15. 수직 datum. 저장은 WGS84 타원체고, GCS로 가는 지형은 EGM2008(G4-05와 같은 격자), 국내 보고와 검사점 비교는 KNGeoid18이다. 변환은 S2-21 한 모듈이 한다.
  16. 시간·FPS 수치(첫 월드 48 h, 최적화 뒤 12 h, Gazebo 출력 10분, Isaac 출력 20분, Gaussian 카메라 FHD 30 FPS, 현장 분석 소티당 10분)는 초기 목표다. 합격 기준이 아니라 S2-33이 매주 추적하는 지표다. RTX 4060 8 GB에서 OOM 없이 끝나는 것은 합격 기준이다(`vram_constrained_budget_completes`).
  17. 재촬영 분석은 현장 GCS가 먼저다(G6-20). Studio 분석(S2-31)은 같은 `capture-quality`를 쓰는 보조 경로이고 비행할 수 있는 임무를 만들지 않는다.
- 사용자가 정할 것.
  1. 기준 현장은 정했다(사용자 2026-12-09). 국내 기준은 공개 데이터셋 `kr_skku_library`이고, 정확도와 1 km² 규모는 항우연 첫 실제 촬영을 `reference_site_v1`로 지정해 잰다. 남은 일은 `reference_site_v1`이 될 촬영을 고르는 것이다.
  2. KNGeoid18 격자 파일을 설치본에 넣어도 되는지. S2-01 전에 국토지리정보원 약관을 확인한다.
  3. 기상청 원자료 연동. 정해지기 전에는 파일 들여오기만 한다(S3-02).

## GCS에 기대는 것

- Studio는 GCS가 끝난 뒤에 만든다. 아래는 Studio가 GCS 쪽에 이미 있다고 보는 능력이다. GCS 계획의 PR 번호 대신 능력 이름으로 적는다.
- "처음 필요한 PR"은 그 능력이 없으면 시작할 수 없는 Studio PR이다.

| GCS 쪽 능력 | Studio가 쓰는 방식 | 처음 필요한 PR | GCS PR |
| --- | --- | --- | --- |
| GCS 계획: 공용 기반 crate 판 태그(`simi-wire`, `simi-identity`, `simi-mavlink`, `simi-geo`, `simi-store`, `simi-http`, `cli-sandbox`) | `[workspace.dependencies]` git 태그, submodule 같은 커밋 | S0-01 | G1-01, G1-04, G2-01, G2-02, G2-05, G2-16, G6-13 |
| GCS 계획: 화면 패키지 소스(`ui`, `map`, `scene3d`, `i18n`, `auth`)가 태그 커밋의 `web/packages/`에 있음 | submodule을 pnpm workspace에 넣는다 | S0-02 | G0-07, G0-08, G2-20 |
| GCS 계획: 계정과 로그인(`accounts`, `@simi/auth`), 제품 이름과 CLI를 바이너리가 정할 수 있음 | `simi-studio` 조립, `reset-password` | S0-03 | G2-03, G2-20 |
| GCS 계획: 카탈로그 crate(저장, 읽기, 부품 종류, 항목표) | `catalog-edit`가 그 위에 쓰기를 얹는다. 항목표 변경은 simi-gcs PR | S0-06 | G5-01 |
| GCS 계획: 카탈로그 스냅샷 형식과 GCS 들여오기(추가만) | Studio가 스냅샷을 만든다 | S0-10 | G5-02 |
| GCS 계획: `VehicleDesign` 형식(`design-api`)과 GCS 들여오기·설계 연결 | Studio가 설계 파일을 만든다 | S0-15 | G5-10 |
| GCS 계획: 설정 마법사가 설계의 파라미터 제안 파일을 현재 FC 값과 나란히 보이고 고른 것만 씀 | Studio가 제안 파일을 낸다 | S0-17 | G5-18 |
| GCS 계획: 독립 관찰자(`parity/observer`) | Studio e2e가 submodule에서 그대로 쓴다 | S1-03 | G0-04 |
| GCS 계획: 드론 SW 번들 검사(release digest, 서명) | 동반 이미지 manifest를 확인한다 | S1-09 | G1-02, G5-29 |
| GCS 계획: 시뮬 기체 붙이기(`sim-api` 연산 전부와 feature `client`. sysid 할당과 충돌 검사, 링크 열기·닫기, 동반 페어링, 시뮬 카메라 등록, 영상 시작, relay 경로, 정리) | `sim-host-http`가 호출한다 | S1-09 | G5-20 |
| GCS 계획: 시뮬 영상 경로(relay 경로를 MediaMTX에 반영, 시뮬 PC 47102 + 4n에서 RTSP로 당김) | 영상 경로 등록 | S1-10 | G6-14 |
| GCS 계획: 서비스 토큰(발급, 폐기, 시뮬 붙이기 범위, 감사 행위자) | 짝짓기 때 받는다 | S1-12 | G5-19 |
| GCS 계획: 두 PC 짝짓기(10자 Crockford base32 코드, mDNS 광고 `_simi-gcs._tcp`, 인증서 고정, 제품 사이 TLS 리스너 8443) | `sim-host-http::pair` | S1-12 | G5-19 |
| GCS 계획: 연결 점검 응답(HEARTBEAT·동반·RTSP 수신을 API로 되돌림, GCS PC의 Windows 네트워크 프로필 보고)과 시계 왕복 | `sim-host-http::check`, 원인 분류, 시계 차이 | S1-13 | G5-19 |
| GCS 계획: 시뮬 기체 표시(OPS-28) | 붙인 기체에 시뮬 표시가 뜨는지 e2e가 본다 | S1-14 | G5-20 |
| GCS 계획: `simi-geo`의 수직 datum 계약 타입(타원체고, KNGeoid18 정표고, 고도 기준) | 월드 모든 층과 원점이 싣는다 | S2-01 | G2-16 |
| GCS 계획: 지형 래스터 읽기 `simi-geo::raster`. W1 바탕의 VWorld 건물 조회는 Studio `world`가 맡는다. GCS도 월드 캡처 고리 계획용으로 V-World 건물 층을 받는다(G4-20) | W1 바탕, WorldPackage 지형 층 | S2-03 | G4-05 |
| GCS 계획: 월드 캡처 임무(MIS-34, MIS-39, MIS-47). 촬영 명세(`CaptureManifest`, 촬영 품질 보고, 프로필 표지)가 소티 아카이브에 실림 | 재구성 입력 | S2-06 | G4-08, G4-23, G4-33 |
| GCS 계획: 사진별 촬영 기록(`record-api::CaptureRecord`, `captures.jsonl`, 보정 파일, 신뢰도) | 재구성 입력, 위치 사전 값 가중치 | S2-06 | G6-18 |
| GCS 계획: `capture-quality` crate(`assess`, `plan_reshoot`, COLMAP 희소 모델 읽기, `preview@1.toml`) | 사무실 품질 분석, Preview 모드 표 | S2-17 | G6-19 |
| GCS 계획: 재촬영 요청 형식(`world-api::reshoot`)과 8443 받기, 안전 검사, 운용자 승인 | 사무실 분석이 요청을 보낸다 | S2-31 | G4-34, G5-19 |
| GCS 계획: `simi-predictor`와 Pi3X ONNX 모델 | 사무실 분석의 예측기 단계 | S2-31 | G6-21 |
| GCS 계획: 리허설 연산 `sim-api::rehearsal`과 GCS 요청(MIS-44) | Studio가 요청을 받아 실행한다 | S3-09 | G4-27 |
| GCS 계획: Universal World Package 판 1 형식(`world-api`, 시나리오는 불투명 산출물)과 GCS `Gcs` 프로필 들여오기(MIS-29) | Studio가 패키지를 만든다 | S2-01 | G4-06 |
| GCS 계획: 비행 기록(`record-api` 소티 아카이브 형식, 내보내기 REC-23), 시뮬 소티 구분(REC-05) | 비행 기록 들여오기, 재현 | S4-03 | G6-11, G6-04 |
| GCS 계획: 모델 파일 내려받기(DEP-06)와 목록의 sha256 | AI 모델 들여오기 | S7-02 | G5-21, G5-23 |
| GCS 계획: 모델 검증 기록 형식(`record-api`)과 승인 화면 들여오기(DEP-04), Studio 공개 키 신뢰 | 서명된 검증 기록 내보내기 | S7-04 | G5-22 |

- GCS 계획의 "Studio가 기대는 것" 표와 맞췄다. 마지막 칸이 그 능력을 만드는 GCS PR이다.

## 부록 A. 기능 덮기

- Studio 기능 58개와 GCS·Studio 기능 8개다. PR 칸은 그 기능을 끝내는 PR이다. 기능의 다른 부분을 맡는 PR은 부록 B에 있다.
- STU-35(시뮬 기체 만들기 마법사)는 제품이 GCS인 폐기 기능이라 GCS 계획이 덮는다. Studio에서는 실행을 설계·월드·출발점으로 만들고(S1-08) GCS 등록부 항목은 붙일 때 생기므로(S1-14) 이 마법사가 필요 없다.

| ID | 기능 | 단계 | PR |
| --- | --- | --- | --- |
| PLT-01 | 로그인·로그아웃·세션 | S0 | S0-04 |
| PLT-02 | 첫 관리자 만들기 | S0 | S0-04 |
| PLT-03 | 가입 신청과 관리자 승인 | S0 | S0-04 |
| PLT-04 | 사용자 관리(역할·비밀번호 재설정·삭제) | S0 | S0-04 |
| PLT-05 | 내 비밀번호 변경과 강제 변경 | S0 | S0-04 |
| PLT-08 | 서버 CLI 비밀번호 재설정 | S0 | S0-03 |
| PLT-40 | API 오류 표시와 재시도 | S0 | S0-04 |
| MIS-44 | 비행 전 시뮬 리허설 | S3 | S3-09 |
| STU-01 | 부품 종류와 입력 항목표 | S0 | S0-06 |
| STU-02 | 부품 목록과 상세 | S0 | S0-11 |
| STU-03 | 사용자 부품 등록·이름 변경·삭제 | S0 | S0-11 |
| STU-04 | 부품 값 버전과 물리 검사 | S0 | S0-11 |
| STU-05 | 카탈로그 적재와 카탈로그로 전환 | S0 | S0-09 |
| STU-06 | 부품 사진 | S0 | S0-08 |
| STU-07 | 부품 근거와 신뢰 정보 | S4 | S4-11 |
| STU-08 | 항공전자·동반 컴퓨터 부품 | S0 | S0-06 |
| STU-09 | 카탈로그 스냅샷 내보내기·들여오기 | S0 | S0-10 |
| STU-10 | 저장소 없음 상태 | S0 | 폐기 |
| STU-11 | 기체 사양 목록과 상세 | S0 | S0-18 |
| STU-12 | 완성 기체 값 사양과 버전 | S0 | S0-18 |
| STU-13 | 부품 조합 계산 미리보기 | S0 | S0-19 |
| STU-14 | 부품 조합으로 사양 저장 | S0 | S0-19 |
| STU-15 | 사양 신뢰 정보 | S4 | S4-11 |
| STU-16 | VehicleDesign 문서 | S0 | S0-15 |
| STU-17 | 엔진 출력기: Gazebo SDF와 PX4 airframe | S0 | S0-16 |
| STU-18 | 공력·지면 효과·로터 간섭·유입류 모델 | S1 | S1-06 |
| STU-19 | 보정 프로필 | S5 | S5-06 |
| STU-20 | 설계 값을 실기체 설정 제안으로 | S0 | S0-17 |
| STU-21 | 월드 목록과 기본 월드 | S2 | S2-13 |
| STU-22 | SDF 월드 올리기·삭제 | S2 | S2-02 |
| STU-23 | 월드 모델 묶음 | S2 | S2-02 |
| STU-24 | 촬영으로 월드 만들기 | S2 | S2-10 |
| STU-25 | 환경 조건과 바람 | S3 | S3-06 |
| STU-26 | 시나리오 | S3 | S3-06 |
| STU-27 | WorldPackage 내보내기 | S2 | S2-15 |
| STU-28 | 시뮬 시작 선택지 | S1 | S1-17 |
| STU-29 | 시뮬 실행 시작·정지 | S1 | S1-08 |
| STU-30 | 시뮬 실행 상태와 로그 | S1 | S1-17 |
| STU-31 | 시뮬 동반 컴퓨터 페어링 | S1 | S1-09 |
| STU-32 | 공유 월드(여러 기체 한 월드) | S1 | S1-11 |
| STU-33 | 시뮬 카메라·짐벌·영상 | S3 | S3-07 |
| STU-34 | GCS에 시뮬 기체 붙이기 | S1 | S1-14 |
| STU-36 | 펌웨어 종류·판 고르기 | S1 | S1-02 |
| STU-37 | 무인 자동 실행 | S4 | S4-05 |
| STU-38 | 엔진 포트와 두 엔진(Gazebo 먼저, Isaac Sim 다음) | S6 | S6-06 |
| STU-39 | 시뮬 비행 점검 | S4 | S4-04 |
| STU-40 | 검증 기록과 합격 기준 | S4 | S4-01 |
| STU-41 | 지상진실 기록 | S4 | S4-02 |
| STU-42 | 비행 기록 들여오기 | S4 | S4-03 |
| STU-43 | 설계 대비 평가 보고서 | S4 | S4-06 |
| STU-44 | 벤치마크 세트와 통합 검증 사례 | S7 | S7-05 |
| STU-45 | 엔진 간 비교 | S6 | S6-05 |
| STU-46 | 물리 재현 | S5 | S5-02 |
| STU-47 | System Identification | S5 | S5-06 |
| STU-48 | 응용 검증: GSD·촬영 범위·지오태그 | S4 | S4-07 |
| STU-49 | 시뮬 PC와 GCS 연결·짝짓기·연결 점검 | S1 | S1-18 |
| STU-50 | 실측 재현 비행 | S5 | S5-05 |
| STU-51 | 실행 보기 | S4 | S4-09 |
| STU-52 | 월드 정확도 보고서 | S2 | S2-11 |
| STU-53 | 공개 데이터 바탕 지형·건물 | S2 | S2-03 |
| STU-54 | AI 모델 시뮬 검증 | S7 | S7-04 |
| STU-55 | 학습용 합성 데이터 생성 | S8 | S8-03 |
| STU-56 | 탐지 대상 자산 라이브러리 | S7 | S7-01 |
| STU-57 | 월드 편집과 Blender·CAD 왕복 | S2 | S2-14 |
| STU-58 | 재구성 처리 모드 | S2 | S2-18 |
| STU-59 | 재촬영 회차와 증분 반영 | S2 | S2-32 |

## 부록 B. 기능 행이 가리키지 않는 PR

- 두 무리다. 기능 없이 기반만 만드는 PR, 그리고 기능의 일부를 맡고 그 기능의 행은 마무리 PR을 가리키는 PR이다.

### 기반 PR

| PR | 만드는 것 |
| --- | --- |
| S0-01 | 저장소, workspace, CI, crate 그래프 검사, 공용 고정 검사 |
| S0-02 | web monorepo, Studio 앱 틀, API 생성 |
| S0-05 | `simi-dev` 올인원 바이너리 |
| S1-19 | S1 수용 시험(두 PC 동반 임무, Gazebo 단독 엔진 수용, ArduPilot 설계 SITL) |
| S2-05 | 작업 컨테이너 규약, COLMAP·OpenMVS·3DGRUT·gsplat 이미지 |
| S2-30 | 실행 중 타일 스트리밍 |
| S2-33 | 벤치마크와 충실도 검증 하네스(Ubuntu, WSL2) |
| S2-34 | GLUEMAP 대체 SfM |
| S2-35 | Gazebo Gaussian 카메라 렌더러(R&D 트랙, 끝 정의 밖) |
| S2-36 | Gaussian 표면 기하 후보 |
| S6-08 | AirSim·Project AirSim 출력기 인터페이스 |
| S6-09 | 엔진별 카메라 충실도 비교 |
| S2-16 | S2 수용 시험(기준 현장 월드, 전선 충돌) |
| S3-08 | S3 수용 시험(바람 재생 경향, 이벤트 전부) |
| S4-12 | S4 수용 시험(기준 현장 실비행 재현) |
| S5-07 | S5 수용 시험(독립 검증 신뢰 범위 표) |
| S6-01 | Isaac Sim 브리지 측정과 결정 |
| S6-07 | S6 수용 시험(두 엔진 동등성) |
| S7-06 | S7 수용 시험(AI 검증 기록이 GCS 승인으로) |
| S8-04 | S8 수용 시험과 끝 정의 검사 |

### 기능의 일부를 맡는 PR

| PR | 맡는 기능 | 기능을 끝내는 PR |
| --- | --- | --- |
| S0-07 | STU-02, STU-03, STU-04 백엔드 | S0-11 |
| S0-12 | STU-13 질량 특성, fixture 덤프 | S0-19 |
| S0-13 | STU-13 추진계, 호버, 응답 | S0-19 |
| S0-14 | STU-11, STU-12 백엔드 | S0-18 |
| S1-01 | STU-29 상태 기계, STU-38 엔진 포트 | S1-08, S6-06 |
| S1-03 | STU-38 Gazebo 구현 | S6-06 |
| S1-04 | STU-41 지상진실 스트림, 실시간 배수 | S4-02 |
| S1-05 | STU-18 공력 모델 | S1-06 |
| S1-07 | STU-26 링크 에뮬레이터 | S3-06 |
| S1-10 | STU-33 카메라, 짐벌, 영상 경로 | S3-07 |
| S1-12 | STU-49 짝짓기 | S1-18 |
| S1-13 | STU-49 연결 점검, 시계 | S1-18 |
| S1-15 | STU-37 스케줄러 | S4-05 |
| S1-16 | STU-39 판정과 표준 점검 실행 | S4-04 |
| S2-01 | STU-21 월드 저장과 층 | S2-13 |
| S2-04 | STU-24 `world-export`와 Gazebo 출력기 | S2-10 |
| S2-06 | STU-24 들여오기 | S2-10 |
| S2-07 | STU-24 COLMAP 4.x SfM과 품질 문턱 | S2-10 |
| S2-08 | STU-24 지표 분류 | S2-10 |
| S2-09 | STU-24 진정사영상과 gsplat 기준선 | S2-10 |
| S2-17 | STU-58 처리 모드 표 | S2-18 |
| S2-19 | STU-24 3DGRUT Gaussian 층 | S2-10 |
| S2-20 | STU-24 OpenMVS 기하·텍스처, 센서·충돌 메시 | S2-10 |
| S2-21 | STU-24 층 정렬과 공통 CRS | S2-10 |
| S2-22 | STU-24 적응 타일 | S2-10 |
| S2-23 | STU-24 경계 융합 | S2-10 |
| S2-24 | STU-24 out-of-core | S2-10 |
| S2-25 | STU-24 체크포인트와 재개 | S2-10 |
| S2-26 | STU-24 산출물 캐시 | S2-10 |
| S2-27 | STU-59 증분 재구성 | S2-32 |
| S2-28 | STU-24 의존 추적 | S2-10 |
| S2-29 | STU-24 재구성 자원 스케줄러 | S2-10 |
| S2-31 | STU-59 사무실 품질 분석 | S2-32 |
| S2-12 | STU-57 편집 연산과 왕복 | S2-14 |
| S3-01 | STU-25 환경 조건 | S3-06 |
| S3-02 | STU-25 A1 바람 | S3-06 |
| S3-03 | STU-25 A2 바람 | S3-06 |
| S3-04 | STU-26 시나리오 정의 | S3-06 |
| S3-05 | STU-26 시나리오 실행기 | S3-06 |
| S4-08 | STU-50 재현 생성과 비교 | S5-05 |
| S4-10 | STU-50 Validation 화면 | S5-05 |
| S5-01 | STU-19 보정 프로필과 장부 | S5-06 |
| S5-03 | STU-47 SysID 계산 | S5-06 |
| S5-04 | STU-26 거리 기반 링크 C2, 센서 노이즈 S2 | S3-06 |
| S6-02 | STU-38 Isaac Sim 구현 | S6-06 |
| S6-03 | STU-38 Isaac Sim 공력과 기체 USD | S6-06 |
| S6-04 | STU-38 Isaac Sim 월드 W3 | S6-06 |
| S7-02 | STU-54 모델 들여오기와 설치 | S7-04 |
| S7-03 | STU-54 실행과 지표 | S7-04 |
| S8-01 | STU-55 작업 정의 | S8-03 |
| S8-02 | STU-55 라벨 출력 | S8-03 |

## 부록 C. 드론 쪽 요구

- 드론 SW가 바뀌어야 끝나는 일이다. `simi-drone` 계획을 쓸 때 이 목록에서 시작한다. 그 전까지 Studio는 지금 `dx-sky_drone`으로 만들고 시험하며, 항목마다 적은 임시 동작을 쓴다.
- 드론 wire 계약은 지금 바이트 그대로다. 시뮬 슬롯은 지금 `dx-sky_drone` 동반 이미지를 돌리고 Studio는 계약 바이트를 만지지 않는다. `simi-drone`을 만들 때 계약은 GCS와 함께 바뀔 수 있고, 두 판을 함께 받는 기간은 두지 않는다. Studio 쪽 영향은 새 드론 커밋의 동반 이미지를 쓰는 것뿐이다. 그때 Studio의 시나리오 e2e와 재현 비행 비교가 새 드론 SW의 수용 시험이 된다.

| # | 요구 | 왜 | 그때까지 Studio가 하는 일 | 관련 PR |
| --- | --- | --- | --- | --- |
| C-1 | PX4 기본 로그 설정에 바람 추정 주제(`wind`)를 넣는다. 없으면 드론 저장소의 로거 주제 설정에 더한다 | 재현 비행의 바람(A2)이 FC 로그에서 온다. 풍속계가 없다 | 들여온 ULog에 주제가 없으면 `NoWindTopic`으로 알리고, 그 비행은 기상청 파일로 만든 A1으로 재현하며 충실도에 A1이라고 적는다 | S3-03, S4-08 |
| C-2 | 무인 검증용 모델 설치 진입점. `dxsky ai install`에 기계가 읽는 출력(`--json`)과 출처 표시 `sim_validation`을 두거나, 컨테이너 시작 때 설치할 패키지 경로를 환경 변수로 받는다 | 무인 실행은 GCS 배포 경로가 없다. 검증 경로와 운용 경로가 같아야 한다 | 동반 컨테이너가 건강해지면 지금 진입점의 벤치 설치(시뮬 기체라 허용됨)를 부르고 종료 코드로 판정한다. 슬롯 출처가 `local_bench`로 남는 것을 검증 기록의 한계 칸에 적는다 | S7-02 |
| C-3 | 동반 컴퓨터(Jetson) 실측 전력을 건강 정보와 소티 채널에 싣는다 | 동반 컴퓨터 전력이 호버 전류, 비행시간, 시뮬 배터리 계산에 들어간다. 데이터시트 값만으로는 검증할 수 없다 | 카탈로그 `companion_computer` 부품의 데이터시트 전력을 근거 등급 `datasheet`로 쓴다. SysID가 배터리 내부 저항에 섞어 흡수하고 한계 칸에 적는다 | S0-06, S5-03 |
| C-4 | 탐지·추적 기록을 GCS 없이도 꺼낼 수 있게 하고, 시각을 FC 시계 또는 UTC와의 관계와 함께 남긴다 | 무인 AI 검증은 GCS 없이 돈다. 실비행 탐지 기록을 시뮬 결과와 비교하려면 시각이 맞아야 한다 | 무인 실행은 동반 컨테이너의 탐지 spool 볼륨을 Studio가 읽는다. 같은 시뮬 PC 벽시계를 쓰므로 지상진실과 바로 맞춘다. 실비행 비교는 GCS 소티 아카이브의 탐지 기록만 쓴다 | S7-03 |
| C-5 | 드론 벤치의 지상진실(`sitl/truth/gztruth`)을 Studio `TruthFrame` 규약으로 낸다 | 벤치 기록과 Studio 기록을 같은 검증 도구로 본다 | 벤치 기록은 들여오지 않는다. Studio는 자기 지상진실 플러그인만 쓴다 | S1-04 |
| C-6 | 가상 카메라(`sitl/vcam`의 gzcam, gzjoint, vsiyi)를 동반 이미지처럼 커밋마다 이미지로 만들고 서명 manifest에 싣는다 | 가상 카메라는 기체 하드웨어 자리라 드론 커밋과 같이 바뀐다 | `containers/vcam`이 같은 드론 커밋 소스로 이미지를 만든다 | S1-10 |
| C-7 | 동반 컴퓨터가 다른 PC의 GCS와 쓰일 때 localhost 가정이 없는지 확인하고, 있으면 없앤다 | 두 PC 구성이 기본이다. 옛 제약은 GCS 쪽 코드(`sitl_instance_service.py:804`)에 있었다 | S1-09가 GCS 주소를 환경 변수로 넣어 확인한다. 드론 쪽 가정이 나오면 여기 적고 그 동작만 우회한다 | S1-09 |
| C-8 | 가상 카메라 고장(`VSIYI_SD_UNREADABLE`, `VSIYI_FREEZE_AFTER_PHOTO`, `VSIYI_SHUTTER_LOSS`, `VSIYI_MEDIA_DROP`)을 실행 중에 켜고 끄는 제어 입구 | 시나리오 이벤트가 sim 시각에 맞춰 걸려야 한다 | 탑재 장비 고장은 슬롯 시작 때만 건다. 실행 중 요청은 `EventRequiresRestart`로 거절한다 | S3-05 |
| C-9 | 실기체와 같은 펌웨어 판의 PX4 SITL 이미지와 파라미터를 드론 저장소 릴리스(`Dockerfile.px4`)가 판·sha256과 함께 낸다 | 시뮬 기체는 같은 펌웨어 판의 SITL 빌드여야 한다 | Studio 이미지 목록이 PX4 1.17.0 + Gazebo Jetty SITL 이미지를 자체 레시피로 만들고 판·sha256을 기록한다 | S1-02 |
| C-10 | 드론 wire 계약 판 전환 | 지금은 바이트 그대로 둔다. `simi-drone`에서 GCS와 함께 바꾼다 | 아무것도 하지 않는다. 동반 이미지가 바뀌면 같은 시나리오와 재현 비교를 다시 돌린다 | S1-09, S4-12 |
