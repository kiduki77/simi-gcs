# 제안. Universal Real-to-Sim World Engine 계획 변경안

- 상태. **승인 대기.** 사용자가 승인하기 전에는 이 문서의 어떤 단위도 구현하지 않는다. 승인되면 `simi-gcs.md`, `simi-studio.md`, `../design/sim-to-real.md`를 고치는 계획 PR을 따로 낸다.
- 작성일 2026-12-09. 근거는 사용자 결정(2026-12-09)과 이 문서의 라이선스 확인 표다.
- 비교 기준. `main`의 `simi-studio.md` S2·S6, `simi-gcs.md` G4·G6, 그리고 아직 합쳐지지 않은 PR #80(`g4-plan-mission-business`)의 G4-18~G4-32다. 이 제안은 PR #80이 합쳐진다고 보고 쓴다.

## 0. 목표와 원칙

- 목표는 시뮬레이터 하나에 묶인 월드 생성기가 아니라 Universal Real-to-Sim World Generation Engine이다.
- 장면은 한 번 재구성한다. 모든 시뮬레이터 출력은 저장된 재구성을 다시 쓴다.
- 출력기는 Universal World Package(이하 UWP)에만 기댄다. 월드 저장소나 재구성 단계의 내부를 읽지 않는다.
- 비상업 라이선스 기술은 제품 파이프라인에 들이지 않는다. 연구 모드는 그 라이선스가 허락하는 안에서만 쓴다.
- 시뮬레이터는 Gazebo가 첫째, Isaac Sim이 둘째다. AirSim과 Project AirSim은 인터페이스만 정한다.
- Gazebo Gaussian 카메라 렌더러는 별도 R&D 트랙이다. S2 끝 조건에 들어가지 않는다.
- 재촬영 피드백은 착륙 뒤 분석이 먼저다. 비행 중 분석은 뒤의 단위다.
- 모든 재촬영 임무는 GCS 안전 검사와 운용자 승인을 지난다. Studio는 비행할 수 있는 임무를 만들지 않고 요청만 보낸다.
- 처음부터 완성형을 만든다. PoC를 두지 않는다. 위험은 만드는 순서의 앞자리와 상시 벤치마크로 다룬다.

### 이 제안이 지키는 구조 규칙

- 출력기는 새 crate `world-export`에 둔다. 허용 의존은 `world-api`와 `simi-geo`뿐이다. `crate_graph.toml`이 이 규칙을 검사하므로, 출력기가 `world` 내부를 읽으면 CI가 실패한다.
- 엔진은 레지스트리 항목으로만 부른다. 라이선스 표지가 `Commercial`이 아닌 엔진의 산출물은 제품 범위 UWP에 실리지 않는다(`UwpError::LicenseScope`). 사람이 기억할 규칙이 아니라 내보내기 함수가 거부하는 규칙이다.

## 라이선스 확인 표

- 2026-12-09에 각 저장소의 LICENSE 파일과 Hugging Face 모델 카드를 읽고 확인했다. 굵게 쓴 줄은 원문을 직접 내려받아 대조했다.
- 판정 기준. 제품 파이프라인은 상업 사용이 허락된 것만 들인다. "조건부"는 코드는 되지만 가중치나 의존이 막는 경우다. 확인하지 못한 것은 "미확인"이고 비상업과 같이 다룬다.

| 대상 | 코드 라이선스 | 가중치·의존 | 제품 사용 | 출처와 인용 |
| --- | --- | --- | --- | --- |
| **COLMAP 4.x**(4.2.1) | BSD-3 | 의존은 따로. CGAL을 넣어 빌드하면 GPL 조건이 붙는다 | 가능. CGAL 없이 빌드 | github.com/colmap/colmap LICENSE "The COLMAP library is licensed under the new BSD license." |
| GLOMAP | BSD-3 | 없음. COLMAP 4의 global mapper로 옮겨졌고 저장소는 2026-03-09에 보관됨 | 가능(COLMAP 안에서) | github.com/colmap/glomap README |
| GLUEMAP(colmap/gluemap) | BSD | 기본 백본 Pi3는 비상업. LightGlue, Doppelgangers++(MASt3R 계열), VGGSfM, SALAD의 라이선스는 미확인 | 조건부. 기본 설치는 연구 전용 | README "GLUEMAP is licensed under the new BSD license." 같은 README가 의존이 라이선스를 바꿀 수 있다고 적는다 |
| Pi3, Pi3X | BSD-3 | 가중치 CC BY-NC 4.0 | 불가 | github.com/yyfz/Pi3 "Model Weights: CC BY-NC 4.0 (Strictly Non-Commercial)" |
| VGGT | VGGT License v1(자체) | `VGGT-1B` 가중치 CC BY-NC 4.0. `VGGT-1B-Commercial`은 신청제이고 군사 용도 제외 | `VGGT-1B` 불가. Commercial 판은 조건부 | huggingface.co/facebook/VGGT-1B-Commercial "licensed for commercial use, with the exception of military applications" |
| MapAnything | Apache-2.0 | `map-anything` 가중치 CC BY-NC 4.0, `map-anything-apache` 가중치 Apache-2.0 | apache 판만 가능 | huggingface.co/facebook/map-anything-apache "This is the Apache 2.0 variant of the model." |
| **3DGRUT** | Apache-2.0 | tiny-cuda-nn, optix-dev 하위 모듈. Python 의존 `plyfile`이 GPL-3.0 | 가능. `plyfile`은 우리 컨테이너에서 빼거나 바꾼다 | github.com/nv-tlabs/3dgrut LICENSE "Apache License, Version 2.0" |
| **gsplat** | Apache-2.0 | GLM, googletest | 가능 | github.com/nerfstudio-project/gsplat LICENSE |
| **OpenMVS** | AGPL-3.0 | 없음 | 불가(닫힌 제품). 저자에게 따로 받은 라이선스가 있으면 다시 본다 | COPYRIGHT.md "Licensed under the AGPL license." |
| GOF | Gaussian-Splatting License(Inria) | Inria 래스터라이저 | 불가 | LICENSE.md "THE USER CANNOT USE, EXPLOIT OR DISTRIBUTE THE SOFTWARE FOR COMMERCIAL PURPOSES" |
| CityGaussian, CityGaussianV2 | CC BY-NC-SA 4.0 | Inria `diff-gaussian-rasterization`, `simple-knn` | 불가 | github.com/DekuLiuTesla/CityGaussian |
| TopoGS(WZ-CS/TopoGS) | MIT | 3DGS·CityGS-X 코드에 기댄다. 래스터라이저 라이선스 미확인 | 미확인(연구 전용으로 다룸) | README "follow the licenses and terms of the upstream projects" |
| Urban-GS(arXiv 2602.02089) | 공개 저장소를 찾지 못함 | 해당 없음 | 미확인 | 논문이 "will make the complete code ... publicly available" 라고만 적는다 |
| GeoGS(GeoGaussian) | Gaussian-Splatting License | Inria 계열 | 불가 | github.com/yanyan-li/GeoGaussian |
| **Depth Anything 3** Small, Base | Apache-2.0 | 가중치 Apache-2.0 | 가능 | DA3-BASE 카드 "License: apache-2.0" |
| Depth Anything 3 Metric-Large, Mono-Large | Apache-2.0 | 가중치 Apache-2.0 | 가능 | DA3METRIC-LARGE 카드 |
| **Depth Anything 3** Large, Giant, Nested 전부 | Apache-2.0 | 가중치 CC BY-NC 4.0 | 불가 | DA3-LARGE 카드 "License: cc-by-nc-4.0" |
| NVIDIA NuRec | Apache-2.0(GitHub) | NGC 컨테이너는 NVIDIA 소프트웨어 약관과 Omniverse 조건. Harmonizer 가중치는 NVIDIA Open Model License(본문 미확인). USD 산출물의 상업 사용 조항은 찾지 못함 | 조건부, 법무 확인 필요 | github.com/NVIDIA/NuRec |
| Isaac Sim | Apache-2.0(GitHub) | Omniverse Kit SDK와 자산은 NVIDIA 조건 | 조건부. 기존 결정대로 설치본에 넣지 않는다 | github.com/isaac-sim/IsaacSim "requires additional components licenced under other terms" |
| **OpenFlyScan** | Apache-2.0 | 품질 예측기 머리와 체크포인트는 Apache-2.0. 그 머리가 쓰는 Pi3X 백본 가중치는 CC BY-NC 4.0 | 코드는 가능. 예측기는 Pi3X 문제가 풀릴 때까지 불가 | LICENSE "Apache License" 와 NOTICE "Official Pi3X backbone weights use CC BY-NC 4.0" |
| OpenFlyScan-UE | Apache-2.0 | Unreal Engine, AirSim 조건은 따로 | 조건부 | github.com/mistletoe235/OpenFlyScan-UE |
| NanoGS(UE 플러그인, TimChen1383) | MIT | 없음 | 가능 | LICENSE "MIT License" |
| NanoGS(ECCV'26 논문 코드) | CC BY-NC 4.0 | 없음 | 불가 | saliteta/NanoGS LICENSE |
| Gazebo gz-sim | Apache-2.0 | 구성 요소 라이선스는 따로 보지 않음 | 가능 | gz-sim9 LICENSE |
| PyTorch Blackwell 지원 | 해당 없음 | 2.7.0이 CUDA 12.8 wheel로 처음 지원 | Windows cu128 wheel의 sm_120 포함은 미확인 | pytorch.org 2.7 릴리스 글 |

- OpenFlyScan에서 가져오는 것은 생각이다. 다섯 방향 사선 띠 촬영, 국소 연직+4방향 격자나 짧은 평행 띠로 하는 재방문, 대상마다 새 사진 3장 이상과 스테레오 각 8~60°, 사진 수·경로·시간·고도로 묶인 탐욕적 띠 묶음 고르기, `safe_to_execute=false`로 내보내는 임무, 처음 트랙에 PnP로 새 사진을 붙이는 방식이다. 코드를 옮길 때는 Apache-2.0 NOTICE를 지킨다. Pi3X 기반 품질 예측기는 옮기지 않는다.
- 이 표는 법률 자문이 아니다. VGGT 자체 라이선스 본문, `vggt-aup-license` 본문, NVIDIA 약관은 출시 전에 법무가 원문으로 다시 읽는다.

## 1. 기존 계획 대비 변경 사항

- 단위마다 지금(앞)과 바뀐 뒤(뒤)를 적는다. ID는 그대로 두고 범위만 바꾼다. 아직 아무 단위도 구현되지 않았으므로(`crates/world-api`가 `main`에 없다) 이관은 없다.

### GCS

| 단위 | 앞 | 뒤 |
| --- | --- | --- |
| G4-06 `world-api`와 월드 패키지 들여오기 | manifest에 판, 좌표계, 범위, 파일 목록과 sha256, DEM·정사영상·도로 층. 하나라도 틀리면 전부 거부 | `world-api`가 UWP 형식 판 1의 주인이 된다. 산출물 목록(`Artifact`)에 종류, 스키마 판, sha256, 크기, 저장 방식(포함·외부), 좌표 정보, 만든 단계와 엔진, 의존 산출물을 싣는다. GCS는 프로필 `Gcs` 패키지를 들인다. 포함된 파일은 전부 해시를 확인하고 하나라도 틀리면 전부 거부한다(지금 규칙 유지). 외부 산출물은 해시만 기록한다. 모르는 종류는 무시한다. 지형 층은 EGM2008 정표고여야 한다(G4-05 계약). 재촬영 요청 형식(`reshoot.rs`)도 이 crate에 둔다(G4-34) |
| G4-08 월드 캡처 임무 | `AreaPass { nadir, oblique }` 하나와 구조물 고리. 재촬영은 Studio 정확도 보고서의 범위 GeoJSON을 받아 같은 면 패스로 보충 임무를 만든다 | `WorldCaptureIntent.profiles: Vec<CaptureProfile>`. G4-08은 `Nadir`, `FiveDirOblique` 두 프로필과 품질 보고, 촬영 명세를 만든다. 조합과 나머지 프로필은 G4-33. `POST .../world-capture/reshoot`(GeoJSON)는 지운다. 재촬영은 G4-34의 형식과 안전 검사로만 들어온다 |
| G4-23 구조물 고리와 벽면 패스 | `WorldCaptureIntent.structures` | `CaptureProfile::BuildingOrbit(StructureCapture)`로 옮긴다. 계산과 검사는 같다 |
| G4-19 지형 추종 | 측량·회랑·순찰·월드 캡처 경로가 같은 함수를 지난다 | 바뀌지 않는다. 월드 캡처에서는 `AltitudeMode::TerrainFollow`가 모든 프로필에 걸리는 조합 칸이 된다(G4-33) |
| G6-09 촬영 판정, 재점검 임무 | 옛 Python 촬영 판정과 재점검 임무 | 판정은 그대로. 월드 캡처 소티는 G6-19가 실제 촬영 기록으로 대조하고, 그 결과의 재방문은 G4-34 경로를 지난다. G6-09의 재점검 임무는 측량용으로 남는다 |
| G6-11 소티 아카이브 | `sortie.json`, 채널, 미디어, 카메라 사양 사본 | `captures.jsonl`(사진마다 `CaptureRecord`, G6-18)과 보정 파일(`calibration/*.json`)을 더한다. 형식 판을 올린다 |
| G4-15, G4-29 화면 | 월드 캡처 패널 | UI 보류(2026-12-08)로 그대로 미룬다. 프로필 조합과 재촬영 승인 화면은 새 UI 디자인 때 더한다. 이 제안의 GCS 단위는 서버, API, 생성 클라이언트만 만든다 |

### Studio

| 단위 | 앞 | 뒤 |
| --- | --- | --- |
| S2-01 월드 저장소와 층 | `Layer { kind: Terrain, Obstacles, SurfaceClass, Roughness, VisualMesh, Ortho, Splat }`. 저장 수직 datum은 KNGeoid18 정표고 | 층 종류를 `ArtifactKind`(G4-06)로 맞춘다. `Dtm, Dsm, SensorMesh, CollisionMesh, Gaussian { engine }, Ortho, SurfaceClass, Roughness, Semantic, Obstacles`. 모든 층이 하나의 `WorldFrame`(지리 원점 + 지역 ENU, 단위 m, 축척 1)을 쓴다. 저장 기준은 WGS84 타원체고이고 층마다 수직 datum을 싣는다. KNGeoid18은 정확도 보고와 국내 검사점 비교에만 쓴다. GCS로 가는 지형은 EGM2008로 바꾼다 |
| S2-04 Gazebo 월드 출력기 | `world::exporters::gazebo`가 월드 버전을 읽는다 | `world-export::gazebo`가 UWP만 읽는다. 충돌은 `CollisionMesh`, 보이는 것은 `SensorMesh`와 정사영상이다. 큰 월드는 타일 색인(S2-22)을 따른다. 의존이 S2-15로 바뀐다 |
| S2-05 작업 컨테이너와 재구성 이미지 | `containers/colmap`, `containers/gsplat` | `containers/3dgrut`를 더한다. 이미지마다 레지스트리 항목(S2-18)과 라이선스 표지를 싣는다. 모든 CUDA 이미지는 CUDA 12.8 이상, `sm_120`을 포함해 빌드한다 |
| S2-06 촬영 들여오기와 겹침 미리 보기 | 모자라면 보충 촬영 범위를 GCS 임무 파일(Ordered Mission Schema 0.2)로 낸다 | 임무 파일을 내지 않는다. 사진마다 `CaptureRecord`(G6-18)와 신뢰도를 읽는다. 보충 촬영은 S2-31·S2-32가 `ReshootRequest`로 낸다 |
| S2-07 정합과 조밀 재구성 | COLMAP 정합과 조밀 재구성을 한 단위에서 | S2-07은 COLMAP 4.x 기본 SfM과 품질 문턱만 맡는다(아래 2절에서 다시 씀). 조밀 재구성과 메시는 S2-20 기하 엔진으로 옮긴다 |
| S2-09 시각 층과 Splat 학습 | gsplat으로 학습해 Isaac Sim이 쓴다 | 텍스처 메시와 정사영상은 그대로. gsplat은 기준선 엔진으로 남고 벤치마크에서 3DGRUT와 비교한다. 제품 Gaussian 층의 첫 엔진은 3DGRUT(S2-19)다 |
| S2-10 바탕 이어 붙이기와 저장 | `ReconPipeline`이 실패 단계부터 다시 돌고 단계 산출물을 내용 해시로 재사용한다 | 이어 붙이기와 파이프라인 조립만 남긴다. 재개, 캐시, 의존 추적은 S2-25, S2-26, S2-28이 만든다. 단계 목록은 처리 모드(S2-17)가 정한다 |
| S2-11 정확도 보고서 | 등급과 RMSE | 같다. 벤치마크 하네스(S2-33)의 기하 지표와 같은 함수를 쓴다. 검사점은 S2-33 분할 규칙에 따라 재구성에서 빠진다 |
| S2-15 WorldPackage 내보내기 | `world-api` 형식으로 지형, 장애물, 분류, 시각 층 참조, 시나리오, 보고서, 출처 | UWP 쓰기와 읽기로 다시 쓴다(2절). 프로필 `Full`, `Gcs`, `Engine(kind)`. 의존이 S2-01과 G4-06으로 당겨진다. W1 월드도 UWP로 나간다 |
| S2-16 S2 수용 시험 | 기준 현장 월드, 전선 충돌 | 같은 시험에 UWP 왕복(Gazebo 출력기가 UWP만으로 월드를 띄움)과 벤치마크 기록 하나를 더한다 |
| S1-15 자원 스케줄러 | GPU 메모리·사용률, 실시간 우선 | 그대로 둔다. 재구성 쪽 VRAM 예산과 타일 동시 수는 S2-29가 이 스케줄러 위에 더한다 |
| S6-04 Isaac Sim 월드 출력기 W3 | NuRec 흐름(COLMAP → 3DGUT → USD). 3DGUT 라이선스 미확인이면 gsplat 결과를 USD로 바꾼다 | `world-export::isaac`가 UWP만 읽는다. 3DGRUT(Apache-2.0으로 확인)의 USD 산출물을 싣고 충돌은 `CollisionMesh`를 USD로 낸다. NuRec 컨테이너 사용은 법무 확인 전에는 하지 않는다. gsplat → USD 길은 3DGRUT 산출물이 품질 문턱을 넘지 못할 때의 대체로 남긴다 |
| S6-06 엔진 동등성 | 표준 비행 점검, lockstep, RTF, GSD | 같다. 카메라 충실도 비교는 S6-09가 더한다 |
| S7-05 벤치마크 세트 | 비행 벤치마크 | 그대로. 재구성 벤치마크는 S2-33으로 따로 두고 결과 형식(`ValidationRecord`)만 같이 쓴다 |
| 계획에서 정한 것 6 | OpenMVS는 라이선스를 확인하지 못해 쓰지 않는다 | OpenMVS는 AGPL-3.0으로 확인되어 제품에 쓰지 않는다 |
| `sim-to-real.md` 엔진 출력 | Gazebo는 Gaussian Splatting을 그리지 못하므로 W2까지 | 제품 Gazebo는 W2까지. R&D 트랙(S2-35)이 합격하면 Gazebo W3를 다시 정한다 |

## 2. 신규 개발 단위

- ID는 기존 번호를 잇는다. GCS는 G4-33~G4-35, G6-18~G6-19. Studio는 S2-17~S2-35, S6-08~S6-09다.
- 기존 ID를 다시 쓴 단위(S2-07, S2-15)도 새 단위와 같은 칸으로 적는다.
- 모든 단위는 계획 문서 형식(기능, 의존, 만든다, 검증, 끝)으로 옮길 수 있게 칸을 둔다. 기능 ID는 미결 질문 7을 본다.

### 핵심 데이터 모양

```rust
// world-api (G4-06이 형식의 주인). UWP 판 1
struct WorldPackageManifest {
    format: "simi-world", version: 1,
    world: WorldRef { world_id, version },
    profile: PackageProfile,              // Full | Gcs | Engine(EngineKind)
    scope: PipelineScope,                 // Product | Research. Research 패키지는 GCS가 들이지 않는다
    frame: WorldFrame { origin: GeoOrigin { lat, lon, h_ellipsoid_m }, axes: Enu, unit: Metre },
    extent: Polygon,
    artifacts: Vec<Artifact>,
    licenses: Vec<LicenseEntry>,          // 실린 엔진·가중치·데이터의 라이선스 사본
}
struct Artifact {
    id: ArtifactId, kind: ArtifactKind, schema: u32,
    sha256: ContentHash, size: u64,
    storage: Storage,                     // Embedded { path } | External
    crs: LayerCrs { horizontal: Crs, vertical: VerticalDatum, to_frame: Option<Sim3> },
    produced_by: Option<StepRun>,         // { step, engine: EngineRef { id, version, image_digest, license }, params_sha256, mode }
    depends_on: Vec<ArtifactId>,
    tiles: Option<ArtifactId>,            // TileIndex
}
enum ArtifactKind {
    CaptureSet, CaptureRecords, CameraCalibration, SfmModel, Alignment,
    Dtm, Dsm, Ortho, SensorMesh, CollisionMesh, Gaussian { engine: EngineId },
    SurfaceClass, Roughness, Semantic, Obstacles, Edits, Buildings, Roads,
    TileIndex, AccuracyReport, FidelityReport, BenchmarkReport, Scenario, Provenance,
}
enum VerticalDatum { Ellipsoid, Egm2008, KnGeoid18 }
type WorldPackageId = ContentHash;        // manifest 정규 JSON의 sha256
```

```rust
// world-api/src/reshoot.rs (G4-34). Studio가 만들고 GCS가 읽는다
struct ReshootRequest {
    id: ReshootRequestId, world: WorldRef, capture: CaptureSetId, round: u16,
    created_at: Stamp, studio: StudioInstanceId,
    budget: ReshootBudget { max_images: u32, max_path_m: f64, max_time_s: f64, alt_agl_m: (f64, f64) },
    targets: Vec<ReshootTarget>,
    // 실행 가능 표시 칸이 없다. 요청은 언제나 제안이다
}
struct ReshootTarget {
    id: TargetId, region: Polygon, centroid: GeoPoint3, // 타원체고
    reason: ReshootReason, confidence: f32,             // 0..=1, 예측기가 낸 값
    min_new_views: u8,                                  // 기본 3
    stereo_angle_deg: (f64, f64),                       // 기본 (8, 60)
    views: Vec<ViewRequest { position: GeoPoint3, look: Look, gsd_m_per_px: f64 }>,
    strips: Vec<StripRequest { start: GeoPoint3, end: GeoPoint3, gimbal_pitch_deg: f64, spacing_m: f64 }>,
}
enum Look { Direction { yaw_deg: f64, pitch_deg: f64 }, At(GeoPoint3) }
enum ReshootReason { Gap, FewViews { have: u8 }, NarrowBaseline, HighReprojection, LowGsd, Blur,
                     Occlusion, Facade, ThinStructure, PoseUncertain, LowTexture, Manual }
```

```rust
// record-api/src/capture.rs (G6-18)
struct CaptureRecord {
    image: ImageRef { name, sha256 }, sortie: SortieKey, seq: u32,
    trigger: TriggerSource,               // CameraFeedback | CompanionLog | ExifOnly
    time: CaptureTime { utc, source: TimeSource, sigma_ms: f32 },  // GnssPps | CompanionNtp | SystemTimeAnchor | ExifClock
    position: Option<Measured<GeoPoint3>>,  // 타원체고, sigma_h, sigma_v, fix: RtkFixed | RtkFloat | Gnss3d
    attitude: Option<Measured<Attitude>>,   // 기체와 짐벌, sigma_deg
    camera: CameraRef { part: PartRef, serial: Option<String>, calibration: CalibrationRef },
    exposure: Exposure { shutter_s, iso, aperture, focus_m },
    motion: Motion { speed_mps, est_blur_px },
    profile: CaptureProfileTag, plan_point: Option<PlanPointRef>,
    confidence: CaptureConfidence { pose: f32, time: f32, image: f32, overall: f32, reasons: Vec<ConfidenceReason> },
}
struct CalibrationRef { model: CameraModelKind, source: Catalog | Factory | SelfCalibrated { recon }, sha256 }
```

```rust
// world (S2-17, S2-18)
enum ProcessingMode { Preview, Standard, HighFidelity, Benchmark }
struct EngineEntry {
    id: EngineId, stage: Stage,           // Sfm | Dense | Mesh | Gaussian | Depth | Predictor
    version: String, image: ImageDigest, weights: Vec<WeightRef { name, sha256, license: LicenseTag }>,
    license: LicenseTag, platforms: Vec<Platform { os, cuda_min, sm: Vec<u32> }>, vram_min_mb: u32,
    gates: Vec<GateId>, admission: Option<BenchmarkRunId>,   // 제품 사슬에 들어온 근거
}
enum LicenseTag { Commercial { spdx, source_url, checked_at }, ResearchOnly { spdx, reason }, Unverified }
struct SelectionPolicy { scope: PipelineScope, chain: Vec<EngineId>, fallback_on: Vec<GateFailure> }
struct EngineDecision { stage, tried: Vec<(EngineId, GateOutcome)>, chosen: EngineId }   // 출처에 남는다
```

### GCS 단위

#### G4-33 월드 캡처 프로필 조합

- **목적.** 연직, 교차 격자, 다섯 방향 사선, 건물 고리, 지형 추종, 품질 유도 재방문을 한 현장 계획에서 조합한다.
- **입력.** 현장 다각형, 프로필 목록, 카메라, 트리거, 노출, 촬영 목표(GSD, 겹침, 최소 시점 수), 지형(G4-05), 건물(G4-23).
- **출력.** `CapturePlan { segments: Vec<Segment { profile, items }>, sorties: Vec<SortieSplit>, quality: CaptureQuality }`. 업로드 기록에 실리는 `CaptureManifest`에 프로필 표지가 붙는다.
- **의존.** G4-08, G4-19, G4-23.
- **구현 범위.**
  - `ops-mission/src/survey/profiles.rs`. `enum CaptureProfile { Nadir(GridSpec), CrossGrid(GridSpec), FiveDirOblique { grid, pitch_deg, headings: [f64; 4] }, BuildingOrbit(StructureCapture), QualityGuidedRevisit { request: ReshootRequestId } }`. `AltitudeMode { Fixed, TerrainFollow(FollowConfig) }`는 모든 프로필에 걸리는 조합 칸이다.
  - `compose(&[CaptureProfile], AltitudeMode) -> CapturePlan`. 순서는 연직 → 교차 → 사선 → 고리 → 재방문이다. 같은 자리(거리 허용 1 m, 짐벌 각 허용 5°)의 촬영점은 하나로 합친다. 배터리 어림(G4-22 `BatteryReserve`)을 넘으면 소티를 나눈다.
  - 품질 보고는 프로필 합집합으로 센다. 면마다 어느 프로필이 시점을 보탰는지 적는다.
  - `QualityGuidedRevisit`는 G4-34가 승인한 요청만 받는다.
- **라이선스.** 우리 코드. OpenFlyScan(Apache-2.0)의 다섯 방향 띠 개념을 참고하고 코드는 옮기지 않는다.
- **검증.** 계산. `compose_dedups_shared_points`, `cross_grid_headings_orthogonal`, `five_dir_has_four_obliques_and_nadir`, `terrain_follow_applies_to_every_profile`, `sortie_split_respects_battery`, `quality_counts_union_of_profiles`.
- **완료 조건.** 연직+사선+고리 조합이 한 계획으로 나오고, 품질 보고가 프로필별 기여를 보이며, 지형 추종이 모든 프로필에 걸린다.

#### G4-34 재촬영 요청 계약, GCS 안전 검증, 운용자 승인

- **목적.** Studio가 보낸 재촬영 요청을 GCS가 안전 검사를 거쳐 임무로 바꾸고, 운용자가 승인해야만 보관함에 들어가게 한다.
- **입력.** `ReshootRequest`(파일 들여오기 또는 짝지은 Studio가 보냄). 현장의 지형, 공역, 펜스, 건물, 안전 설정.
- **출력.** `ReshootPlan { mission: MissionPlan, kept: Vec<TargetId>, dropped: Vec<(TargetId, DropReason)>, issues: Vec<PlanIssue> }`. 승인 기록 `ReshootApproval { request, operator, at, accepted: Vec<TargetId>, note }`.
- **의존.** G4-06, G4-21, G4-22, G4-23, G4-33, G5-19.
- **구현 범위.**
  - `world-api/src/reshoot.rs`. 위의 형식과 `parse`(크기 상한, 좌표 범위, 값 범위 검사). Studio와 같은 형식 시험 파일 `world-api/tests/fixtures/reshoot-minimal.json`.
  - `ops-mission/src/reshoot.rs`. 대상마다 시점은 경유점과 짐벌·yaw로, 띠는 짧은 평행 측선으로 바꾼다. 영역만 있는 대상은 국소 연직+4방향 격자를 만든다. 그다음 업로드와 같은 검사(G4-19 지형 추종, G4-21 공역, G2-16 펜스, G4-23 구조물 여유, G4-22 안전 설정, 항목 상한)를 지난다. 검사를 지나지 못한 대상은 이유와 함께 뺀다(`TerrainUnknown`, `Airspace`, `Fence`, `Clearance`, `OverBudget`, `AltitudeOutOfRange`). 대상 하나를 빼느라 다른 대상의 검사를 건너뛰지 않는다.
  - 표 `reshoot_requests(id, world, round, received_at, source, body_json, status)`. 상태는 `Received → Planned → Approved | Rejected`이다. 승인은 운용자 권한, 감사 기록. 승인된 임무는 보관함에 출처 `Reshoot { request }`로 들어간다. 업로드는 승인 기록이 있는 임무만 받는다. 자동 업로드 경로는 없다.
  - `POST /api/ops/v1/reshoot-requests`(파일), 8443 짝짓기 리스너 `POST /api/studio-link/v1/reshoot-requests`(Studio), `GET /reshoot-requests/{id}/plan`, `POST /reshoot-requests/{id}/approve`, `POST /reshoot-requests/{id}/reject`.
- **라이선스.** 우리 코드.
- **검증.** 안전·계약(독립 검토 에이전트 하나). `reshoot_never_uploads_without_approval`, `target_in_prohibited_airspace_dropped_with_reason`, `terrain_unknown_target_dropped_never_zero`, `every_kept_target_passes_upload_checks`, `region_only_target_gets_local_grid`, `approval_audited_with_sysid`, `request_fixture_parses_same_as_studio`.
- **완료 조건.** 관제권에 걸린 대상 하나가 섞인 요청에서 그 대상만 빠지고, 승인 전에는 어떤 업로드도 받지 않는다.

#### G4-35 비행 중 품질 분석과 같은 비행 안 재방문 (후순위)

- **목적.** 촬영 중에 빈 곳을 찾아 같은 비행 안에서 재방문을 제안한다.
- **입력.** 동반 컴퓨터의 촬영 스트림(G5 채널), `CaptureRecord` 실시간 판, 계획의 품질 모델.
- **출력.** 비행 중 `ReshootRequest`(출처 `InFlight`). 운용자 승인 뒤 임무 뒷부분에 덧붙이는 업로드.
- **의존.** G4-34, G6-18, G6-19, G2-10. 드론 쪽 촬영 기록 스트림(부록 C 후보).
- **구현 범위.** G6-19의 기하 예측기를 실시간으로 돌린다. 비행 중 임무 바꾸기는 G2-10의 비행 중 업로드 거부 규칙을 바꾸는 안전 결정이 먼저 필요하다. 그 결정 없이는 착륙 뒤 재방문만 한다.
- **라이선스.** 우리 코드.
- **검증.** 안전·계약. `inflight_proposal_requires_operator_approval`, `inflight_append_refused_without_safety_decision`.
- **완료 조건.** SITL에서 일부러 끊은 트리거 구간이 비행 중 제안으로 나오고, 승인하면 덧붙인 경유점을 관찰자가 본다.

#### G6-18 사진별 촬영 기록, 보정, 시각 동기, 신뢰도

- **목적.** 사진마다 위치, 자세, 시각, 보정, 노출과 각 값의 신뢰도를 남겨 Studio가 그대로 쓴다.
- **입력.** 동반 컴퓨터 촬영 기록(G5 채널의 captures), EXIF, 텔레메트리(GLOBAL_POSITION_INT, GPS_RAW_INT의 fix, ATTITUDE, GIMBAL_DEVICE_ATTITUDE_STATUS, CAMERA_FEEDBACK이 있으면), 카탈로그 카메라 사양(G5-01), 시계 기준.
- **출력.** 소티마다 `captures.jsonl`과 `calibration/*.json`. 아카이브(G6-11)에 실린다.
- **의존.** G6-02, G6-11, G5-01, G4-08.
- **구현 범위.**
  - `record-api/src/capture.rs`. 위 `CaptureRecord`.
  - `ops-records/src/capture_join.rs`. 사진 시각에 텔레메트리를 보간해 붙인다. 시각 원천은 `GnssPps > CompanionNtp > SystemTimeAnchor > ExifClock` 순이다. 지금 SYSTEM_TIME 시계 기준을 맡은 단위가 없다(조정자 기록 46). 이 단위가 GCS 쪽 기준(`SystemTimeAnchor`, 왕복 지연의 절반을 오차로)을 만든다.
  - 신뢰도는 표로 정한다. 위치는 fix 종류와 sigma, 시각은 sigma_ms와 속도로 바꾼 위치 오차, 사진은 셔터·속도로 어림한 흐림 px와 노출이다. 표는 데이터 파일이고 바꾸면 형식 판이 오른다.
  - 위치 고도는 타원체고로 싣는다.
- **라이선스.** 우리 코드.
- **검증.** 안전·계약(아카이브 형식). `capture_join_interpolates_pose`, `time_source_priority`, `rtk_float_lowers_pose_confidence`, `blur_estimate_from_shutter_and_speed`, `captures_round_trip_in_archive`, 형식 시험 파일 `record-api/tests/fixtures/minimal.simisortie`의 `captures.jsonl`.
- **완료 조건.** SITL 월드 캡처 소티의 아카이브에 사진마다 기록이 있고, RTK float 구간의 사진이 낮은 위치 신뢰도로 나온다.

#### G6-19 착륙 뒤 월드 캡처 대조와 로컬 재방문 제안

- **목적.** 현장에서 Studio 없이도 착륙 직후 촬영이 계획을 채웠는지 보고 재방문을 제안한다.
- **입력.** 소티의 `CaptureRecord`, 업로드 기록의 `CaptureManifest`와 계획 품질 모델, 지형.
- **출력.** `CaptureAudit { cells: Vec<CellStat>, missing_triggers, low_confidence, gaps }`와 `ReshootRequest`(출처 `GcsLocal`). 요청은 G4-34로 들어간다.
- **의존.** G6-03, G6-18, G4-33, G4-34.
- **구현 범위.**
  - `ops-records/src/capture_audit.rs`. 실제 촬영 위치와 자세로 발자국을 지형 격자에 투영해 셀마다 시점 수, 시점 각 분포, 셀 쌍의 스테레오 각, GSD를 센다. 대상 기준은 새 시점 3장 이상과 스테레오 각 8~60°다. 신뢰도 낮은 사진은 세지 않는다.
  - 이것이 비상업 의존 없는 첫 품질 예측기다(기하·덮기 기반). Pi3X 기반 예측기를 대신한다.
  - 착륙 뒤 자동 받기(G6-03)가 끝나면 미리 계산한다. `ArmedGuard(BackgroundDefer)`가 막는 동안 미룬다.
  - `GET /api/ops/v1/sorties/{key}/capture-audit`, `POST /sorties/{key}/capture-audit/reshoot-request`.
- **라이선스.** 우리 코드.
- **검증.** 계산. `audit_finds_missing_trigger_strip`, `low_confidence_images_not_counted`, `stereo_angle_window_applied`, `audit_request_goes_through_g4_34`.
- **완료 조건.** 트리거가 빠진 띠가 있는 SITL 소티에서 그 띠가 재방문 요청으로 나오고, G4-34 검사를 지나 승인 대기에 선다.

### Studio 단위

#### S2-07 COLMAP 4.x 기본 SfM과 품질 문턱 (다시 씀)

- **목적.** COLMAP 4.x를 기본 SfM으로 판 고정해 쓰고, 다음 단계로 넘겨도 되는지 숫자로 판정한다.
- **입력.** 들여온 촬영(S2-06), `CaptureRecord`의 위치 사전 값과 신뢰도, 보정, 지상 기준점(있으면), 처리 모드.
- **출력.** `SfmModel` 산출물(카메라, 사진 자세, 희소 점), 품질 지표 `SfmQuality { registered_ratio, reproj_px_median, track_len_median, prior_residual_m: (h, v), components }`, 문턱 판정.
- **의존.** S2-06, S2-17, S2-18.
- **구현 범위.** `world::recon::sfm`. 특징 추출, 매칭(사진 위치로 이웃 후보를 좁힌다), 정합은 COLMAP 4 global mapper가 기본이고 incremental mapper를 레지스트리 대체로 둔다. 위치 사전 값의 가중치는 `CaptureRecord.position.sigma`다. 결과 자세와 RTK 위치 잔차를 저장한다. 문턱을 못 넘으면 레지스트리 대체 사슬(S2-18)로 간다. COLMAP은 CGAL 없이 빌드한다.
- **라이선스.** COLMAP BSD-3, GLOMAP BSD-3(COLMAP 안). CGAL 미포함.
- **검증.** 계산. `parity/recon/survey_archive_01`에서 `registered_ratio ≥ 0.95`, RTK 아카이브면 카메라 위치 잔차 중앙값 0.1 m 이하(지금 문턱 유지). `sfm_gate_fails_on_low_registration`(사진 절반을 지운 합성 입력), `prior_weight_follows_sigma`.
- **완료 조건.** 측량 아카이브가 COLMAP 4.x로 정합되고 품질 지표가 산출물에 붙는다.

#### S2-15 Universal World Package 쓰기와 읽기 (다시 씀)

- **목적.** 재구성 한 번의 모든 산출물을 판, 해시, 의존과 함께 한 패키지로 내고, 모든 출력기와 GCS가 이것만 읽게 한다.
- **입력.** 월드 버전의 산출물 그래프(S2-28), 처리 모드, 엔진 결정, 라이선스, 프로필.
- **출력.** UWP 파일(`.simiworld`, manifest + `blobs/sha256/`). `UwpReader`.
- **의존.** S2-01, G4-06. 재구성 층은 각 층 단위가 합쳐지면 따라 실린다.
- **구현 범위.**
  - 사용자가 꼽은 항목을 모두 산출물로 싣는다. 원본 촬영 목록과 촬영 기록, 카메라 보정, SfM 모델, 정렬 변환, DTM, DSM, 정사영상, 센서 메시, 충돌 메시, Gaussian 층(3DGRUT, gsplat), 지표 분류, 거칠기, 의미 층, 장애물과 편집, 건물·도로, 타일 색인, 정확도 보고서, 충실도·벤치마크 보고서, 시나리오(불투명), 출처. 각 산출물은 종류, 스키마 판, sha256, 크기, 만든 단계·엔진·매개변수 해시, 의존 산출물을 갖는다.
  - 프로필. `Full`은 전부, `Gcs`는 EGM2008 지형·장애물·건물·도로·정사영상만 포함하고 나머지를 외부 항목으로 적는다. `Engine(kind)`는 출력기가 선언한 필요 층만 포함한다.
  - 범위. 제품 범위 내보내기는 `LicenseTag::Commercial`이 아닌 엔진의 산출물이 하나라도 의존 사슬에 있으면 `UwpError::LicenseScope`로 거부한다.
  - 연산 `POST /api/world/v1/packages`(`{ world_version, profile }`), `GET /packages/{hash}/file`, `POST /packages/import`.
- **라이선스.** 우리 코드.
- **검증.** 계약. `package::tests::id_is_manifest_hash`, `gcs_profile_terrain_is_egm2008`, `research_artifact_refused_in_product_scope`, `external_artifact_listed_with_hash`, `reader_rejects_bad_blob_hash`. `parity/e2e/world_package_to_gcs.rs`(GCS가 들이고 지형 조회가 패키지 값을 준다).
- **완료 조건.** W1 월드와 재구성 월드가 같은 형식으로 나가고, GCS가 `Gcs` 프로필을 들인다.

#### S2-17 처리 모드

- **목적.** Preview, Standard, High Fidelity, Benchmark 네 모드가 단계, 해상도, 반복 수, 필요한 층, 품질 문턱, 시간 예산을 정한다.
- **입력.** 모드 이름, 촬영 크기, 기계 프로필.
- **출력.** `ModeProfile { image_scale, steps, params_per_stage, layers_required, gates, time_budget }`.
- **의존.** S2-05.
- **구현 범위.** `world::recon::mode`. 모드 표는 데이터 파일(`modes@1.toml`)이다.
  - Preview. 사진 1/4, SfM과 희소 덮기, 희소 DTM. Gaussian 없음. 착륙 뒤 분석(S2-31)이 쓴다.
  - Standard. 사진 1/2, 제품 층 전부, 3DGRUT 하나.
  - High Fidelity. 원본 해상도, 반복 수를 늘리고 Gaussian 엔진 둘을 다 돌릴 수 있다.
  - Benchmark. seed와 판을 고정하고 레지스트리의 지정 엔진을 모두 돌려 지표를 모은다. 결과는 월드로 올리지 않고 벤치마크 기록이 된다. 연구 범위 엔진은 `scope=Research`일 때만 돈다.
- **라이선스.** 우리 코드.
- **검증.** 모든 PR 수준. `mode_table_parses`, `preview_has_no_gaussian`, `benchmark_pins_seed_and_versions`.
- **완료 조건.** 같은 촬영을 모드만 바꿔 넣으면 단계 목록과 필요한 층이 표대로 바뀐다.

#### S2-18 엔진 레지스트리, 라이선스 표지, 품질 실패 대체

- **목적.** 모든 재구성 엔진을 라이선스 표지와 함께 한곳에 두고, 기본 엔진이 품질 문턱을 넘지 못할 때만 대체 엔진으로 간다.
- **입력.** 이미지 목록(`images.toml`), 엔진 항목 표, 단계 품질 지표.
- **출력.** `EngineEntry` 목록, `SelectionPolicy`, 단계마다 `EngineDecision`(출처에 실림).
- **의존.** S2-05, S2-17.
- **구현 범위.**
  - `world::engines`. 위 데이터 모양. `Unverified`는 `ResearchOnly`와 같이 다룬다. 가중치도 따로 표지를 갖는다(예. MapAnything은 apache 판만 `Commercial`).
  - 제품 사슬에 들어가는 조건. `Commercial` 표지, 그리고 기준 데이터셋 벤치마크 기록(S2-33) 하나.
  - 대체 규칙. 기본 엔진 실행 → 문턱 판정 → 실패하면 사슬의 다음 엔진. 사슬은 처리 모드마다 다르다. 시도와 결과가 모두 `EngineDecision`에 남는다.
  - 처음 항목. SfM은 COLMAP 4.x global(기본), COLMAP incremental(대체). Gaussian은 3DGRUT(기본), gsplat(기준선·대체). 조밀·메시는 COLMAP PatchMatch+Poisson(기본). 깊이 사전 값은 DA3 Small·Base·Metric-Large·Mono-Large(대체 보조). 연구 전용으로 GLUEMAP+Pi3, VGGT-1B, DA3 Large·Giant, GOF, CityGaussianV2, TopoGS, GeoGS를 둔다.
  - 연산 `GET /api/world/v1/engines`(표지와 판).
- **라이선스.** 우리 코드. 표지 값은 이 문서의 라이선스 확인 표에서 온다.
- **검증.** 모든 PR 수준. `unverified_treated_as_research`, `product_chain_rejects_research_entry`, `fallback_runs_only_after_gate_failure`, `decision_recorded_in_provenance`, `entry_without_benchmark_not_admitted`.
- **완료 조건.** 문턱을 일부러 높인 시험에서 대체 엔진이 돌고 그 결정이 출처에 남는다. 연구 엔진은 제품 사슬에 올라가지 않는다.

#### S2-19 3DGRUT Gaussian 엔진

- **목적.** 제품 Gaussian 층의 첫 엔진으로 3DGRUT를 넣는다. gsplat은 기준선으로 함께 돈다.
- **입력.** `SfmModel`, 사진(모드의 해상도), 타일 색인, VRAM 예산.
- **출력.** `Gaussian { engine: 3dgrut }` 산출물(타일마다 PLY와 USD), 학습 지표.
- **의존.** S2-07, S2-18, S2-22.
- **구현 범위.** `containers/3dgrut/Dockerfile`(판 고정, CUDA 12.8, `sm_86;sm_89;sm_120` 포함 빌드, `plyfile` 대신 우리 PLY 쓰기). 학습은 3DGUT(래스터 경로)가 기본이고 반복 수와 해상도는 모드가 정한다. USD 내보내기는 3DGRUT가 주는 길을 판 고정 뒤 이 PR이 확인하고, 없으면 우리 변환기를 `world-export::isaac`에 둔다. 타일 단위로 학습해 VRAM 예산 안에 든다.
- **라이선스.** 3DGRUT Apache-2.0, tiny-cuda-nn은 NVIDIA 라이선스로 따로 확인해 `containers/LICENSES.md`에 적는다. `plyfile`(GPL-3.0)은 넣지 않는다.
- **검증.** 시뮬 PC. `grut_training_completes_small_scene`, `grut_fits_8gb_budget`(4060 프로필 타일), `grut_vs_gsplat_heldout_psnr`(벤치마크 기록으로 남김), `container_has_no_gpl_python_deps`.
- **완료 조건.** 기준 현장 작은 부분에서 3DGRUT 층이 나오고 gsplat과 같은 보류 사진으로 비교한 기록이 남는다.

#### S2-20 기하 엔진. 센서 메시와 충돌 메시

- **목적.** 상업 사용이 되는 엔진만으로 센서용 메시와 충돌용 메시를 따로 만든다.
- **입력.** `SfmModel`, 사진, 타일 색인, DTM(S2-07의 래스터 단계), 처리 모드.
- **출력.** `Dsm`, `Dtm`, `SensorMesh`(세밀, 텍스처는 S2-09), `CollisionMesh`(타일마다 닫힌 메시, 단순화, 오차 상한 표기).
- **의존.** S2-07, S2-22, S2-23.
- **구현 범위.**
  - 조밀 점군은 COLMAP PatchMatch Stereo와 융합. 메시는 COLMAP Poisson mesher. Delaunay mesher는 CGAL이 필요하므로 쓰지 않는다.
  - 질감 없는 면과 겹침 낮은 곳은 DA3(Small·Base·Metric-Large 중 레지스트리 선택) 깊이를 사전 값으로 채울 수 있다. 깊이로 채운 면은 신뢰도 표시를 단다.
  - 충돌 메시. 지면은 DTM 높이장, 건물·구조물은 닫힌 메시, 가는 장애물은 편집(S2-12)의 기본 도형. `meshopt`로 모드별 오차 상한 ε(Standard 0.1 m, High Fidelity 0.05 m. 시작 값)까지 줄인다.
  - `simi-recon-raster`(DSM, DTM)는 지금 S2-07 계획 그대로 여기로 옮긴다.
- **라이선스.** COLMAP BSD-3, DA3 Small·Base·Metric-Large·Mono-Large Apache-2.0. OpenMVS(AGPL), GOF·CityGaussianV2·GeoGS(비상업), TopoGS(미확인)는 연구 범위 벤치마크에만 둔다.
- **검증.** 계산. `collision_within_epsilon_of_sensor_mesh`(한쪽 Hausdorff ≤ ε), `collision_tiles_watertight`, `depth_filled_faces_flagged`, `dtm::tests::flat_ground_with_box`. `parity/recon/survey_archive_01` DSM이 RTK 검사점과 이전 실행보다 나빠지지 않는다.
- **완료 조건.** 한 월드에 센서 메시와 충돌 메시가 따로 생기고 둘의 차이가 ε 안이다.

#### S2-21 층 정렬과 공통 CRS·축척

- **목적.** 모든 층이 독립이면서 한 좌표틀과 축척을 공유하게 한다.
- **입력.** `SfmModel`, `CaptureRecord` 위치, 지상 기준점, 공개 DEM(RTK가 없을 때).
- **출력.** `Alignment { sim3: Sim3, residuals, source: Rtk | Gnss | Gcp | PublicDem, grade }` 산출물. 모든 층의 `LayerCrs.to_frame`.
- **의존.** S2-01, S2-07.
- **구현 범위.** `world::frame`. SfM 좌표에서 `WorldFrame`(지역 ENU, 단위 m)으로 가는 Sim(3)을 한 번 풀고 모든 층이 그 하나를 가리킨다. 층끼리 서로를 가리키지 않는다. 축척은 정렬 뒤 1로 고정하고 축척 잔차를 정확도 보고서에 적는다. 수직 datum 변환(타원체고, EGM2008, KNGeoid18)은 이 모듈 하나가 한다.
- **라이선스.** 우리 코드. EGM2008 격자는 NGA 공개 자료(배포 조건은 S2-01 전에 확인, 미결 질문 6). KNGeoid18은 기존 미결 사항 그대로.
- **검증.** 계산. `sim3_round_trip`, `layers_share_one_alignment`, `egm2008_and_kngeoid18_conversions_match_reference`(공개 검사점), `scale_residual_reported`.
- **완료 조건.** 한 월드의 모든 층이 같은 정렬 하나를 가리키고, 층 하나를 다시 만들어도 다른 층이 바뀌지 않는다.

#### 큰 월드 단위 (S2-22 ~ S2-30)

- 사용자가 꼽은 아홉 가지를 각각 한 단위로 둔다. 기준 작업(1 km², 4K 사진 약 2,000장)을 12 GB GPU에서, 줄인 규모를 8 GB GPU에서 돌리는 것이 공동 목표다.

| ID | 이름 | 목적 | 입력 | 출력 | 의존 | 구현 범위 | 검증 | 완료 조건 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| S2-22 | 적응 타일 분할 | 사진 밀도와 VRAM 예산에 맞춰 범위를 타일로 나눈다 | `SfmModel`, `CaptureRecord`, 기계 프로필 | `TileIndex { tiles: Vec<Tile { id, bounds, overlap_m, images, budget_mb }> }` 산출물 | S2-07, S2-29 | 사진 수와 점 밀도로 사분 나무를 나누고, 타일마다 어림 VRAM이 예산 안이 될 때까지 쪼갠다. 겹침 띠 폭은 모드 표 값 | `tiles_fit_budget_8gb_and_12gb`, `dense_area_gets_smaller_tiles`, `index_hash_stable` | 기준 작업이 12 GB 예산 타일로 나뉜다 |
| S2-23 | 겹침과 경계 융합 | 타일 경계에서 메시, DSM, Gaussian을 이음새 없이 합친다 | 타일별 산출물, `TileIndex` | 합친 층과 이음새 지표 | S2-22, S2-20, S2-19 | 래스터는 겹침 띠 가중 혼합, 메시는 경계 잘라 붙이기와 꼭짓점 맞추기, Gaussian은 소유 타일 규칙으로 중복을 지운다 | `seam_height_step_below_threshold`, `no_duplicate_gaussians_in_overlap`, `collision_mesh_closed_across_tiles` | 경계 높이 단차가 문턱(시작 값 5 cm) 안이다 |
| S2-24 | out-of-core 처리 | 사진, 점, Gaussian을 RAM과 VRAM에 다 올리지 않고 처리한다 | 산출물 파일, 메모리 예산 | 같은 산출물, 최대 메모리 기록 | S2-22 | 사진 디코드 캐시 상한, 점군과 메시는 타일 단위 스트림 읽기·쓰기, 학습은 타일별 사진만 올린다 | `peak_ram_under_budget_64gb`, `streamed_mesh_equals_in_memory` | 기준 작업이 RAM 64 GB 안에서 끝난다 |
| S2-25 | 체크포인트와 재개 | 단계 안에서도 끊긴 자리부터 다시 한다 | 실행 중 단계, 체크포인트 간격 | 단계별 체크포인트 파일 | S2-05, S2-26 | `job-proto`에 `Checkpoint { step, unit, path }`를 더한다. SfM은 부분 모델, 조밀은 끝난 타일, 학습은 반복 수 단위. 스케줄러가 양보할 때 체크포인트를 쓴다 | `resume_after_kill_matches_uninterrupted`(해시 같음 또는 지표 허용 안), `pipeline::tests::resume_from_failed_step` | 학습 중 컨테이너를 죽여도 마지막 체크포인트부터 이어 같은 결과가 나온다 |
| S2-26 | 산출물 캐시 | 같은 입력·엔진·매개변수의 산출물은 다시 만들지 않는다 | 단계 요청 | 캐시 적중 또는 새 산출물 | S2-05 | 키는 `sha256(입력 산출물 해시들, 엔진 이미지 digest, 매개변수 해시, 모드)`. 저장은 `blobs/sha256/`. 디스크 상한과 오래된 것부터 지우기, 월드 버전이 가리키는 것은 지우지 않는다 | `same_inputs_hit_cache`, `engine_version_change_misses`, `referenced_blob_never_evicted` | 같은 작업을 두 번 돌리면 둘째는 단계를 건너뛴다 |
| S2-27 | 증분 재구성 | 재촬영 사진을 기존 모델에 붙이고 닿은 타일만 다시 만든다 | 기존 `SfmModel`, 새 사진과 `CaptureRecord` | 새 `SfmModel`, 다시 만든 타일 목록 | S2-07, S2-28 | 새 사진은 처음 트랙에 PnP로 정합한다(COLMAP image registrator). 그다음 국소 BA. 닿은 타일만 조밀·메시·학습을 다시 돈다. 회차 수에 상한이 없고 회차마다 기록한다 | `pnp_registers_new_images`, `only_touched_tiles_rebuilt`, `round_two_improves_gap_metric` | 재촬영 한 회차가 전체 재구성 없이 들어간다 |
| S2-28 | 의존 추적 | 산출물 그래프로 무엇이 낡았는지 알고 그것만 다시 만든다 | 산출물과 `depends_on` | 낡은 산출물 목록, 다시 할 단계 계획 | S2-01 | 월드 저장소에 산출물 그래프 표. 입력이나 편집이 바뀌면 아래로 낡음 표시. UWP의 `depends_on`이 같은 그래프다 | `edit_invalidates_only_downstream`, `graph_matches_package_depends_on` | 전선 하나를 편집하면 충돌 메시와 출력만 다시 돈다 |
| S2-29 | 재구성 자원 스케줄러 | S1-15 위에 VRAM 예산, 타일 동시 수, 단계 크기 어림을 더한다 | 작업, 기계 프로필(8 GB, 12 GB), 실시간 실행 | 입장 결정, 동시 타일 수 | S1-15, S2-17 | `ResourceEstimate`를 단계·타일·모드별 어림 표로 채운다(벤치마크 실측으로 고친다). 실시간 실행이 오면 다음 타일을 미루고 체크포인트에서 양보한다 | `estimate_from_benchmark_table`, `realtime_starts_during_reconstruction`(실제 재구성), `oom_retries_with_smaller_tile` | 실시간 실행이 재구성 중에 시작되고 재구성은 OOM 없이 이어진다 |
| S2-30 | 실행 중 타일 스트리밍 | 시뮬 실행 중 기체 위치에 따라 타일을 싣고 내린다 | UWP 타일 색인, 기체 위치 | 엔진에 실린 타일 집합 | S2-04, S2-22 | Gazebo는 우리 플러그인이 타일 모델을 넣고 뺀다. 충돌 타일은 기체 둘레 반경을 늘 싣는다. Isaac은 S6-04가 같은 규칙을 쓴다 | `collision_tile_loaded_before_vehicle_arrives`, `memory_flat_on_long_flight`, 운용 e2e `vehicle_crosses_tile_boundary` | 2 km를 넘는 월드를 기체가 건너도 충돌이 끊기지 않는다 |

- 라이선스. 아홉 단위 모두 우리 코드다. 증분 정합은 COLMAP(BSD-3)을 부른다.

#### S2-31 착륙 뒤 품질 분석

- **목적.** 착륙 뒤 Preview 재구성으로 어디가 모자란지 찾고 각 대상의 신뢰도를 낸다. 비상업 의존 없이 만든다.
- **입력.** 소티 아카이브(촬영 기록 포함), Preview 모드 SfM, 계획 품질 모델.
- **출력.** `QualityMap { cells: Vec<CellQuality { views, angle_spread, stereo_pairs_in_window, gsd, reproj_px, track_count, depth_uncertainty, score, reasons }> }`, 대상 후보 목록과 신뢰도.
- **의존.** S2-06, S2-07, S2-17, G6-18.
- **구현 범위.**
  - 1단계 예측기는 기하·덮기 기반이다. 셀마다 시점 수, 스테레오 각 8~60° 쌍 수, 입사각, GSD, 희소 점의 재투영 오차와 트랙 수, 기선/깊이 비로 어림한 삼각측량 불확실도를 점수로 합친다. 가중치는 데이터 파일이다. 신뢰도는 그 점수와 입력 사진 신뢰도로 정한다.
  - 2단계 학습 예측기는 뒤의 일이다. 우리 데이터(재촬영 전후 지표)로 학습하고, 백본은 `Commercial` 표지가 있는 것만 쓴다(예. DA3 Small·Base, `map-anything-apache`). OpenFlyScan 예측기는 Pi3X 문제가 풀리면 레지스트리에 `Predictor` 항목으로 다시 본다.
  - 분석은 현장 GCS PC에서도 돌 수 있게 GPU 없는 길(희소 SfM CPU)을 둔다. 어디서 돌지는 미결 질문 4.
- **라이선스.** 우리 코드, COLMAP BSD-3.
- **검증.** 계산. `quality_map_flags_synthetic_gap`, `narrow_baseline_cell_flagged`, `low_confidence_capture_lowers_score`, `no_research_engine_in_analysis`. `parity/recon/survey_archive_01`에서 일부러 뺀 띠 자리가 상위 대상으로 나온다.
- **완료 조건.** 띠 하나를 뺀 아카이브에서 그 자리가 높은 신뢰도의 대상으로 나온다.

#### S2-32 재촬영 계획기와 재방문 회차

- **목적.** 품질 지도에서 예산 안의 재촬영 띠 묶음을 골라 `ReshootRequest`로 보내고, 돌아온 사진을 증분으로 넣는 회차를 돈다.
- **입력.** `QualityMap`, 예산(사진 수, 경로 길이, 시간, 고도 범위), 지형, 이전 회차 기록.
- **출력.** `ReshootRequest`(G4-34 형식), 회차 기록 `RevisitRound { round, request, accepted, new_images, before, after }`.
- **의존.** S2-31, S2-27, G4-34.
- **구현 범위.**
  - 대상마다 국소 연직+4방향 격자 또는 짧은 평행 띠 후보를 만들고, 새 시점 3장 이상과 스테레오 각 8~60°를 만족하는 후보만 남긴다.
  - 고르기는 예산 제약이 있는 탐욕적 띠 묶음 고르기다(점수 이득/비용).
  - 요청은 제안일 뿐이다. GCS가 안전 검사와 승인을 한다. Studio는 임무 파일을 내지 않는다.
  - 회차. 승인되어 날아 온 사진을 PnP로 붙이고(S2-27) 품질 지도를 다시 계산해 전후를 기록한다. OpenFlyScan은 한 회차만 보고했지만 우리는 회차 상한을 설정으로 두고(기본 3) 이득이 문턱 아래면 멈춘다.
  - 연산 `POST /api/world/v1/captures/{id}/reshoot-requests`, `GET .../rounds`. 짝지은 GCS로 보내기는 S1-12 연결을 쓴다.
- **라이선스.** 우리 코드. 고르기 방식은 OpenFlyScan(Apache-2.0)을 참고하고, 코드를 옮기면 NOTICE를 단다.
- **검증.** 계산. `selection_respects_every_budget`, `targets_get_three_views_in_angle_window`, `request_fixture_matches_world_api`, `round_stops_when_gain_below_threshold`. e2e `reshoot_round_trip`(가짜 GCS가 승인하고 SITL 사진을 돌려줌).
- **완료 조건.** 한 회차가 요청 → GCS 승인 → 사진 → 증분 정합 → 전후 지표까지 돈다.

#### S2-33 벤치마크와 충실도 검증 하네스

- **목적.** 모든 엔진과 모드를 같은 기준 데이터셋과 보류 평가로 재고, 엔진 들이기와 회귀 판정의 근거를 만든다.
- **입력.** 기준 데이터셋, 분할 규칙, 엔진 목록, 기계 프로필.
- **출력.** `BenchmarkRun` 기록(`ValidationRecord { kind: ReconBenchmark }`), UWP의 `BenchmarkReport` 산출물.
- **의존.** S2-17, S2-18. 엔진 단위가 합쳐질 때마다 항목이 는다.
- **구현 범위.**
  - `parity/recon/bench/`. 단계마다 벽시계 시간, 최대 VRAM·RAM, 디스크. 품질은 SfM 지표, 기하(검사점 수평·수직 RMSE, DSM 차이, 카메라 잔차), 겉모습(보류 사진 PSNR·SSIM. LPIPS는 가중치 라이선스를 확인할 때까지 보고만), 출력 시간(Gazebo, Isaac), 렌더 FPS.
  - 분할 규칙과 데이터셋 정의는 8절.
  - 기록은 기계 프로필(GPU, VRAM, CPU, RAM, OS, 드라이버, CUDA)과 엔진 판을 함께 싣는다. 이전 기록보다 나빠지면 실패다.
- **라이선스.** 우리 코드. 연구 범위 엔진은 `scope=Research` 실행에서만 돈다.
- **검증.** 모든 PR 수준과 시뮬 PC 주간. `split_is_deterministic`, `heldout_never_in_training`(학습 입력 목록과 보류 목록의 교집합이 비어 있음), `regression_flagged`, `machine_profile_recorded`.
- **완료 조건.** 기준 데이터셋 축소판에서 COLMAP+3DGRUT과 COLMAP+gsplat의 기록이 나오고, 보류 사진이 학습에 들어가면 시험이 실패한다.

#### S2-34 대체 SfM 후보 평가 (P2, 연구 범위)

- **목적.** GLUEMAP 등 대체 SfM을 라이선스와 성능으로 따져, 기본이 문턱을 넘지 못하는 경우에만 쓸 대체로 들일지 정한다.
- **입력.** S2-33 하네스, 후보 엔진과 가중치.
- **출력.** 판단 기록 `docs/decisions/alt-sfm.md`, 레지스트리 항목(표지 포함).
- **의존.** S2-33.
- **구현 범위.** GLUEMAP을 Apache 판 MapAnything 백본(`map-anything-apache`)으로 묶어 볼 수 있는지 확인한다. 나머지 의존(LightGlue, Doppelgangers++, VGGSfM, SALAD)의 라이선스를 하나씩 확인하기 전에는 연구 범위다. VGGT-1B-Commercial은 군사 용도 제외 조건 때문에 미결 질문 3이 풀린 뒤에만 본다.
- **라이선스.** 위 표대로 조건부. 확인 전에는 연구 전용.
- **검증.** 벤치마크 기록. `alt_sfm_only_on_gate_failure`.
- **완료 조건.** 후보마다 라이선스 판정과 수치가 판단 기록에 남는다.

#### S2-35 Gazebo Gaussian 카메라 렌더러 (R&D 트랙)

- **목적.** Gazebo 시뮬 카메라가 Gaussian 층을 그리게 해서 Gazebo도 W3 겉모습을 내게 한다.
- **입력.** UWP의 `Gaussian` 층과 `CollisionMesh`, Gazebo 카메라 자세, 장면의 동적 물체(기체, 자산).
- **출력.** FHD 카메라 영상. 깊이 합성된 Gaussian 배경과 Gazebo 물체.
- **의존.** S2-19, S2-04, S1-10. S2 끝 조건과 무관하다.
- **구현 범위.** gz-sim 렌더링 센서 플러그인. gsplat(Apache-2.0) CUDA 래스터라이저로 배경 색과 깊이를 그리고, Gazebo(Ogre) 장면의 깊이와 픽셀마다 앞뒤를 가린다. 센서 시각과 lockstep을 맞춘다. 단계는 오프라인 렌더 → 실시간 30 FPS → 그림자·노출 맞추기 순이다. 단계마다 판단 기록을 남기고, 목표에 못 미치면 멈추는 결정도 기록한다.
- **라이선스.** gsplat Apache-2.0, Gazebo Apache-2.0. Inria 래스터라이저는 쓰지 않는다.
- **검증.** 시뮬 PC. `gaussian_camera_fhd_fps`(목표 30 이상, 초기 목표), `vehicle_occludes_background_correctly`, `heldout_view_psnr_vs_isaac`.
- **완료 조건.** 기준 현장 월드에서 Gazebo FHD Gaussian 카메라가 초기 목표 FPS를 내고, 기체가 배경 앞에 바르게 그려진다.

#### S6-08 AirSim·Project AirSim 출력기 인터페이스 (인터페이스만)

- **목적.** 뒤의 대상인 AirSim 계열이 UWP만으로 붙을 수 있도록 인터페이스를 정해 둔다.
- **입력.** UWP 형식, `WorldExporter` trait.
- **출력.** `world-export::target::AirSim` 능력 선언(필요 층, 좌표 규칙), 문서 `docs/decisions/airsim-interface.md`. 실제 출력 코드는 없다.
- **의존.** S2-04, S2-15.
- **구현 범위.** `trait WorldExporter { fn target(&self) -> ExportTarget; fn needs(&self) -> LayerNeeds; fn export(&self, uwp: &UwpReader, out: &Path) -> Result<ExportReport, ExportError>; }`(S2-04가 처음 만든다). AirSim은 `needs`와 좌표 규칙(UE 단위 cm, 원점, 축 방향)만 구현하고 `export`는 `Unsupported`를 돌려준다.
- **라이선스.** 우리 코드. UE와 AirSim 조건은 구현할 때 본다.
- **검증.** 모든 PR 수준. `airsim_declares_needs_without_export`, `every_exporter_reads_only_uwp`(crate 그래프).
- **완료 조건.** AirSim 대상이 레지스트리에 인터페이스로 보이고 출력은 미지원으로 답한다.

#### S6-09 엔진별 카메라 충실도 비교

- **목적.** 같은 보류 자세에서 실제 사진과 시뮬 카메라 영상을 비교해 월드 W 축의 근거를 만든다.
- **입력.** 보류 사진과 자세(S2-33 분할), Gazebo(메시) 실행, Isaac(Gaussian) 실행.
- **출력.** `ValidationRecord { kind: SensorFidelity }`. 엔진마다 PSNR, SSIM, GSD 차이, FHD FPS.
- **의존.** S6-04, S2-33, S6-06.
- **구현 범위.** 시뮬 카메라를 보류 자세에 두고 같은 내부 매개변수로 찍는다. 하늘과 움직이는 물체는 마스크로 뺀다. 결과는 실행 기록의 충실도 근거에 붙는다.
- **라이선스.** 우리 코드.
- **검증.** 시뮬 PC 야간. `fidelity_record_per_engine`, `gsd_check_matches_plan`, `isaac_gaussian_camera_fhd_fps`.
- **완료 조건.** 기준 현장 월드에서 두 엔진의 카메라 충실도 기록이 나온다.

### 출력기 정리

| 대상 | 단위 | 읽는 층 | 상태 |
| --- | --- | --- | --- |
| Gazebo SDF·메시 | S2-04(다시 씀) | `CollisionMesh`, `SensorMesh`, `Ortho`, `Dtm`, `Obstacles`, `TileIndex` | 제품 첫 대상 |
| Gazebo Gaussian 카메라 | S2-35 | `Gaussian`, `CollisionMesh` | R&D 트랙 |
| Isaac Sim USD | S6-04(다시 씀) | `Gaussian { 3dgrut }`의 USD, `CollisionMesh`, `Dtm` | 제품 둘째 대상. NuRec 컨테이너는 법무 확인 뒤 |
| AirSim, Project AirSim | S6-08 | 선언만 | 인터페이스만 |

## 3. 삭제 및 통합 대상

- 지운다.
  - G4-08의 `POST /api/ops/v1/missions/world-capture/reshoot`(GeoJSON). G4-34가 대신한다.
  - S2-06의 `GET /captures/{id}/supplement-mission`과 Ordered Mission Schema 0.2 파일 내보내기. Studio는 비행할 수 있는 임무를 만들지 않는다.
  - S6-04의 "3DGUT 라이선스 미확인" 위험과 그 조건 분기. 3DGRUT는 Apache-2.0으로 확인되었다.
  - `sim-to-real.md`와 계획의 "OpenMVS 라이선스 미확인" 문장. AGPL-3.0으로 확인되어 "쓰지 않음"으로 바꾼다.
- 합친다.
  - S2-10의 재개와 내용 해시 재사용 → S2-25(체크포인트·재개), S2-26(산출물 캐시), S2-28(의존 추적).
  - S2-07의 조밀 재구성, 메시, `simi-recon-raster` → S2-20(기하 엔진).
  - G4-23의 `structures` 칸 → G4-33의 `CaptureProfile::BuildingOrbit`.
  - `world::exporters::*` → 새 crate `world-export`(S2-04가 만든다).
- 남긴다.
  - gsplat(S2-09)은 기준선과 대체 엔진으로 남는다.
  - G6-09의 촬영 판정과 재점검 임무는 측량용으로 남는다.
  - S1-15 스케줄러는 그대로이고 S2-29가 그 위에 더한다.

## 4. 개발 의존성

```mermaid
graph TD
  subgraph GCS
    G406[G4-06 UWP 형식 판1] --> G434
    G408[G4-08 월드 캡처 Δ] --> G433[G4-33 프로필 조합]
    G419[G4-19 지형 추종] --> G433
    G423[G4-23 구조물 고리] --> G433
    G421[G4-21 공역] --> G434[G4-34 재촬영 요청·승인]
    G422[G4-22 안전 설정] --> G434
    G433 --> G434
    G611[G6-11 아카이브 Δ] --> G618[G6-18 촬영 기록·신뢰도]
    G603[G6-03 자동 받기] --> G619
    G618 --> G619[G6-19 착륙 뒤 대조]
    G434 --> G619
    G619 --> G435[G4-35 비행 중 분석 후순위]
  end
  subgraph Studio
    S201[S2-01 층 Δ] --> S215[S2-15 UWP 쓰기·읽기]
    G406 --> S215
    S205[S2-05 컨테이너 Δ] --> S217[S2-17 처리 모드]
    S217 --> S218[S2-18 엔진 레지스트리]
    S218 --> S233[S2-33 벤치마크 하네스]
    S206[S2-06 들여오기 Δ] --> S207[S2-07 COLMAP 4.x]
    G618 --> S206
    S218 --> S207
    S207 --> S221[S2-21 정렬·공통 CRS]
    S115[S1-15 스케줄러] --> S229[S2-29 재구성 스케줄러]
    S229 --> S222[S2-22 적응 타일]
    S207 --> S222
    S222 --> S224[S2-24 out-of-core]
    S205 --> S226[S2-26 산출물 캐시]
    S226 --> S225[S2-25 체크포인트]
    S201 --> S228[S2-28 의존 추적]
    S222 --> S220[S2-20 기하 엔진]
    S222 --> S219[S2-19 3DGRUT]
    S220 --> S223[S2-23 경계 융합]
    S219 --> S223
    S215 --> S204[S2-04 Gazebo 출력기 Δ]
    S223 --> S210[S2-10 이어 붙이기]
    S210 --> S211[S2-11 정확도]
    S204 --> S230[S2-30 타일 스트리밍]
    S207 --> S231[S2-31 착륙 뒤 분석]
    S228 --> S227[S2-27 증분 재구성]
    S231 --> S232[S2-32 재촬영 계획기]
    S227 --> S232
    G434 --> S232
    S233 --> S234[S2-34 대체 SfM P2]
    S219 --> S235[S2-35 Gazebo Gaussian R&D]
    S219 --> S604[S6-04 Isaac 출력기 Δ]
    S604 --> S609[S6-09 카메라 충실도]
    S204 --> S608[S6-08 AirSim 인터페이스]
    S211 --> S216[S2-16 수용 시험]
    S232 --> S216
  end
```

- 경계는 둘이다. GCS 쪽 형식(G4-06 UWP, G4-34 재촬영 요청, G6-18 촬영 기록)이 먼저 합쳐지고, Studio는 그 형식을 태그로 고정해 쓴다. 형식을 바꾸려면 simi-gcs PR이 먼저라는 지금 규칙을 그대로 쓴다.

## 5. 기술적 위험 요소

| 위험 | 내용 | 대응 |
| --- | --- | --- |
| 라이선스 | GLUEMAP 기본 백본(Pi3)과 일부 의존이 비상업이거나 미확인이다. VGGT-1B-Commercial은 군사 용도를 뺀다. 3DGRUT의 `plyfile`은 GPL-3.0이다. COLMAP을 CGAL과 빌드하면 GPL 조건이 붙는다. NuRec 컨테이너와 Omniverse는 NVIDIA 조건이다. OpenMVS는 AGPL이다 | 레지스트리 표지와 `UwpError::LicenseScope`로 구조에서 막는다. 컨테이너마다 의존 라이선스 목록을 만들고 CI가 GPL·NC 표지를 찾으면 실패시킨다(`container_has_no_gpl_python_deps`). COLMAP은 CGAL 없이 빌드한다. NuRec·Isaac은 법무 결정 전에는 고객이 받은 이미지를 가리킨다 |
| VRAM 8 GB, 12 GB | 1 km², 4K 2,000장은 한 번에 올라가지 않는다. 학습과 조밀 재구성이 OOM을 낸다 | 적응 타일(S2-22), out-of-core(S2-24), 모드별 해상도(S2-17), VRAM 어림 표(S2-29), OOM이면 타일을 줄여 다시(`oom_retries_with_smaller_tile`). 8 GB는 줄인 규모 목표를 따로 둔다(8절) |
| 3DGRUT 컨테이너와 CUDA 판 | 3DGRUT는 CUDA 11.8~12.8(기본 12.8), 13.0은 실험이다. Linux와 Windows(UV 설치 스크립트)를 지원하지만 Studio는 Ubuntu의 Docker Engine을 전제로 한다. tiny-cuda-nn은 GPU 구조별 빌드가 필요하다 | 컨테이너 하나를 CUDA 12.8로 판 고정하고 `sm_86;sm_89;sm_120`을 함께 빌드한다. Windows `simi-dev`는 Docker Desktop의 WSL2 GPU로 같은 이미지를 쓰고, 안 되면 `CpuRendering`처럼 degraded로 알린다. 검증 기계 OS는 미결 질문 2 |
| RTX 5070 (Blackwell, sm_120) | PyTorch는 2.7.0부터 CUDA 12.8 wheel로 Blackwell을 받는다. Windows cu128 wheel의 sm_120 포함은 확인하지 못했다. COLMAP CUDA 빌드도 `CMAKE_CUDA_ARCHITECTURES`에 120이 있어야 한다 | 모든 이미지 PyTorch 2.7 이상, CUDA 12.8 이상. 시뮬 PC 시험 `gpu_arch_supported`가 이미지마다 `torch.cuda.get_arch_list()`와 COLMAP 빌드 정보에 sm_120이 있는지 본다. 드라이버는 CUDA 12.8을 받는 판 줄기로 고정한다 |
| RTK 없는 기하 정확도 | RTK가 없으면 절대 위치가 m 수준으로 흐리고 축척이 표류할 수 있다. 재촬영은 상대 기하는 고치지만 절대 오차는 못 고친다 | 사진별 신뢰도로 사전 값 가중치를 정한다(S2-07). 공개 DEM 정합과 지상 기준점으로 정렬(S2-21). 정확도 보고서 등급이 낮게 적히고 충실도 근거에 따라간다. 3D 촬영 임무는 RTK 고정을 업로드 경고로 계속 알린다(G4-08) |
| Gazebo Gaussian 합성 | Ogre 장면과 Gaussian 래스터의 깊이 순서, 반투명 경계, 센서 시각, 30 FPS가 모두 열려 있다 | R&D 트랙(S2-35)으로 떼어 S2 끝 조건에서 뺀다. 단계마다 측정과 판단 기록. 제품 Gazebo는 메시로 W2를 낸다 |
| 수직 datum 충돌 | GCS 지형은 EGM2008 정표고만 받는다(G4-05). Studio 계획은 KNGeoid18 정표고로 저장한다고 적었다 | 저장 기준을 타원체고로 바꾸고 층마다 datum을 싣는다(S2-01 Δ, S2-21). GCS 프로필 지형은 EGM2008로 바꿔 낸다. 시험 `gcs_profile_terrain_is_egm2008` |
| 디스크 | 4K 2,000장은 수십 GB(추정)이고 중간 산출물은 그보다 몇 배다. 개발 PC 여유는 약 60 GB다 | 산출물 캐시 상한과 지우기(S2-26). 벤치마크 데이터셋은 저장소 밖 시뮬 PC에 두고 sha256 목록만 저장소에 둔다. 시뮬 PC 디스크 요구를 설치 문서에 적는다(1 TB 이상 제안) |
| 시간 초기 목표 | 첫 월드 48 h는 타일 수와 학습 반복 수에 크게 기댄다(추정) | 벤치마크로 단계별 시간을 먼저 재고(S2-33을 앞자리에 둔다), 가장 큰 단계부터 줄인다. 목표는 합격 기준이 아니라 추적 지표다 |
| 현장 분석 위치 | 착륙 뒤 분석을 현장에서 하려면 Studio(GPU)가 현장에 있어야 한다 | GCS 단독 기하 대조(G6-19)를 먼저 둔다. Studio Preview 분석(S2-31)은 짝지은 Studio가 닿을 때 더한다 |
| 실시간 실행과 GPU 다툼 | 재구성이 시뮬 실행과 GPU를 다툰다 | S1-15 규칙 유지. S2-29가 체크포인트에서 양보한다 |

## 6. 예상 개발 공수

- 에이전트 PR은 계획의 PR 하나 크기다. 사람 주는 한 사람이 그 PR을 리뷰 가능한 상태까지 만드는 데 드는 어림이다. 모두 어림(추정)이다.

| 단위 | 에이전트 PR | 사람 주 |
| --- | --- | --- |
| G4-06 Δ (UWP 판 1) | +1 | 0.5~1 |
| G4-08 Δ | 0(범위 이동) | 0.3~0.5 |
| G4-33 프로필 조합 | 1~2 | 1~2 |
| G4-34 재촬영 요청·승인 | 2 | 2~3 |
| G6-18 촬영 기록·신뢰도 | 2 | 2~3 |
| G6-19 착륙 뒤 대조 | 1 | 1~2 |
| G4-35 비행 중 분석(후순위) | 2~3 | 3~5 |
| **GCS 합** | **9~11** | **9.8~16.5** |
| S2-07 Δ COLMAP 4.x | +1 | 1~2 |
| S2-15 Δ UWP | +1 | 1~1.5 |
| S2-01, S2-04, S2-06, S2-09, S2-10 Δ | +0~1 | 1~2 |
| S6-04 Δ | +1 | 1~2 |
| S2-17 처리 모드 | 1 | 0.5~1 |
| S2-18 엔진 레지스트리 | 1~2 | 1~2 |
| S2-19 3DGRUT | 2 | 2~4 |
| S2-20 기하 엔진 | 2~3 | 3~5 |
| S2-21 정렬·공통 CRS | 1 | 1~2 |
| S2-22 적응 타일 | 1~2 | 2~3 |
| S2-23 경계 융합 | 2 | 2~4 |
| S2-24 out-of-core | 2 | 2~4 |
| S2-25 체크포인트·재개 | 1 | 1~2 |
| S2-26 산출물 캐시 | 1 | 1~1.5 |
| S2-27 증분 재구성 | 2 | 2~3 |
| S2-28 의존 추적 | 1 | 1~2 |
| S2-29 재구성 스케줄러 | 1~2 | 1.5~2.5 |
| S2-30 타일 스트리밍 | 2 | 2~4 |
| S2-31 착륙 뒤 분석 | 2 | 2~3 |
| S2-32 재촬영 계획기 | 2 | 2~3 |
| S2-33 벤치마크 하네스 | 2~3 | 2~4 |
| S2-34 대체 SfM(P2) | 1~2 | 1~2 |
| S6-08 AirSim 인터페이스 | 1 | 0.5~1 |
| S6-09 카메라 충실도 | 1~2 | 1~2 |
| **Studio 합(R&D 제외)** | **32~40** | **34~61** |
| S2-35 Gazebo Gaussian R&D | 4~8 | 6~12 |

## 7. 우선순위와 권장 순서

| 등급 | 단위 | 이유 |
| --- | --- | --- |
| P0 | G4-06 Δ, G4-08 Δ, G4-33, G6-18, S2-01 Δ, S2-05 Δ, S2-17, S2-18, S2-07 Δ, S2-21, S2-15 Δ, S2-04 Δ, S2-20, S2-09 Δ, S2-19, S2-22, S2-23, S2-24, S2-25, S2-26, S2-28, S2-29, S2-33 | 한 번 재구성해 UWP로 내고 Gazebo에 띄우는 줄기, 12 GB에서 1 km²를 돌리는 데 필요한 것, 형식 셋 |
| P1 | G4-34, G6-19, S2-31, S2-32, S2-27, S2-30, S6-04 Δ, S6-09 | 재촬영 고리(착륙 뒤 먼저), 큰 월드 실행, Isaac 둘째 대상 |
| P2 | S2-34, S6-08, S2-35(R&D 트랙) | 대체 SfM, AirSim 인터페이스, Gazebo Gaussian |
| 후순위 | G4-35, 학습 품질 예측기(S2-31 2단계) | 사용자 결정대로 비행 중 분석은 뒤. 학습 예측기는 데이터가 쌓인 뒤 |

- 권장 순서. 전체 순서(GCS → Studio → drone)는 그대로다.
  1. GCS G4 진행 중에 G4-06(UWP 판 1)과 G4-08 Δ, 그다음 G4-33. 형식을 먼저 굳힌다.
  2. GCS G6에서 G6-11 Δ와 G6-18, G6-19. 재촬영 계약 G4-34는 G4-21·G4-22 뒤, G4 끝 시연 전에 넣는다.
  3. Studio S2 앞자리. S2-01 Δ → S2-05 Δ → S2-17 → S2-18 → S2-33(하네스를 먼저 세워 이후 모든 엔진을 같은 자로 잰다) → S2-15 Δ → S2-04 Δ(W1 UWP로 Gazebo).
  4. S2-06 Δ → S2-07 Δ → S2-21 → S2-26 → S2-28 → S2-25 → S2-29 → S2-22 → S2-24.
  5. S2-20 → S2-09 Δ → S2-19 → S2-23 → S2-08 → S2-10 → S2-11.
  6. S2-31 → S2-27 → S2-32 → S2-12~S2-14(화면은 UI 디자인 뒤) → S2-30 → S2-16.
  7. S6에서 S6-04 Δ → S6-09. S6-08은 S6 끝 전에 아무 때나.
  8. S2-35 R&D는 S2-19가 합쳐진 뒤 따로 돈다.

## 8. 검증 및 합격 기준

### 초기 목표 (합격 기준이 아님)

- 사용자가 준 초기 목표다. 합격 판정에 쓰지 않고 S2-33 하네스가 매주 추적한다.

| 항목 | 초기 목표 | 잴 때의 조건 |
| --- | --- | --- |
| 첫 월드 | 48 h 이하, 최적화 뒤 12 h 이하 | 기준 작업(1 km², 4K 약 2,000장), Standard 모드, 검증 기계(i7 13세대, RTX 5070 12 GB, RAM 64 GB). 촬영 들여오기부터 UWP 저장까지 벽시계 |
| Gazebo 출력 | 10분 이하 | 같은 월드 UWP에서 `world-export::gazebo` 시작부터 Gazebo가 띄울 수 있는 파일까지 |
| Isaac 출력 | 20분 이하 | 같은 UWP에서 `world-export::isaac` 시작부터 USD까지 |
| Gaussian 카메라 | FHD 30 FPS 이상 | Isaac(S6-09)과 Gazebo R&D(S2-35) 각각. 기체 하나, 실시간 배수 0.95 이상 유지 |
| RTX 4060 8 GB | 줄인 규모가 끝까지 돈다(제안. 0.25 km², 약 500장) | 같은 파이프라인, 8 GB 기계 프로필. 규모는 미결 질문 9 |

### 기준 데이터셋

- 이름은 `reference_site_v1`이다. 사용자가 정할 기준 현장(지금 계획의 미결 사항 1) 한 곳을 G4-33 프로필로 찍는다. 약 1 km², 4K 약 2,000장, 연직 + 교차 격자 + 다섯 방향 사선 + 건물 고리, RTK 고정.
- 재구성에 쓰지 않는 RTK 검사점을 15개 이상 둔다. 이 검사점은 지상 기준점으로 쓰지 않는다.
- 축소판 `reference_site_mini`(약 150장, 8 GB에서 도는 크기)는 야간 시험에 쓴다. 기준 현장이 정해지기 전에는 기존 측량 소티 아카이브 `survey_archive_01`을 쓴다.
- 데이터는 저장소 밖 시뮬 PC에 두고, 사진마다 sha256을 적은 `parity/recon/datasets.toml`만 저장소에 둔다.

### 보류 평가

- 분할 규칙은 `parity/recon/split.toml`에 seed와 함께 고정한다.
  - 보간 보류. 띠마다 8장에 1장.
  - 외삽 보류. 프로필마다 띠 하나 전체와 고리 고도 하나 전체.
  - 기하 보류. 위의 RTK 검사점.
- 보류 사진은 SfM, 조밀 재구성, 학습 어디에도 들어가지 않는다. 학습이 끝나 모델이 얼면, 보류 사진의 자세는 언 모델에 PnP로 따로 구한다(모델은 고치지 않는다). 그 자세에서 렌더한 영상과 실제 사진을 비교한다. RTK 자세와의 차이도 함께 적는다.
- 지표. 겉모습은 PSNR, SSIM(판정), LPIPS(보고만). 기하는 검사점 수평·수직 RMSE, DSM 차이, 카메라 잔차, 충돌 메시와 센서 메시의 Hausdorff. 하늘과 움직이는 물체는 마스크로 뺀다.
- `heldout_never_in_training`이 모든 벤치마크 실행에서 먼저 돈다. 하나라도 섞이면 그 실행은 무효다.

### 단위별 합격 시험

| 단위 | 시험 | parity 데이터 |
| --- | --- | --- |
| G4-33 | `compose_dedups_shared_points`, `quality_counts_union_of_profiles`, `terrain_follow_applies_to_every_profile` | `parity/fixtures/world_capture/profiles_*.json`(합성 현장 셋) |
| G4-34 | `reshoot_never_uploads_without_approval`, `target_in_prohibited_airspace_dropped_with_reason`, `every_kept_target_passes_upload_checks` | `world-api/tests/fixtures/reshoot-minimal.json`, 127.0.0.1 가짜 V-World |
| G6-18 | `capture_join_interpolates_pose`, `rtk_float_lowers_pose_confidence`, `captures_round_trip_in_archive` | `record-api/tests/fixtures/minimal.simisortie` |
| G6-19 | `audit_finds_missing_trigger_strip`, `stereo_angle_window_applied` | SITL 월드 캡처 소티 하나(트리거 띠 하나 끊음) |
| S2-07 | `registered_ratio ≥ 0.95`, 카메라 잔차 중앙값 0.1 m 이하 | `survey_archive_01` |
| S2-15 | `gcs_profile_terrain_is_egm2008`, `research_artifact_refused_in_product_scope`, `world_package_to_gcs` | `world-api/tests/fixtures/minimal.simiworld` |
| S2-17·S2-18 | `preview_has_no_gaussian`, `product_chain_rejects_research_entry`, `fallback_runs_only_after_gate_failure` | 단위 시험 |
| S2-19 | `grut_fits_8gb_budget`, `grut_vs_gsplat_heldout_psnr` | `reference_site_mini` |
| S2-20 | `collision_within_epsilon_of_sensor_mesh`, `collision_tiles_watertight` | `survey_archive_01` |
| S2-21 | `layers_share_one_alignment`, `egm2008_and_kngeoid18_conversions_match_reference` | 공개 검사점 |
| S2-22~S2-30 | 위 큰 월드 표의 시험 이름 | `reference_site_mini`, 큰 규모는 `reference_site_v1` 주간 |
| S2-31·S2-32 | `quality_map_flags_synthetic_gap`, `selection_respects_every_budget`, `reshoot_round_trip` | `survey_archive_01`에서 띠 하나 뺀 판 |
| S2-33 | `split_is_deterministic`, `heldout_never_in_training`, `regression_flagged` | `split.toml` |
| S6-09 | `fidelity_record_per_engine`, `isaac_gaussian_camera_fhd_fps` | `reference_site_v1` 보류 자세 |
| S2-16 Δ | 기존 셋 + `gazebo_world_from_uwp_only`, `benchmark_record_exists` | `reference_site_v1` |

## 9. 승인되면 바뀌는 단위 수와 미결 질문

### 단위 수

| 계획 | 지금 | 승인 뒤 | 늘어난 단위 |
| --- | --- | --- | --- |
| GCS | `main` 125, PR #80 합친 뒤 142 | 147(PR #80 포함), PR #80이 빠지면 130 | G4-33, G4-34, G4-35, G6-18, G6-19 (5) |
| Studio | 98 | 119 | S2-17~S2-35 (19), S6-08, S6-09 (2) |

- 다시 쓴 단위(G4-06, G4-08, G6-11, S2-01, S2-04, S2-05, S2-06, S2-07, S2-09, S2-10, S2-15, S2-16, S6-04)는 수가 바뀌지 않는다.
- S2-35는 R&D 트랙이라 Studio 끝 정의에 넣지 않는다. 숫자에는 넣었다.
- `python parity/check_plan_coverage.py`는 계획 PR에서 새 단위를 부록 B(또는 새 기능 행)에 넣어야 통과한다.

### 미결 질문 (사용자 결정)

1. 기준 현장 한 곳. S2-07 전에 정한다(기존 미결). 1 km² 규모와 검사점 15개 이상을 둘 수 있는 곳이어야 한다.
2. 검증 기계 OS. 계획은 시뮬 PC를 Ubuntu 24.04로 둔다. i7 13세대 + RTX 5070 기계가 Ubuntu인지, Windows 11 + WSL2인지에 따라 3DGRUT·PyTorch 설치 길이 달라진다.
3. 군사·국방 고객이 있는가. 있으면 VGGT-1B-Commercial(군사 용도 제외)은 후보에서 뺀다.
4. 착륙 뒤 분석을 어디서 하는가. 현장에 GCS PC만 가면 G6-19 기하 대조까지다. Studio(GPU)가 현장에 가거나 원격으로 닿으면 S2-31 Preview 분석을 함께 쓴다.
5. NuRec 컨테이너, Omniverse, Isaac Sim 배포와 USD 산출물 사용 조건. 법무 결정 전에는 3DGRUT 산출물을 우리 출력기로만 싣는다.
6. 수직 datum. UWP 저장 기준을 타원체고로 하고 GCS 지형은 EGM2008로, 국내 보고는 KNGeoid18로 내는 안을 승인하는가. EGM2008 격자를 설치본에 넣는 조건도 함께 확인한다.
7. 기능 ID. 새 단위를 부록 B(기반)로 둘지, 명세에 새 기능 행(예. MIS 촬영 프로필 조합, MIS 재촬영 승인, REC 촬영 기록, STU 처리 모드, STU 재촬영 회차)을 더할지.
8. 학습 품질 예측기 연구. 우리 촬영 데이터로 상업 사용 가능한 백본 위에 예측기를 학습하는 연구를 후순위로 둘지.
9. RTX 4060 8 GB의 "제한 규모" 정의. 제안은 0.25 km², 약 500장이다.
10. Gazebo 판. R&D 렌더러(S2-35)가 붙을 Gazebo 판 줄기(Harmonic 또는 그 뒤)를 S1-03의 판과 같이 고정해도 되는가.
11. OpenMVS. 저자에게 상업 라이선스를 따로 받을 뜻이 있는가. 없으면 지금처럼 쓰지 않는다.
