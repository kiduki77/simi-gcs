# 제안. Universal Real-to-Sim World Engine 계획 변경안

> 반영함. 사용자가 2026-12-09에 승인했고 계획 PR #PRNUM이 `simi-gcs.md`, `simi-studio.md`, `../design/sim-to-real.md`, 명세에 옮겼다. 구현은 그 문서를 따른다. 이 문서는 근거 기록으로만 남는다.

- 상태. **승인됨(2026-12-09), 계획에 반영함.** 위 머리 글을 본다.
- 작성일 2026-12-09. 같은 날 사용자 답을 반영해 고쳤다(2판). 근거는 사용자 결정(2026-12-09)과 이 문서의 라이선스 메모다.
- 비교 기준. `main`의 `simi-studio.md` S2·S6, `simi-gcs.md` G4·G6, 그리고 아직 합쳐지지 않은 PR #80(`g4-plan-mission-business`)의 G4-18~G4-32다. 이 제안은 PR #80이 합쳐진다고 보고 쓴다.

## 사용자 결정 기록 (2026-12-09)

- 첫 판의 미결 질문에 사용자가 답했고, 라이선스 전제를 바꿨다. 이 개정은 그 답을 아래처럼 반영한다.
- 기준 현장은 국내 공개 데이터셋 `kr_skku_library`(성균관대 중앙도서관)로 정했다.
- 현장 GCS 노트북은 RTX 4060 8 GB, RAM 32 GB다. 현장 분석과 Pi3X 예측기는 이 기계를 기준으로 맞추고 잰다.

| 질문 | 사용자 답 | 반영 |
| --- | --- | --- |
| 납품 대상과 라이선스 | 판매용이 아니라 항우연(국가 연구기관) 납품용이다. "라이센스는 별로 상관하지말고 만들어 일단" | 라이선스는 엔진을 들이는 관문이 아니다. 엔진은 품질, 성능, 맞음새로만 고른다. 라이선스는 레지스트리 항목과 패키지 출처에 정보로만 싣고, 납품 전에 검토한다. 첫 판에서 라이선스로 뺀 OpenMVS, GOF, CityGaussianV2, GeoGS, GLUEMAP 기본 백본, DA3 큰 모델, OpenFlyScan Pi3X 예측기를 실력으로 다시 따졌다(라이선스 메모, 2절) |
| 기준 현장 | "한국 아무 곳이나, 데이터 있는 곳" | 성균관대 중앙도서관 일대 공개 데이터셋 `kr_skku_library`(4K 4,000장, 건물, 고정 시험 사진 200장)를 국내 기준 현장으로 정한다. 정확도(검사점)와 1 km² 규모는 이 데이터로 잴 수 없으므로 항우연 첫 실제 촬영(RTK, 검사점)을 `reference_site_v1`로 지정해 잰다(8절) |
| 검증 기계 OS | Ubuntu와 Windows+WSL2 둘 다 | 벤치마크 하네스와 컨테이너가 두 환경에서 돈다. WSL2 위험 셋(GPU 전달, 9P 파일 I/O, Docker Desktop과 WSL 안 Docker)과 대응을 5절에 적었다 |
| 국방 고객 | 없다 | VGGT-1B-Commercial의 군사 용도 제외 조건은 걸리지 않는다. VGGT는 대체 SfM 백본 후보로 남는다(S2-34) |
| 착륙 뒤 분석 위치 | 현장 GCS에서 한다. 같은 현장 방문 안에 빈 곳을 다시 찍는다 | 분석 공용 crate `capture-quality`(G6-19)와 현장 실행기(G6-20)를 GCS에 둔다. Studio 분석(S2-31)은 같은 요청 경로를 쓰는 보조 경로다. 재촬영 고리가 P0로 올라간다 |
| NuRec·Isaac 법무 검토 | 하지 않는다. 검토 없이 진행한다 | 사용자 결정으로 기록한다. 위험은 5절에 한 줄로만 남긴다 |
| 수직 datum | 질문을 고도 제한으로 읽고 "항우연이 고객이라 국가기관이라 고고도 승인 받을 수 있어서 고도 기준은 풀어놔"라고 답했다 | datum은 기술 결정으로 확정한다. 저장은 WGS84 타원체고, GCS로 가는 지형은 EGM2008, 국내 보고는 KNGeoid18이다. 고도는 아래 메모대로 다룬다 |
| RTX 4060 8 GB 규모 | 상한을 두지 않는다. "오래 걸리면 오래 걸리는대로 기다려야지" | 0.25 km² 상한을 지운다. 어떤 크기의 작업도 감지한 VRAM에 맞춰 타일과 out-of-core로 끝까지 돈다. OOM으로 실패하지 않는다. 시간, VRAM, RAM은 기록한다 |

- 고도 메모. 촬영 임무에는 고정 고도 상한이 없다. 상한은 설정 값이고, 기본값을 넘으려면 승인 번호가 필요하며 감사 기록에 남는다. 공역 차단 풀기와 같은 규칙이다. 이 규칙은 GCS 안전 설정 단위(G4-21, G4-22)가 맡고 별도 docs PR로 고친다. 이 제안의 촬영 프로필(G4-33)과 재촬영 계획(G4-34, G6-19)은 120 m나 150 m 같은 고정 상한을 가정하지 않고 안전 설정의 상한을 읽는다.

### 이번 개정에서 정한 기술 결정

- 현장 품질 예측. 기본은 기하·덮기 예측기(G6-19)다. OpenFlyScan Pi3X 예측기는 그 뒤의 둘째 단계(G6-21)이고 GPU가 있는 기계에서만 돈다. 까닭은 5절과 G6-21에 적었다.
- 기하와 텍스처. OpenMVS가 조밀 재구성, 메시, 텍스처의 첫 엔진이다. 우리 텍스처 아틀라스 단계(`simi-recon-texture`)는 만들지 않는다. Gaussian 표면 기하(CityGaussianV2, GOF, GeoGS)는 벤치마크로 들이는 후보다(S2-36).
- Gaussian 겉모습. 3DGRUT가 첫 엔진이고 gsplat이 기준선이다. 실력으로 봐도 바꿀 근거가 없다(2절 S2-19).
- 기능 ID. 새 단위는 명세에 새 기능 행으로 더한다(MIS 촬영 프로필 조합, MIS 재촬영 승인, REC 촬영 기록, REC 현장 품질 분석, STU 처리 모드, STU 재촬영 회차). 사용자가 보는 기능이라 부록 B(기반)에 숨기지 않는다.
- 우리 데이터로 학습하는 품질 예측기는 후순위다. 재촬영 전후 기록이 쌓인 뒤 다시 본다.
- R&D 렌더러(S2-35)가 붙을 Gazebo 판은 S1-03이 고정한 판 줄기를 그대로 따른다.
- EGM2008 격자는 GCS가 G4-05에서 이미 쓰는 것(GLO-30과 같은 원천)을 같이 쓴다.

## 0. 목표와 원칙

- 목표는 시뮬레이터 하나에 묶인 월드 생성기가 아니라 Universal Real-to-Sim World Generation Engine이다.
- 장면은 한 번 재구성한다. 모든 시뮬레이터 출력은 저장된 재구성을 다시 쓴다.
- 출력기는 Universal World Package(이하 UWP)에만 기댄다. 월드 저장소나 재구성 단계의 내부를 읽지 않는다.
- 엔진은 품질, 성능, 맞음새로 고른다. 라이선스는 정보로 싣고 납품 전에 검토한다(사용자 2026-12-09).
- 시뮬레이터는 Gazebo가 첫째, Isaac Sim이 둘째다. AirSim과 Project AirSim은 인터페이스만 정한다.
- Gazebo Gaussian 카메라 렌더러는 별도 R&D 트랙이다. S2 끝 조건에 들어가지 않는다.
- 재촬영 피드백은 착륙 뒤 분석이 먼저다. 분석은 현장 GCS 기계가 착륙 직후에 하고, 빈 곳은 같은 현장 방문 안에 다시 찍는다. 비행 중 분석은 뒤의 단위다.
- 모든 재촬영 임무는 GCS 안전 검사와 운용자 승인을 지난다. 현장 분석기와 Studio는 둘 다 같은 `ReshootRequest`만 만든다. 비행할 수 있는 임무는 G4-34만 만든다.
- 처음부터 완성형을 만든다. PoC를 두지 않는다. 위험은 만드는 순서의 앞자리와 상시 벤치마크로 다룬다.

### 이 제안이 지키는 구조 규칙

- 출력기는 새 crate `world-export`에 둔다. 허용 의존은 `world-api`와 `simi-geo`뿐이다. `crate_graph.toml`이 이 규칙을 검사하므로, 출력기가 `world` 내부를 읽으면 CI가 실패한다.
- 착륙 뒤 분석 코드는 새 crate `capture-quality` 하나에 둔다. 허용 의존은 `world-api`, `record-api`, `simi-geo`뿐이다. 저장소, HTTP, 운용 포트에 기대지 않는 순수 계산이다. Studio가 태그로 가져오는 crate 목록에 더한다. 그래서 GCS 현장 분석과 Studio 사무실 분석이 같은 구현을 쓴다. `crate_graph.toml`에 이 행을 더하고, `ops-records`의 허용 의존에 `capture-quality`를 더한다.
- 엔진은 레지스트리 항목으로만 부른다. 항목마다 판, 이미지 digest, 가중치 해시, 라이선스 정보가 있고, 산출물 출처가 이것을 그대로 싣는다. 납품 전 검토는 패키지 출처만 읽으면 어떤 엔진과 가중치가 들어갔는지 알 수 있다.
- 남의 연구 코드(OpenMVS, GLUEMAP, Pi3X, CityGaussianV2, GOF, GeoGS, TopoGS)는 판을 고정한 컨테이너나 보조 프로세스로만 부른다. 우리 Rust crate에 링크하지 않는다. 크래시와 의존 충돌을 가두려는 것이다.

## 라이선스 메모 (정보, 납품 전 검토용)

- 라이선스는 관문이 아니다. 아래 표는 납품 전 검토를 위해 2026-12-09에 확인한 사실만 적는다. 굵게 쓴 줄은 원문을 직접 내려받아 대조했다.
- 레지스트리 항목(S2-18)과 패키지 출처(S2-15)에 같은 값이 `LicenseInfo`로 실린다.

| 대상 | 코드 라이선스 | 가중치·의존 | 출처와 인용 |
| --- | --- | --- | --- |
| **COLMAP 4.x**(4.2.1) | BSD-3 | CGAL을 넣어 빌드하면 GPL 조건이 붙는다 | github.com/colmap/colmap LICENSE "The COLMAP library is licensed under the new BSD license." |
| GLOMAP | BSD-3 | COLMAP 4의 global mapper로 옮겨졌고 저장소는 2026-03-09에 보관됨 | github.com/colmap/glomap README |
| GLUEMAP(colmap/gluemap) | BSD | 기본 백본 Pi3 가중치는 CC BY-NC 4.0. LightGlue, Doppelgangers++(MASt3R 계열), VGGSfM, SALAD는 미확인 | README "GLUEMAP is licensed under the new BSD license." |
| Pi3, Pi3X | BSD-3 | 가중치 CC BY-NC 4.0 | github.com/yyfz/Pi3 "Model Weights: CC BY-NC 4.0 (Strictly Non-Commercial)" |
| VGGT | VGGT License v1(자체) | `VGGT-1B` 가중치 CC BY-NC 4.0. `VGGT-1B-Commercial`은 신청제이고 군사 용도 제외 | huggingface.co/facebook/VGGT-1B-Commercial "licensed for commercial use, with the exception of military applications" |
| MapAnything | Apache-2.0 | `map-anything` 가중치 CC BY-NC 4.0, `map-anything-apache` 가중치 Apache-2.0 | huggingface.co/facebook/map-anything-apache |
| **3DGRUT** | Apache-2.0 | tiny-cuda-nn, optix-dev 하위 모듈. Python 의존 `plyfile`이 GPL-3.0 | github.com/nv-tlabs/3dgrut LICENSE "Apache License, Version 2.0" |
| **gsplat** | Apache-2.0 | GLM, googletest | github.com/nerfstudio-project/gsplat LICENSE |
| **OpenMVS** | AGPL-3.0 | 없음 | COPYRIGHT.md "Licensed under the AGPL license." |
| GOF | Gaussian-Splatting License(Inria) | Inria 래스터라이저 | LICENSE.md "THE USER CANNOT USE, EXPLOIT OR DISTRIBUTE THE SOFTWARE FOR COMMERCIAL PURPOSES" |
| CityGaussian, CityGaussianV2 | CC BY-NC-SA 4.0 | Inria `diff-gaussian-rasterization`, `simple-knn` | github.com/DekuLiuTesla/CityGaussian |
| TopoGS(WZ-CS/TopoGS) | MIT | 3DGS·CityGS-X 코드에 기댄다. 래스터라이저 라이선스 미확인 | README "follow the licenses and terms of the upstream projects" |
| Urban-GS(arXiv 2602.02089) | 공개 저장소를 찾지 못함 | 해당 없음 | 논문이 "will make the complete code ... publicly available" 라고만 적는다 |
| GeoGS(GeoGaussian) | Gaussian-Splatting License | Inria 계열 | github.com/yanyan-li/GeoGaussian |
| **Depth Anything 3** Small, Base, Metric-Large, Mono-Large | Apache-2.0 | 가중치 Apache-2.0 | DA3-BASE 카드 "License: apache-2.0" |
| **Depth Anything 3** Large, Giant, Nested | Apache-2.0 | 가중치 CC BY-NC 4.0 | DA3-LARGE 카드 "License: cc-by-nc-4.0" |
| NVIDIA NuRec | Apache-2.0(GitHub) | NGC 컨테이너는 NVIDIA 약관과 Omniverse 조건. Harmonizer 가중치는 NVIDIA Open Model License(본문 미확인) | github.com/NVIDIA/NuRec. 사용자가 법무 검토 없이 진행하기로 했다 |
| Isaac Sim | Apache-2.0(GitHub) | Omniverse Kit SDK와 자산은 NVIDIA 조건. 기존 결정대로 설치본에 넣지 않는다 | github.com/isaac-sim/IsaacSim |
| **OpenFlyScan** | Apache-2.0 | 품질 예측기 머리와 체크포인트는 Apache-2.0. 백본 Pi3X 가중치는 CC BY-NC 4.0 | LICENSE "Apache License", NOTICE "Official Pi3X backbone weights use CC BY-NC 4.0" |
| OpenFlyScan-UE | Apache-2.0 | Unreal Engine, AirSim 조건은 따로 | github.com/mistletoe235/OpenFlyScan-UE |
| NanoGS(UE 플러그인 / ECCV'26 논문 코드) | MIT / CC BY-NC 4.0 | 없음 | 각 저장소 LICENSE |
| Gazebo gz-sim | Apache-2.0 | 구성 요소는 따로 보지 않음 | gz-sim9 LICENSE |
| EuroSDR RPAS benchmark 데이터셋 | 해당 없음 | 데이터 CC BY 4.0. 상업 사용 가능, 출처 표기 | zenodo.org/records/10059050 "Creative Commons Attribution 4.0 International" |
| 피스타치오 과수원 연직·사선 UAV 데이터셋 | 해당 없음 | 데이터 CC BY 4.0. 상업 사용 가능, 출처 표기 | zenodo.org/record/7271542 "Creative Commons Attribution 4.0 International" |
| UseGeo 데이터셋 | 해당 없음 | 미러 저장소 기준 CC BY-NC-SA 4.0. 공식 쪽 문구는 미확인 | github.com/3DOM-FBK/UseGeo 미러 |
| Mill 19 데이터셋 | 코드 MIT | 데이터 라이선스 문구를 찾지 못함 | github.com/cmusatyalab/mega-nerf README |
| PyTorch Blackwell 지원 | 해당 없음 | 2.7.0이 CUDA 12.8 wheel로 처음 지원. Windows cu128 wheel의 sm_120 포함은 미확인 | pytorch.org 2.7 릴리스 글 |

- OpenFlyScan에서 가져오는 것. 다섯 방향 사선 띠 촬영, 국소 연직+4방향 격자나 짧은 평행 띠로 하는 재방문, 대상마다 새 사진 3장 이상과 스테레오 각 8~60°, 사진 수·경로·시간·고도로 묶인 탐욕적 띠 묶음 고르기, `safe_to_execute=false`로 내보내는 임무, 처음 트랙에 PnP로 새 사진을 붙이는 방식, 그리고 Pi3X 품질 예측기 자체(G6-21)다. 코드를 옮길 때는 Apache-2.0 NOTICE를 지킨다.

## 1. 기존 계획 대비 변경 사항

- 단위마다 지금(앞)과 바뀐 뒤(뒤)를 적는다. ID는 그대로 두고 범위만 바꾼다. 아직 아무 단위도 구현되지 않았으므로(`crates/world-api`가 `main`에 없다) 이관은 없다.

### GCS

| 단위 | 앞 | 뒤 |
| --- | --- | --- |
| G4-06 `world-api`와 월드 패키지 들여오기 | manifest에 판, 좌표계, 범위, 파일 목록과 sha256, DEM·정사영상·도로 층. 하나라도 틀리면 전부 거부 | `world-api`가 UWP 형식 판 1의 주인이 된다. 산출물 목록(`Artifact`)에 종류, 스키마 판, sha256, 크기, 저장 방식(포함·외부), 좌표 정보, 만든 단계와 엔진(라이선스 정보 포함), 의존 산출물을 싣는다. GCS는 프로필 `Gcs` 패키지를 들인다. 포함된 파일은 전부 해시를 확인하고 하나라도 틀리면 전부 거부한다(지금 규칙 유지). 외부 산출물은 해시만 기록한다. 모르는 종류는 무시한다. 지형 층은 EGM2008 정표고여야 한다(G4-05 계약). 재촬영 요청 형식(`reshoot.rs`)도 이 crate에 둔다(G4-34) |
| G4-08 월드 캡처 임무 | `AreaPass { nadir, oblique }` 하나와 구조물 고리. 재촬영은 Studio 정확도 보고서의 범위 GeoJSON을 받아 같은 면 패스로 보충 임무를 만든다 | `WorldCaptureIntent.profiles: Vec<CaptureProfile>`. G4-08은 `Nadir`, `FiveDirOblique` 두 프로필과 품질 보고, 촬영 명세를 만든다. 조합과 나머지 프로필은 G4-33. `POST .../world-capture/reshoot`(GeoJSON)는 지운다. 재촬영은 G4-34의 형식과 안전 검사로만 들어온다 |
| G4-23 구조물 고리와 벽면 패스 | `WorldCaptureIntent.structures` | `CaptureProfile::BuildingOrbit(StructureCapture)`로 옮긴다. 계산과 검사는 같다 |
| G4-19 지형 추종 | 측량·회랑·순찰·월드 캡처 경로가 같은 함수를 지난다 | 바뀌지 않는다. 월드 캡처에서는 `AltitudeMode::TerrainFollow`가 모든 프로필에 걸리는 조합 칸이 된다(G4-33) |
| G4-21, G4-22 안전 설정과 공역 | (PR #80) 공역 차단 풀기는 승인 번호와 감사 | 이 제안이 아니라 별도 docs PR로 고친다. 촬영 임무에 고정 고도 상한을 두지 않는다. 상한은 설정 값이고 기본값을 넘으면 승인 번호와 감사 기록이 필요하다. G4-33, G4-34, G6-19는 이 상한을 읽기만 한다 |
| G6-09 촬영 판정, 재점검 임무 | 옛 Python 촬영 판정과 재점검 임무 | 판정은 그대로. 월드 캡처 소티는 현장 분석기(G6-20)가 `capture-quality`(G6-19)로 분석하고, 그 결과의 재방문은 G4-34 경로를 지난다. G6-09의 재점검 임무는 측량용으로 남는다 |
| G6-11 소티 아카이브 | `sortie.json`, 채널, 미디어, 카메라 사양 사본 | `captures.jsonl`(사진마다 `CaptureRecord`, G6-18)과 보정 파일(`calibration/*.json`)을 더한다. 형식 판을 올린다 |
| G8 설치본 | GCS 설치본에 Python이 없다(결정 12) | 현장 분석용 COLMAP 4.x 실행 파일(CUDA 판, CPU 판)과 ONNX Runtime을 싣는다. Python은 여전히 없다. 계획 PR에서 G8 설치본 항목에 한 줄을 더한다 |
| G4-15, G4-29 화면 | 월드 캡처 패널 | UI 보류(2026-12-08)로 그대로 미룬다. 프로필 조합과 재촬영 승인 화면은 새 UI 디자인 때 더한다. 이 제안의 GCS 단위는 서버, API, 생성 클라이언트만 만든다 |

### Studio

| 단위 | 앞 | 뒤 |
| --- | --- | --- |
| S2-01 월드 저장소와 층 | `Layer { kind: Terrain, Obstacles, SurfaceClass, Roughness, VisualMesh, Ortho, Splat }`. 저장 수직 datum은 KNGeoid18 정표고 | 층 종류를 `ArtifactKind`(G4-06)로 맞춘다. `Dtm, Dsm, SensorMesh, CollisionMesh, Gaussian { engine }, Ortho, SurfaceClass, Roughness, Semantic, Obstacles`. 모든 층이 하나의 `WorldFrame`(지리 원점 + 지역 ENU, 단위 m, 축척 1)을 쓴다. 저장 기준은 WGS84 타원체고이고 층마다 수직 datum을 싣는다. KNGeoid18은 정확도 보고와 국내 검사점 비교에 쓴다. GCS로 가는 지형은 EGM2008로 바꾼다 |
| S2-04 Gazebo 월드 출력기 | `world::exporters::gazebo`가 월드 버전을 읽는다 | `world-export::gazebo`가 UWP만 읽는다. 충돌은 `CollisionMesh`, 보이는 것은 `SensorMesh`와 정사영상이다. 큰 월드는 타일 색인(S2-22)을 따른다. 의존이 S2-15로 바뀐다 |
| S2-05 작업 컨테이너와 재구성 이미지 | `containers/colmap`, `containers/gsplat`. 라이선스 목록에서 ODM(AGPL)과 OpenMVS를 뺀다 | `containers/3dgrut`, `containers/openmvs`를 더한다. 나머지 엔진 컨테이너는 각 엔진 단위가 더한다. 이미지마다 레지스트리 항목(S2-18)을 싣는다. 라이선스 목록은 정보로 남기고 빼는 규칙은 지운다. 모든 CUDA 이미지는 CUDA 12.8 이상, `sm_120`을 포함해 빌드한다. 같은 이미지가 Ubuntu 네이티브 Docker Engine과 WSL2 Ubuntu 안의 Docker Engine 양쪽에서 돈다. 둘 다 NVIDIA Container Toolkit을 쓴다. 설치 스크립트 하나가 두 환경을 맡는다 |
| S2-06 촬영 들여오기와 겹침 미리 보기 | 모자라면 보충 촬영 범위를 GCS 임무 파일(Ordered Mission Schema 0.2)로 낸다 | 임무 파일을 내지 않는다. 사진마다 `CaptureRecord`(G6-18)와 신뢰도를 읽는다. 보충 촬영은 현장 GCS(G6-20)가 먼저 내고, 사무실에서는 S2-31이 같은 `ReshootRequest`로 낸다 |
| S2-07 정합과 조밀 재구성 | COLMAP 정합과 조밀 재구성을 한 단위에서 | S2-07은 COLMAP 4.x 기본 SfM과 품질 문턱만 맡는다(2절에서 다시 씀). 조밀 재구성과 메시는 S2-20 기하 엔진으로 옮긴다 |
| S2-09 시각 층과 Splat 학습 | `simi-recon-texture`가 텍스처 아틀라스(이음새 보정 없음)와 진정사영상을 만든다. gsplat으로 학습해 Isaac Sim이 쓴다 | 텍스처 메시는 OpenMVS `TextureMesh`(이음새 보정 포함)가 만든다. 우리 아틀라스 단계는 만들지 않는다. `simi-recon-texture`에는 DSM 역투영 진정사영상만 남는다. gsplat은 기준선 엔진으로 남고 벤치마크에서 3DGRUT와 비교한다. Gaussian 층의 첫 엔진은 3DGRUT(S2-19)다 |
| S2-10 바탕 이어 붙이기와 저장 | `ReconPipeline`이 실패 단계부터 다시 돌고 단계 산출물을 내용 해시로 재사용한다 | 이어 붙이기와 파이프라인 조립만 남긴다. 재개, 캐시, 의존 추적은 S2-25, S2-26, S2-28이 만든다. 단계 목록은 처리 모드(S2-17)가 정한다 |
| S2-11 정확도 보고서 | 등급과 RMSE | 같다. 벤치마크 하네스(S2-33)의 기하 지표와 같은 함수를 쓴다. 검사점은 S2-33 분할 규칙에 따라 재구성에서 빠진다 |
| S2-15 WorldPackage 내보내기 | `world-api` 형식으로 지형, 장애물, 분류, 시각 층 참조, 시나리오, 보고서, 출처 | UWP 쓰기와 읽기로 다시 쓴다(2절). 프로필 `Full`, `Gcs`, `Engine(kind)`. 의존이 S2-01과 G4-06으로 당겨진다. W1 월드도 UWP로 나간다 |
| S2-16 S2 수용 시험 | 기준 현장 월드, 전선 충돌 | 같은 시험에 UWP 왕복(Gazebo 출력기가 UWP만으로 월드를 띄움)과 벤치마크 기록 하나를 더한다 |
| S1-15 자원 스케줄러 | GPU 메모리·사용률, 실시간 우선 | 그대로 둔다. 재구성 쪽 VRAM 예산과 타일 동시 수는 S2-29가 이 스케줄러 위에 더한다. 예산은 고정 값이 아니라 작업 시작 때 감지한 VRAM에서 정한다 |
| S6-04 Isaac Sim 월드 출력기 W3 | NuRec 흐름(COLMAP → 3DGUT → USD). 3DGUT 라이선스 미확인이면 gsplat 결과를 USD로 바꾼다 | `world-export::isaac`가 UWP만 읽는다. 3DGRUT의 USD 산출물을 싣고 충돌은 `CollisionMesh`를 USD로 낸다. NuRec 컨테이너는 선택 경로로 쓸 수 있다(사용자가 법무 검토 없이 진행). 기본 경로는 우리 출력기다. Isaac Sim 자체는 기존 결정대로 설치본에 넣지 않는다. gsplat → USD 길은 3DGRUT 산출물이 품질 문턱을 넘지 못할 때의 대체로 남긴다 |
| S6-06 엔진 동등성 | 표준 비행 점검, lockstep, RTF, GSD | 같다. 카메라 충실도 비교는 S6-09가 더한다 |
| S7-05 벤치마크 세트 | 비행 벤치마크 | 그대로. 재구성 벤치마크는 S2-33으로 따로 두고 결과 형식(`ValidationRecord`)만 같이 쓴다 |
| 계획에서 정한 것 6 | OpenMVS는 라이선스를 확인하지 못해 쓰지 않는다. 텍스처는 우리 단계가 만들고 이음새 보정이 없다 | OpenMVS가 조밀 재구성, 메시 다듬기, 텍스처의 첫 엔진이다. 이음새 보정 없는 품질 한계 문장을 지운다 |
| `sim-to-real.md` 엔진 출력 | Gazebo는 Gaussian Splatting을 그리지 못하므로 W2까지. OpenMVS 미확인 | Gazebo는 W2까지. R&D 트랙(S2-35)이 합격하면 Gazebo W3를 다시 정한다. OpenMVS 문장은 위와 같이 바꾼다 |

## 2. 신규 개발 단위

- ID는 기존 번호를 잇는다. GCS는 G4-33~G4-35, G6-18~G6-21. Studio는 S2-17~S2-36, S6-08~S6-09다.
- 기존 ID를 다시 쓴 단위(S2-07, S2-15)도 새 단위와 같은 칸으로 적는다.
- 모든 단위는 계획 문서 형식(기능, 의존, 만든다, 검증, 끝)으로 옮길 수 있게 칸을 둔다. 기능 ID는 앞의 기술 결정대로 새 기능 행이다.
- "라이선스" 칸은 정보다. 단위의 합격과 무관하다.

### 핵심 데이터 모양

```rust
// world-api (G4-06이 형식의 주인). UWP 판 1
struct WorldPackageManifest {
    format: "simi-world", version: 1,
    world: WorldRef { world_id, version },
    profile: PackageProfile,              // Full | Gcs | Engine(EngineKind)
    frame: WorldFrame { origin: GeoOrigin { lat, lon, h_ellipsoid_m }, axes: Enu, unit: Metre },
    extent: Polygon,
    artifacts: Vec<Artifact>,
    licenses: Vec<LicenseInfo>,           // 실린 엔진·가중치·데이터의 라이선스 정보. 납품 전 검토용, 거부 규칙 없음
}
struct Artifact {
    id: ArtifactId, kind: ArtifactKind, schema: u32,
    sha256: ContentHash, size: u64,
    storage: Storage,                     // Embedded { path } | External
    crs: LayerCrs { horizontal: Crs, vertical: VerticalDatum, to_frame: Option<Sim3> },
    produced_by: Option<StepRun>,         // { step, engine: EngineRef { id, version, image_digest, license: LicenseInfo }, params_sha256, mode }
    depends_on: Vec<ArtifactId>,
    tiles: Option<ArtifactId>,            // TileIndex
}
struct LicenseInfo { code: String, weights: Option<String>, source_url: String, checked_at: Date, note: Option<String> }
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
// world-api/src/reshoot.rs (G4-34). 현장 GCS(G6-20)나 Studio(S2-31)가 만들고 GCS G4-34가 읽는다
struct ReshootRequest {
    id: ReshootRequestId, world: Option<WorldRef>, capture: CaptureSetId, round: u16,
    created_at: Stamp,
    source: RequestSource,                // GcsField { gcs, sorties } | Studio { studio } | InFlight { sysid }
    analysis: Vec<AnalysisStage>,         // 실제로 돈 단계. capture-quality 참고
    budget: ReshootBudget { max_images: u32, max_path_m: f64, max_time_s: f64, alt_agl_m: (f64, f64) },
    // alt_agl_m은 요청 값일 뿐이다. 상한은 GCS 안전 설정(G4-21, G4-22)이 정한다
    targets: Vec<ReshootTarget>,
    // 실행 가능 표시 칸이 없다. 요청은 언제나 제안이다
}
struct ReshootTarget {
    id: TargetId, region: Polygon, centroid: GeoPoint3, // 타원체고
    reason: ReshootReason, confidence: f32,             // 0..=1
    min_new_views: u8,                                  // 기본 3
    stereo_angle_deg: (f64, f64),                       // 기본 (8, 60)
    views: Vec<ViewRequest { position: GeoPoint3, look: Look, gsd_m_per_px: f64 }>,
    strips: Vec<StripRequest { start: GeoPoint3, end: GeoPoint3, gimbal_pitch_deg: f64, spacing_m: f64 }>,
}
enum Look { Direction { yaw_deg: f64, pitch_deg: f64 }, At(GeoPoint3) }
enum ReshootReason { Gap, FewViews { have: u8 }, NarrowBaseline, HighReprojection, LowGsd, Blur,
                     Occlusion, Facade, ThinStructure, PoseUncertain, LowTexture, PredictedLowQuality, Manual }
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
// capture-quality (G6-19). GCS 현장 분석과 Studio 분석이 같이 쓴다. 순수 계산
enum AnalysisStage {
    Geometry,                                                     // 촬영 기록의 자세만으로 발자국 투영. 어느 기계에서나 몇십 초
    PreviewSfm { image_long_edge_px: u32, device: Device },       // 희소 SfM 결과까지 쓴다. Device = Cpu | Cuda
    Predictor { model: PredictorId, image_long_edge_px: u32 },    // Pi3X 예측기(G6-21). GPU 기계에서만
}
struct CaptureTargets { gsd_m_per_px: f64, min_new_views: u8, stereo_angle_deg: (f64, f64), overlap: (f64, f64) }
trait GroundModel { fn height_ellipsoid_m(&self, p: GeoPoint2) -> Option<f64>; }   // GCS는 G4-05 지형, Studio는 DTM
trait QualityPredictor { fn predict(&self, images: &[ImageRef], records: &[CaptureRecord]) -> Result<Vec<CellPrediction>, PredictorError>; }
struct SparseModel { cameras, images: Vec<RegisteredImage { name, pose, prior_residual_m }>, points: Vec<SparsePoint { xyz, track_len, reproj_px }> }
                                          // COLMAP 4.x 희소 모델 읽기(`sparse/0/*.bin`)도 이 crate에 둔다
struct QualityMap {
    stages: Vec<AnalysisStage>, cell_m: f64,
    cells: Vec<CellQuality { views, angle_spread_deg, stereo_pairs_in_window, gsd, reproj_px: Option<f32>,
                             track_count: Option<u32>, depth_uncertainty: Option<f32>, predicted: Option<f32>,
                             score, reasons: Vec<ReshootReason> }>,
}
fn assess(records: &[CaptureRecord], sparse: Option<&SparseModel>, predicted: Option<&[CellPrediction]>,
          ground: &dyn GroundModel, targets: &CaptureTargets) -> QualityMap;
fn plan_reshoot(map: &QualityMap, ground: &dyn GroundModel, budget: &ReshootBudget, round: u16) -> ReshootRequest;  // 탐욕적 띠 묶음 고르기
```

```rust
// world (S2-17, S2-18)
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

### 엔진 고르기 (실력 기준)

- 라이선스를 빼고 품질, 성능, 맞음새로 다시 골랐다. "기본"은 처음 사슬에 놓는 엔진이고, "후보"는 S2-33 벤치마크 기록이 기본보다 낫다고 보이면 사슬에 들어간다. 판정은 같은 보류 평가로 한다.

| 단계 | 기본 | 대체·후보 | 까닭 |
| --- | --- | --- | --- |
| SfM | COLMAP 4.x global mapper | COLMAP incremental(대체), GLUEMAP+Pi3(문턱 실패 때 대체, S2-34). VGGT-1B, MapAnything은 GLUEMAP 백본 후보 | 사용자 결정대로 COLMAP 4.x가 기본이다. 위치 사전 값이 있는 항공 연직·사선 촬영은 COLMAP이 안정적이다(추정). GLUEMAP은 반복 무늬, 사선 벽면처럼 특징 매칭이 무너지는 경우에 강하다고 저자가 보고한다. 기본 백본 Pi3가 GLUEMAP의 기준 설정이라 그대로 쓴다 |
| 조밀·메시 | OpenMVS(`DensifyPointCloud`, `ReconstructMesh`, `RefineMesh`) | COLMAP PatchMatch+Poisson·Delaunay(기준선) | OpenMVS는 메시 다듬기(refine)가 있어 벽면과 모서리가 COLMAP Poisson보다 날카롭다(추정, 벤치마크로 확인). 텍스처까지 한 도구 줄기로 이어진다 |
| 텍스처 | OpenMVS `TextureMesh` | 없음 | 이음새 보정과 시점 고르기가 들어 있다. 우리 아틀라스 단계를 새로 만들 까닭이 없다 |
| 표면 기하(Gaussian 기반) | 없음(후보만) | CityGaussianV2(큰 범위), GOF, GeoGS, TopoGS, Urban-GS(코드 공개 뒤) | Gaussian 표면은 얇은 구조와 반사면에서 MVS보다 나을 수 있다. CityGaussianV2는 도시 규모를 겨냥해 우리 1 km² 작업에 가장 맞다. 모두 타일과 VRAM에서 검증되지 않았으므로 후보로 시작한다(S2-36) |
| Gaussian 겉모습 | 3DGRUT(3DGUT 경로) | gsplat(기준선·대체) | 사용자 결정. 3DGRUT는 왜곡 카메라 모델과 USD 내보내기 길이 있어 Isaac 출력과 맞는다. 바꿀 근거가 없다 |
| 깊이 사전 값 | DA3-Large(8 GB 기계), DA3-Giant(High Fidelity) | DA3 Metric-Large(축척이 필요할 때) | 큰 모델이 질감 없는 면에서 더 정확하다고 저자가 보고한다. Giant는 VRAM이 커서 High Fidelity에만 둔다(추정) |
| 품질 예측 | 기하·덮기(G6-19), 희소 SfM 지표 | OpenFlyScan Pi3X(둘째 단계, G6-21) | 아래 G6-21 |

### GCS 단위

#### G4-33 월드 캡처 프로필 조합

- **목적.** 연직, 교차 격자, 다섯 방향 사선, 건물 고리, 지형 추종, 품질 유도 재방문을 한 현장 계획에서 조합한다.
- **입력.** 현장 다각형, 프로필 목록, 카메라, 트리거, 노출, 촬영 목표(GSD, 겹침, 최소 시점 수), 지형(G4-05), 건물(G4-23), 안전 설정의 고도 상한(G4-22).
- **출력.** `CapturePlan { segments: Vec<Segment { profile, items }>, sorties: Vec<SortieSplit>, quality: CaptureQuality }`. 업로드 기록에 실리는 `CaptureManifest`에 프로필 표지가 붙는다.
- **의존.** G4-08, G4-19, G4-23.
- **구현 범위.**
  - `ops-mission/src/survey/profiles.rs`. `enum CaptureProfile { Nadir(GridSpec), CrossGrid(GridSpec), FiveDirOblique { grid, pitch_deg, headings: [f64; 4] }, BuildingOrbit(StructureCapture), QualityGuidedRevisit { request: ReshootRequestId } }`. `AltitudeMode { Fixed, TerrainFollow(FollowConfig) }`는 모든 프로필에 걸리는 조합 칸이다.
  - `compose(&[CaptureProfile], AltitudeMode) -> CapturePlan`. 순서는 연직 → 교차 → 사선 → 고리 → 재방문이다. 같은 자리(거리 허용 1 m, 짐벌 각 허용 5°)의 촬영점은 하나로 합친다. 배터리 어림(G4-22 `BatteryReserve`)을 넘으면 소티를 나눈다.
  - 고도에 고정 상한을 두지 않는다. 프로필은 GSD 목표에서 고도를 계산하고, 안전 설정의 현재 상한을 넘으면 계획 문제 `AboveConfiguredCeiling`을 낸다. 승인 번호가 있으면 업로드 검사가 그 값을 받는다.
  - 품질 보고는 프로필 합집합으로 센다. 면마다 어느 프로필이 시점을 보탰는지 적는다.
  - `QualityGuidedRevisit`는 G4-34가 승인한 요청만 받는다.
- **라이선스.** 우리 코드. OpenFlyScan(Apache-2.0)의 다섯 방향 띠 개념을 참고한다.
- **검증.** 계산. `compose_dedups_shared_points`, `cross_grid_headings_orthogonal`, `five_dir_has_four_obliques_and_nadir`, `terrain_follow_applies_to_every_profile`, `sortie_split_respects_battery`, `quality_counts_union_of_profiles`, `no_fixed_altitude_cap_in_profiles`(설정 상한을 400 m로 올리면 300 m 촬영 계획이 문제 없이 나온다).
- **완료 조건.** 연직+사선+고리 조합이 한 계획으로 나오고, 품질 보고가 프로필별 기여를 보이며, 지형 추종이 모든 프로필에 걸린다.

#### G4-34 재촬영 요청 계약, GCS 안전 검증, 운용자 승인

- **목적.** 현장 분석기나 Studio가 낸 재촬영 요청을 GCS가 안전 검사를 거쳐 임무로 바꾸고, 운용자가 승인해야만 보관함에 들어가게 한다.
- **입력.** `ReshootRequest`. 주 경로는 같은 GCS 안의 현장 분석기(G6-20)다. 보조 경로는 파일 들여오기와 짝지은 Studio다. 현장의 지형, 공역, 펜스, 건물, 안전 설정.
- **출력.** `ReshootPlan { mission: MissionPlan, kept: Vec<TargetId>, dropped: Vec<(TargetId, DropReason)>, issues: Vec<PlanIssue> }`. 승인 기록 `ReshootApproval { request, operator, at, accepted: Vec<TargetId>, altitude_approval: Option<ApprovalNo>, note }`.
- **의존.** G4-06, G4-21, G4-22, G4-23, G4-33, G5-19.
- **구현 범위.**
  - `world-api/src/reshoot.rs`. 위의 형식과 `parse`(크기 상한, 좌표 범위, 값 범위 검사). Studio와 같은 형식 시험 파일 `world-api/tests/fixtures/reshoot-minimal.json`.
  - `ops-mission/src/reshoot.rs`. 대상마다 시점은 경유점과 짐벌·yaw로, 띠는 짧은 평행 측선으로 바꾼다. 영역만 있는 대상은 국소 연직+4방향 격자를 만든다. 그다음 업로드와 같은 검사(G4-19 지형 추종, G4-21 공역, G2-16 펜스, G4-23 구조물 여유, G4-22 안전 설정, 항목 상한)를 지난다. 검사를 지나지 못한 대상은 이유와 함께 뺀다(`TerrainUnknown`, `Airspace`, `Fence`, `Clearance`, `OverBudget`, `AltitudeOutOfRange`). 대상 하나를 빼느라 다른 대상의 검사를 건너뛰지 않는다.
  - 고도. 고정 상한은 없다. 안전 설정의 기본 상한을 넘는 대상은 빼지 않고 `NeedsAltitudeApproval`로 표시한다. 운용자가 승인할 때 승인 번호를 넣어야 그 대상이 남고, 번호는 공역 차단 풀기와 같이 감사 기록에 남는다. `AltitudeOutOfRange`는 설정된 최저·최고 범위 밖일 때만 쓴다.
  - 들어오는 길은 셋이고 모두 같은 `intake(request) -> ReshootPlan` 함수를 지난다. 현장 분석기는 조립 코드가 프로세스 안에서 부른다. 파일과 Studio는 아래 API로 들어온다.
  - 표 `reshoot_requests(id, world, round, received_at, source, body_json, status)`. 상태는 `Received → Planned → Approved | Rejected`이다. 승인은 운용자 권한, 감사 기록. 승인된 임무는 보관함에 출처 `Reshoot { request }`로 들어간다. 업로드는 승인 기록이 있는 임무만 받는다. 자동 업로드 경로는 없다.
  - `POST /api/ops/v1/reshoot-requests`(파일), 8443 짝짓기 리스너 `POST /api/studio-link/v1/reshoot-requests`(Studio), `GET /reshoot-requests/{id}/plan`, `POST /reshoot-requests/{id}/approve`, `POST /reshoot-requests/{id}/reject`.
- **라이선스.** 우리 코드.
- **검증.** 안전·계약(독립 검토 에이전트 하나). `reshoot_never_uploads_without_approval`, `target_in_prohibited_airspace_dropped_with_reason`, `terrain_unknown_target_dropped_never_zero`, `every_kept_target_passes_upload_checks`, `region_only_target_gets_local_grid`, `approval_audited_with_sysid`, `request_fixture_parses_same_as_studio`, `above_default_ceiling_needs_approval_number`, `field_and_studio_requests_share_intake`.
- **완료 조건.** 관제권에 걸린 대상 하나가 섞인 요청에서 그 대상만 빠지고, 기본 상한을 넘는 대상은 승인 번호가 있어야만 남으며, 승인 전에는 어떤 업로드도 받지 않는다.

#### G4-35 비행 중 품질 분석과 같은 비행 안 재방문 (후순위)

- **목적.** 촬영 중에 빈 곳을 찾아 같은 비행 안에서 재방문을 제안한다.
- **입력.** 동반 컴퓨터의 촬영 스트림(G5 채널), `CaptureRecord` 실시간 판, 계획의 품질 모델.
- **출력.** 비행 중 `ReshootRequest`(출처 `InFlight`). 운용자 승인 뒤 임무 뒷부분에 덧붙이는 업로드.
- **의존.** G4-34, G6-18, G6-19, G6-20, G2-10. 드론 쪽 촬영 기록 스트림(부록 C 후보).
- **구현 범위.** `capture-quality`(G6-19)의 `Geometry` 단계를 실시간으로 돌린다. 비행 중 임무 바꾸기는 G2-10의 비행 중 업로드 거부 규칙을 바꾸는 안전 결정이 먼저 필요하다. 그 결정 없이는 착륙 뒤 재방문만 한다.
- **라이선스.** 우리 코드.
- **검증.** 안전·계약. `inflight_proposal_requires_operator_approval`, `inflight_append_refused_without_safety_decision`.
- **완료 조건.** SITL에서 일부러 끊은 트리거 구간이 비행 중 제안으로 나오고, 승인하면 덧붙인 경유점을 관찰자가 본다.

#### G6-18 사진별 촬영 기록, 보정, 시각 동기, 신뢰도

- **목적.** 사진마다 위치, 자세, 시각, 보정, 노출과 각 값의 신뢰도를 남겨 현장 분석기와 Studio가 그대로 쓴다.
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

#### G6-19 `capture-quality` 공용 crate. 품질 지도와 재촬영 계획

- **목적.** 착륙 뒤 품질 분석과 재촬영 고르기를 한 구현으로 만들어 GCS 현장 분석과 Studio 사무실 분석이 같이 쓰게 한다.
- **입력.** `CaptureRecord`(G6-18), 있으면 COLMAP 4.x 희소 모델과 예측기 점수, `GroundModel`, `CaptureTargets`, `ReshootBudget`, 이전 회차.
- **출력.** `QualityMap`, `ReshootRequest`(G4-34 형식).
- **의존.** G6-18, G4-34(요청 형식), G4-33(촬영 목표 모양).
- **구현 범위.**
  - 새 crate `crates/capture-quality`. 의존은 `world-api`, `record-api`, `simi-geo`만 둔다. `crate_graph.toml` 행과 Studio 태그 목록에 더한다.
  - `assess`. `Geometry` 단계는 실제 촬영 위치와 자세로 발자국을 지형에 투영해 셀마다 시점 수, 시점 각 분포, 스테레오 각 8~60° 쌍 수, 입사각, GSD를 센다. 신뢰도 낮은 사진은 세지 않는다. `PreviewSfm` 단계는 희소 점의 재투영 오차, 트랙 수, 기선/깊이 비로 어림한 삼각측량 불확실도, 정합되지 못한 사진을 더한다. `Predictor` 점수가 있으면 셀 점수에 섞는다. 가중치는 데이터 파일(`weights@1.toml`)이다.
  - `plan_reshoot`. 대상마다 국소 연직+4방향 격자나 짧은 평행 띠 후보를 만들고 새 시점 3장 이상과 스테레오 각 8~60°를 만족하는 후보만 남긴다. 예산(사진 수, 경로, 시간, 고도 범위) 안에서 점수 이득/비용으로 탐욕적 띠 묶음 고르기를 한다. 고도 상한 판정은 G4-34가 한다.
  - `trait QualityPredictor`만 이 crate에 둔다. 구현은 G6-21의 보조 프로세스다.
  - COLMAP 희소 모델(`cameras.bin`, `images.bin`, `points3D.bin`) 읽기와 형식 시험 파일.
  - Preview 매개변수 표(`preview@1.toml`. 긴 변 px, 이웃 매칭 수, 시간 예산)도 이 crate에 두고 Studio 처리 모드(S2-17)의 Preview가 같은 표를 가리킨다.
- **라이선스.** 우리 코드. 고르기 방식은 OpenFlyScan(Apache-2.0)을 참고하고, 코드를 옮기면 NOTICE를 단다.
- **검증.** 계산. `geometry_stage_finds_missing_trigger_strip`, `low_confidence_images_not_counted`, `stereo_angle_window_applied`, `sfm_stage_flags_unregistered_images`, `predictor_scores_blend_into_cells`, `selection_respects_every_budget`, `targets_get_three_views_in_angle_window`, `colmap_sparse_fixture_reads`, `same_input_same_request`(GCS와 Studio가 같은 입력에 같은 요청을 낸다). `graph`가 `capture-quality`의 의존 셋 밖 화살표를 막는다.
- **완료 조건.** 띠 하나를 뺀 합성 소티에서 `Geometry`와 `PreviewSfm` 단계가 모두 그 자리를 상위 대상으로 내고, 예산을 지킨 `ReshootRequest`가 나온다.

#### G6-20 현장 GCS 착륙 뒤 분석 실행기

- **목적.** 착륙 직후 같은 GCS 기계가 소티를 받아 분석하고 재촬영 요청을 만들어, 배터리를 바꾸는 동안 운용자가 재촬영 임무를 승인할 수 있게 한다.
- **입력.** 자동 받기(G6-03)가 끝난 소티의 사진과 `CaptureRecord`, 업로드 기록의 `CaptureManifest`(촬영 목표), G4-05 지형, 기계 자원(CPU 코어, RAM, GPU와 VRAM).
- **출력.** 소티(또는 같은 현장의 여러 소티)의 `QualityMap`, `ReshootRequest`(출처 `GcsField`). 요청은 프로세스 안에서 G4-34 `intake`로 들어가 승인 대기에 선다. 분석 기록(단계, 걸린 시간, 최대 RAM·VRAM, 줄인 해상도)은 소티 색인에 남는다.
- **의존.** G6-03, G6-19, G4-34, G4-05.
- **구현 범위.**
  - `ops-records/src/field_analysis.rs`. 작업 상태는 `Queued → Geometry → PreviewSfm → Predictor → Planned`이고, 단계를 건너뛰면 `Planned { stages }`에 실제로 돈 단계만 적는다. `Geometry` 결과는 늘 먼저 나온다. 결과 없이 멈추지 않는다.
  - Preview 정합. 판 고정한 COLMAP 4.x 실행 파일을 자식 프로세스로 부른다(특징 추출, 촬영 위치로 이웃을 좁힌 spatial 매칭, global mapper). 설치본은 CUDA 판과 CPU 판을 둘 다 싣고, 시작 때 GPU를 감지해 고른다.
  - GPU 없는 노트북. CPU 판 COLMAP, 사진 긴 변 1000 px, 매칭 이웃 수를 줄인다. GPU가 있으면 긴 변 1600 px. 시간 예산 기본값은 소티당 10분(배터리 교체 시간에 맞춘 제안 값, 설정 가능)이다. 처음 20장으로 처리율을 재서 예산을 넘을 것 같으면 `Geometry` 단계가 짚은 셀과 그 이웃의 사진만 정합한다. 그래도 넘으면 `Geometry`만으로 계획하고 그 사실을 기록과 API 응답에 적는다.
  - 자원 보호. 자동 실행은 `ArmedGuard(BackgroundDefer)`가 막는 동안 미룬다(지금 규칙). 다른 기체가 날고 있을 때 운용자가 직접 시작하면 낮은 우선순위, 코어 절반, GPU 미사용으로 돌고 그 결정이 감사 기록에 남는다. `GuardSite::FieldAnalysis`를 더한다.
  - 현장 PC(사용자 답, 2026-12-09). 현장 팀의 기준 기계는 RTX 4060 노트북 GPU 8 GB, RAM 32 GB 노트북이다. 이 기계가 기본 사양이고 예측기(G6-21)가 켜진 채로 돈다. Pi3 계열은 약 1B 파라미터라 fp16 가중치가 약 2 GB로, 8 GB 안에 사진 묶음을 나눠 넣어 돈다(추정, G6-21 첫 PR에서 잰다). 시간 예산 10분은 이 기계에서 잰다. GPU 없는 기계는 예외 경로로 남긴다(CPU 판 COLMAP, 예측기 건너뜀). 설치 문서와 시스템 점검(`CheckCode`)에 이 표를 싣는다.
  - `POST /api/ops/v1/sorties/{key}/field-analysis`(다시 돌리기, 여러 소티 묶음), `GET .../field-analysis`(상태와 `QualityMap`), 스트림 `Records(FieldAnalysisProgress)`. 조립 코드가 `ops-records`의 `ReshootSink` 포트를 `ops-mission`의 `intake`로 구현한다. `ops-records`는 `ops-mission`에 기대지 않는다.
- **라이선스.** 우리 코드. COLMAP 실행 파일은 BSD-3(정보).
- **검증.** 계산과 안전·계약. `cpu_only_analysis_completes_within_budget`(GPU 없는 CI 기계, 120장 축소 소티), `falls_back_to_geometry_when_over_budget`, `geometry_result_available_before_sfm`, `auto_run_deferred_while_armed`, `manual_run_while_armed_is_throttled_and_audited`, `field_request_waits_for_operator_approval`. SITL e2e `field_reshoot_same_visit`(착륙 → 분석 → 요청 → 승인 → 업로드 → 두 번째 소티).
- **완료 조건.** 트리거 띠 하나를 끊은 SITL 소티가 착륙한 뒤, GPU 없는 기계에서 시간 예산 안에 그 띠가 재촬영 요청으로 나오고, G4-34 검사를 지나 승인 대기에 서며, 승인하면 같은 세션에서 업로드된다.

#### G6-21 OpenFlyScan Pi3X 품질 예측기 (둘째 단계)

- **목적.** 덮기는 충분해 보여도 재구성이 나빠질 자리를 OpenFlyScan 예측기로 짚어, 현장 분석과 사무실 분석의 재촬영 대상을 더 정확하게 만든다.
- **기본인가 둘째 단계인가.** 둘째 단계로 둔다. 기하 단계는 어느 기계에서나 몇십 초에 끝나고, 트리거 누락이나 겹침 부족 같은 가장 흔한 실패를 잡는다. Pi3X는 VGGT급 큰 변환기 백본이라(추정) GPU 없는 노트북에서 소티 하나를 10분 예산 안에 돌리기 어렵다(추정). 그래서 GPU 기계에서는 기하 단계 뒤에 예측기를 켜고, 없으면 건너뛴다. 정확도 이득은 G6-21 벤치마크(`predictor_gain_on_heldout_rounds`)로 재고, 이득이 없으면 설정에서 끈다.
- **입력.** 사진(Preview 해상도), `CaptureRecord`, `QualityMap`의 기하 단계 결과(예측할 셀을 좁힌다).
- **출력.** 셀마다 예측 점수(`CellPrediction`). `assess`가 셀 점수에 섞고, 요청의 `analysis`에 `Predictor` 단계가 적힌다.
- **의존.** G6-19, G6-20.
- **구현 범위.**
  - 보조 실행 파일 `apps/simi-predictor`(Rust, ONNX Runtime). OpenFlyScan 예측기와 Pi3X 백본을 ONNX로 내보낸 모델을 읽어 돈다. GCS 설치본에 Python이 없어야 한다는 결정(결정 12)을 지키고, 크래시를 서버 밖에 가둔다. 결정 12의 "모델을 실행하지 않는다"는 기체에 올리는 AI 모델 이야기이고 이 예측기는 GCS 자체 분석 도구다.
  - ONNX 내보내기는 이 단위의 첫 PR이다(위험을 앞에 둔다). Pi3X 연산이 ONNX로 내보내지지 않으면 같은 보조 프로세스 자리에 판 고정한 Python 런타임을 동봉하는 길로 바꾸고 판단 기록을 남긴다.
  - GPU 감지. VRAM이 모자라면 해상도를 줄이고, 그래도 안 되면 단계를 건너뛰고 기록한다. CPU에서는 돌리지 않는다.
  - Studio는 같은 ONNX 모델과 같은 보조 실행 파일을 컨테이너에서 쓴다(S2-31).
- **라이선스.** OpenFlyScan 코드 Apache-2.0, Pi3X 가중치 CC BY-NC 4.0(정보, 납품 전 검토).
- **검증.** 계산과 시뮬 PC. `onnx_export_matches_pytorch_scores`(같은 입력에서 점수 차가 허용 안), `predictor_skipped_without_gpu`, `predictor_reduces_resolution_on_low_vram`, `predictor_gain_on_heldout_rounds`(띠를 뺀 공개 데이터셋에서 기하만 쓴 요청과 비교한 이득을 기록. 합격 기준이 아니라 측정).
- **완료 조건.** GPU 노트북에서 같은 소티의 요청에 `Predictor` 단계가 실리고 시간 예산 안에 끝나며, GPU 없는 기계에서는 기하 단계만으로 같은 형식의 요청이 나온다.

### Studio 단위

#### S2-07 COLMAP 4.x 기본 SfM과 품질 문턱 (다시 씀)

- **목적.** COLMAP 4.x를 기본 SfM으로 판 고정해 쓰고, 다음 단계로 넘겨도 되는지 숫자로 판정한다.
- **입력.** 들여온 촬영(S2-06), `CaptureRecord`의 위치 사전 값과 신뢰도, 보정, 지상 기준점(있으면), 처리 모드.
- **출력.** `SfmModel` 산출물(카메라, 사진 자세, 희소 점), 품질 지표 `SfmQuality { registered_ratio, reproj_px_median, track_len_median, prior_residual_m: (h, v), components }`, 문턱 판정.
- **의존.** S2-06, S2-17, S2-18.
- **구현 범위.** `world::recon::sfm`. 특징 추출, 매칭(사진 위치로 이웃 후보를 좁힌다), 정합은 COLMAP 4 global mapper가 기본이고 incremental mapper를 레지스트리 대체로 둔다. 위치 사전 값의 가중치는 `CaptureRecord.position.sigma`다. 결과 자세와 RTK 위치 잔차를 저장한다. 문턱을 못 넘으면 레지스트리 대체 사슬(S2-18, GLUEMAP은 S2-34)로 간다. COLMAP은 CGAL을 넣어 빌드한다(Delaunay mesher를 S2-20 기준선으로 쓰려고).
- **라이선스.** COLMAP BSD-3, CGAL GPL(정보).
- **검증.** 계산. `parity/recon/survey_archive_01`과 `public_eurosdr_rpas`에서 `registered_ratio ≥ 0.95`, RTK 촬영이면 카메라 위치 잔차 중앙값 0.1 m 이하(지금 문턱 유지). `sfm_gate_fails_on_low_registration`(사진 절반을 지운 합성 입력), `prior_weight_follows_sigma`.
- **완료 조건.** 측량 아카이브와 공개 데이터셋이 COLMAP 4.x로 정합되고 품질 지표가 산출물에 붙는다.

#### S2-15 Universal World Package 쓰기와 읽기 (다시 씀)

- **목적.** 재구성 한 번의 모든 산출물을 판, 해시, 의존과 함께 한 패키지로 내고, 모든 출력기와 GCS가 이것만 읽게 한다.
- **입력.** 월드 버전의 산출물 그래프(S2-28), 처리 모드, 엔진 결정, 프로필.
- **출력.** UWP 파일(`.simiworld`, manifest + `blobs/sha256/`). `UwpReader`.
- **의존.** S2-01, G4-06. 재구성 층은 각 층 단위가 합쳐지면 따라 실린다.
- **구현 범위.**
  - 사용자가 꼽은 항목을 모두 산출물로 싣는다. 원본 촬영 목록과 촬영 기록, 카메라 보정, SfM 모델, 정렬 변환, DTM, DSM, 정사영상, 센서 메시, 충돌 메시, Gaussian 층(3DGRUT, gsplat), 지표 분류, 거칠기, 의미 층, 장애물과 편집, 건물·도로, 타일 색인, 정확도 보고서, 충실도·벤치마크 보고서, 시나리오(불투명), 출처. 각 산출물은 종류, 스키마 판, sha256, 크기, 만든 단계·엔진·매개변수 해시, 의존 산출물을 갖는다.
  - 프로필. `Full`은 전부, `Gcs`는 EGM2008 지형·장애물·건물·도로·정사영상만 포함하고 나머지를 외부 항목으로 적는다. `Engine(kind)`는 출력기가 선언한 필요 층만 포함한다.
  - 라이선스 정보. 의존 사슬의 모든 엔진과 가중치의 `LicenseInfo`를 manifest `licenses`에 모은다. 거부 규칙은 없다. 납품 전 검토가 이 목록을 읽는다.
  - 연산 `POST /api/world/v1/packages`(`{ world_version, profile }`), `GET /packages/{hash}/file`, `POST /packages/import`.
- **라이선스.** 우리 코드.
- **검증.** 계약. `package::tests::id_is_manifest_hash`, `gcs_profile_terrain_is_egm2008`, `licenses_list_covers_every_engine_in_chain`, `external_artifact_listed_with_hash`, `reader_rejects_bad_blob_hash`. `parity/e2e/world_package_to_gcs.rs`(GCS가 들이고 지형 조회가 패키지 값을 준다).
- **완료 조건.** W1 월드와 재구성 월드가 같은 형식으로 나가고, GCS가 `Gcs` 프로필을 들인다.

#### S2-17 처리 모드

- **목적.** Preview, Standard, High Fidelity, Benchmark 네 모드가 단계, 해상도, 반복 수, 필요한 층, 품질 문턱, 시간 예산을 정한다.
- **입력.** 모드 이름, 촬영 크기, 기계 프로필(감지한 VRAM, RAM).
- **출력.** `ModeProfile { image_scale, steps, params_per_stage, layers_required, gates, time_budget }`.
- **의존.** S2-05.
- **구현 범위.** `world::recon::mode`. 모드 표는 데이터 파일(`modes@1.toml`)이다.
  - Preview. `capture-quality`의 `preview@1.toml`을 그대로 가리킨다. SfM과 희소 덮기, 희소 DTM. Gaussian 없음. 사무실 분석(S2-31)이 쓴다.
  - Standard. 사진 1/2, 납품 층 전부, OpenMVS 메시, 3DGRUT 하나, DA3-Large 깊이 사전 값.
  - High Fidelity. 원본 해상도, 반복 수를 늘리고 Gaussian 엔진 둘과 들어온 표면 기하 후보(S2-36)를 다 돌릴 수 있다. DA3-Giant.
  - Benchmark. seed와 판을 고정하고 레지스트리의 지정 엔진을 모두 돌려 지표를 모은다. 결과는 월드로 올리지 않고 벤치마크 기록이 된다.
- **라이선스.** 우리 코드.
- **검증.** 모든 PR 수준. `mode_table_parses`, `preview_has_no_gaussian`, `preview_table_shared_with_capture_quality`, `benchmark_pins_seed_and_versions`.
- **완료 조건.** 같은 촬영을 모드만 바꿔 넣으면 단계 목록과 필요한 층이 표대로 바뀐다.

#### S2-18 엔진 레지스트리와 품질 실패 대체

- **목적.** 모든 재구성 엔진을 한곳에 두고, 기본 엔진이 품질 문턱을 넘지 못할 때만 대체 엔진으로 간다.
- **입력.** 이미지 목록(`images.toml`), 엔진 항목 표, 단계 품질 지표.
- **출력.** `EngineEntry` 목록, `SelectionPolicy`, 단계마다 `EngineDecision`(출처에 실림).
- **의존.** S2-05, S2-17.
- **구현 범위.**
  - `world::engines`. 위 데이터 모양. `license`는 정보 칸이고 고르기에 쓰지 않는다.
  - 기본 사슬에 들어가는 조건. 기준 데이터셋 벤치마크 기록(S2-33) 하나가 같은 단계의 지금 기본보다 낫거나, 기본이 실패하는 경우를 고친다는 기록.
  - 대체 규칙. 기본 엔진 실행 → 문턱 판정 → 실패하면 사슬의 다음 엔진. 사슬은 처리 모드마다 다르다. 시도와 결과가 모두 `EngineDecision`에 남는다.
  - 처음 항목은 위 "엔진 고르기" 표 그대로다.
  - 연산 `GET /api/world/v1/engines`(판, 플랫폼, VRAM 하한, 라이선스 정보).
- **라이선스.** 우리 코드.
- **검증.** 모든 PR 수준. `fallback_runs_only_after_gate_failure`, `decision_recorded_in_provenance`, `entry_without_benchmark_not_in_default_chain`, `license_info_carried_to_provenance`.
- **완료 조건.** 문턱을 일부러 높인 시험에서 대체 엔진이 돌고 그 결정이 출처에 남는다.

#### S2-19 3DGRUT Gaussian 엔진

- **목적.** Gaussian 층의 첫 엔진으로 3DGRUT를 넣는다. gsplat은 기준선으로 함께 돈다.
- **입력.** `SfmModel`, 사진(모드의 해상도), 타일 색인, 감지한 VRAM 예산.
- **출력.** `Gaussian { engine: 3dgrut }` 산출물(타일마다 PLY와 USD), 학습 지표.
- **의존.** S2-07, S2-18, S2-22.
- **구현 범위.** `containers/3dgrut/Dockerfile`(판 고정, CUDA 12.8, `sm_86;sm_89;sm_120` 포함 빌드). 학습은 3DGUT(래스터 경로)가 기본이고 반복 수와 해상도는 모드가 정한다. USD 내보내기는 3DGRUT가 주는 길을 판 고정 뒤 이 PR이 확인하고, 없으면 우리 변환기를 `world-export::isaac`에 둔다. 타일 단위로 학습해 VRAM 예산 안에 든다.
- **실력 판단.** 3DGRUT는 왜곡 카메라(어안, 롤링 셔터)를 다루고 USD 길이 있어 Isaac 둘째 대상과 맞는다. gsplat은 빠르고 안정적인 기준선이다. 벤치마크가 gsplat이 보류 사진 PSNR과 시간에서 모두 낫다고 보이면 사슬 순서를 바꾼다.
- **라이선스.** 3DGRUT Apache-2.0, `plyfile` GPL-3.0, tiny-cuda-nn NVIDIA(정보).
- **검증.** 시뮬 PC. `grut_training_completes_small_scene`, `grut_adapts_to_detected_vram`(8 GB 프로필), `grut_vs_gsplat_heldout_psnr`(벤치마크 기록으로 남김).
- **완료 조건.** 공개 데이터셋에서 3DGRUT 층이 나오고 gsplat과 같은 보류 사진으로 비교한 기록이 남는다.

#### S2-20 기하 엔진. OpenMVS 조밀·메시·텍스처, 센서 메시와 충돌 메시

- **목적.** 센서용 메시(텍스처 포함)와 충돌용 메시를 따로 만든다.
- **입력.** `SfmModel`, 사진, 타일 색인, DTM, 처리 모드.
- **출력.** `Dsm`, `Dtm`, `SensorMesh`(텍스처 포함), `CollisionMesh`(타일마다 닫힌 메시, 단순화, 오차 상한 표기).
- **의존.** S2-07, S2-22, S2-23.
- **구현 범위.**
  - `containers/openmvs`. COLMAP 결과를 `InterfaceCOLMAP`으로 넘기고 `DensifyPointCloud` → `ReconstructMesh` → `RefineMesh` → `TextureMesh`를 타일마다 돈다. COLMAP PatchMatch+Poisson·Delaunay를 기준선 항목으로 둔다. 기본은 S2-33 기록으로 다시 본다.
  - 질감 없는 면과 겹침 낮은 곳은 DA3-Large(Standard)나 DA3-Giant(High Fidelity) 깊이를 사전 값으로 채울 수 있다. 깊이로 채운 면은 신뢰도 표시를 단다.
  - 충돌 메시. 지면은 DTM 높이장, 건물·구조물은 닫힌 메시, 가는 장애물은 편집(S2-12)의 기본 도형. `meshopt`로 모드별 오차 상한 ε(Standard 0.1 m, High Fidelity 0.05 m. 시작 값)까지 줄인다.
  - `simi-recon-raster`(DSM, DTM)는 지금 S2-07 계획 그대로 여기로 옮긴다.
- **라이선스.** OpenMVS AGPL-3.0, COLMAP BSD-3, DA3 Large·Giant 가중치 CC BY-NC 4.0(정보).
- **검증.** 계산. `collision_within_epsilon_of_sensor_mesh`(한쪽 Hausdorff ≤ ε), `collision_tiles_watertight`, `depth_filled_faces_flagged`, `texture_mesh_has_no_untextured_faces_in_covered_area`, `dtm::tests::flat_ground_with_box`. `public_eurosdr_rpas` DSM이 검사점에서 기준선(COLMAP Poisson)보다 나빠지지 않는다.
- **완료 조건.** 한 월드에 텍스처 센서 메시와 충돌 메시가 따로 생기고 둘의 차이가 ε 안이다.

#### S2-21 층 정렬과 공통 CRS·축척

- **목적.** 모든 층이 독립이면서 한 좌표틀과 축척을 공유하게 한다.
- **입력.** `SfmModel`, `CaptureRecord` 위치, 지상 기준점, 공개 DEM(RTK가 없을 때).
- **출력.** `Alignment { sim3: Sim3, residuals, source: Rtk | Gnss | Gcp | PublicDem, grade }` 산출물. 모든 층의 `LayerCrs.to_frame`.
- **의존.** S2-01, S2-07.
- **구현 범위.** `world::frame`. SfM 좌표에서 `WorldFrame`(지역 ENU, 단위 m)으로 가는 Sim(3)을 한 번 풀고 모든 층이 그 하나를 가리킨다. 층끼리 서로를 가리키지 않는다. 축척은 정렬 뒤 1로 고정하고 축척 잔차를 정확도 보고서에 적는다. 수직 datum 변환(타원체고, EGM2008, KNGeoid18)은 이 모듈 하나가 한다. 저장은 타원체고, GCS로 가는 지형은 EGM2008, 국내 보고는 KNGeoid18이다(확정).
- **라이선스.** 우리 코드. EGM2008 격자는 G4-05가 쓰는 것을 같이 쓴다. KNGeoid18 격자 배포는 기존 계획의 미결 사항 그대로다.
- **검증.** 계산. `sim3_round_trip`, `layers_share_one_alignment`, `egm2008_and_kngeoid18_conversions_match_reference`(공개 검사점), `scale_residual_reported`.
- **완료 조건.** 한 월드의 모든 층이 같은 정렬 하나를 가리키고, 층 하나를 다시 만들어도 다른 층이 바뀌지 않는다.

#### 큰 월드 단위 (S2-22 ~ S2-30)

- 사용자가 꼽은 아홉 가지를 각각 한 단위로 둔다. 목표는 어떤 크기의 작업이든 12 GB와 8 GB GPU 모두에서 OOM 없이 끝나는 것이다. 8 GB에서는 오래 걸려도 된다. 시간, 최대 VRAM, 최대 RAM은 늘 기록한다.
- VRAM 규칙. 작업 시작 때 NVML로 남은 VRAM을 재고(WSL2에서도 같은 값을 읽는다) 화면 여유분을 뺀 값을 예산으로 쓴다. 고정 기계 프로필 값은 쓰지 않는다. 시험은 `SIMI_VRAM_BUDGET_MB`로 예산을 낮춰 작은 GPU를 흉내 낸다. 학습 엔진은 그 예산을 프로세스 메모리 상한으로 건다.

| ID | 이름 | 목적 | 입력 | 출력 | 의존 | 구현 범위 | 검증 | 완료 조건 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| S2-22 | 적응 타일 분할 | 사진 밀도와 감지한 VRAM 예산에 맞춰 범위를 타일로 나눈다 | `SfmModel`, `CaptureRecord`, 감지한 VRAM·RAM | `TileIndex { tiles: Vec<Tile { id, bounds, overlap_m, images, budget_mb }> }` 산출물 | S2-07, S2-29 | 사진 수와 점 밀도로 사분 나무를 나누고, 타일마다 어림 VRAM이 예산 안이 될 때까지 쪼갠다. 가장 작은 타일로도 넘으면 타일 안 사진 해상도를 낮추거나 학습 사진을 묶음으로 나눠 돈다. 거부하지 않는다. 겹침 띠 폭은 모드 표 값 | `tiles_fit_detected_budget`(4, 8, 12 GB 예산), `dense_area_gets_smaller_tiles`, `never_refuses_job_for_size`, `index_hash_stable` | 기준 작업이 8 GB 예산 타일로 나뉘고 거부되는 타일이 없다 |
| S2-23 | 겹침과 경계 융합 | 타일 경계에서 메시, DSM, Gaussian을 이음새 없이 합친다 | 타일별 산출물, `TileIndex` | 합친 층과 이음새 지표 | S2-22, S2-20, S2-19 | 래스터는 겹침 띠 가중 혼합, 메시는 경계 잘라 붙이기와 꼭짓점 맞추기, 텍스처는 경계 면을 한 타일이 소유, Gaussian은 소유 타일 규칙으로 중복을 지운다 | `seam_height_step_below_threshold`, `no_duplicate_gaussians_in_overlap`, `collision_mesh_closed_across_tiles` | 경계 높이 단차가 문턱(시작 값 5 cm) 안이다 |
| S2-24 | out-of-core 처리 | 사진, 점, Gaussian을 RAM과 VRAM에 다 올리지 않고 처리한다 | 산출물 파일, 감지한 RAM 예산 | 같은 산출물, 최대 메모리 기록 | S2-22 | 사진 디코드 캐시 상한, 점군과 메시는 타일 단위 스트림 읽기·쓰기, 학습은 타일별 사진만 올린다. RAM 예산도 감지한 값에서 정한다(WSL2는 `.wslconfig` 상한을 읽는다) | `peak_ram_under_detected_budget`, `streamed_mesh_equals_in_memory` | 기준 작업이 감지한 RAM 안에서 끝난다 |
| S2-25 | 체크포인트와 재개 | 단계 안에서도 끊긴 자리부터 다시 한다 | 실행 중 단계, 체크포인트 간격 | 단계별 체크포인트 파일 | S2-05, S2-26 | `job-proto`에 `Checkpoint { step, unit, path }`를 더한다. SfM은 부분 모델, 조밀은 끝난 타일, 학습은 반복 수 단위. 스케줄러가 양보할 때 체크포인트를 쓴다. 8 GB 기계의 긴 작업이 끊겨도 처음부터 다시 하지 않는다 | `resume_after_kill_matches_uninterrupted`(해시 같음 또는 지표 허용 안), `pipeline::tests::resume_from_failed_step` | 학습 중 컨테이너를 죽여도 마지막 체크포인트부터 이어 같은 결과가 나온다 |
| S2-26 | 산출물 캐시 | 같은 입력·엔진·매개변수의 산출물은 다시 만들지 않는다 | 단계 요청 | 캐시 적중 또는 새 산출물 | S2-05 | 키는 `sha256(입력 산출물 해시들, 엔진 이미지 digest, 매개변수 해시, 모드)`. 저장은 `blobs/sha256/`. 디스크 상한과 오래된 것부터 지우기, 월드 버전이 가리키는 것은 지우지 않는다 | `same_inputs_hit_cache`, `engine_version_change_misses`, `referenced_blob_never_evicted` | 같은 작업을 두 번 돌리면 둘째는 단계를 건너뛴다 |
| S2-27 | 증분 재구성 | 재촬영 사진을 기존 모델에 붙이고 닿은 타일만 다시 만든다 | 기존 `SfmModel`, 새 사진과 `CaptureRecord` | 새 `SfmModel`, 다시 만든 타일 목록 | S2-07, S2-28 | 새 사진은 처음 트랙에 PnP로 정합한다(COLMAP image registrator). 그다음 국소 BA. 닿은 타일만 조밀·메시·학습을 다시 돈다. 회차 수에 상한이 없고 회차마다 기록한다 | `pnp_registers_new_images`, `only_touched_tiles_rebuilt`, `round_two_improves_gap_metric` | 재촬영 한 회차가 전체 재구성 없이 들어간다 |
| S2-28 | 의존 추적 | 산출물 그래프로 무엇이 낡았는지 알고 그것만 다시 만든다 | 산출물과 `depends_on` | 낡은 산출물 목록, 다시 할 단계 계획 | S2-01 | 월드 저장소에 산출물 그래프 표. 입력이나 편집이 바뀌면 아래로 낡음 표시. UWP의 `depends_on`이 같은 그래프다 | `edit_invalidates_only_downstream`, `graph_matches_package_depends_on` | 전선 하나를 편집하면 충돌 메시와 출력만 다시 돈다 |
| S2-29 | 재구성 자원 스케줄러 | S1-15 위에 감지한 VRAM 예산, 타일 동시 수, 단계 크기 어림을 더한다 | 작업, 감지한 VRAM·RAM, 실시간 실행 | 입장 결정, 동시 타일 수 | S1-15, S2-17 | `ResourceEstimate`를 단계·타일·모드·엔진별 어림 표로 채운다(벤치마크 실측으로 고친다). 큰 작업은 거부하지 않고 동시 타일 수를 줄여 순서대로 돈다. 실시간 실행이 오면 다음 타일을 미루고 체크포인트에서 양보한다. 그래도 OOM이 나면 그 타일을 반으로 나눠 다시 돌고, 그 일을 어림 표 오류로 기록해 벤치마크가 실패로 보인다 | `estimate_from_benchmark_table`, `large_job_admitted_with_lower_concurrency`, `realtime_starts_during_reconstruction`(실제 재구성), `oom_splits_tile_and_flags_estimate` | 실시간 실행이 재구성 중에 시작되고 재구성은 OOM 없이 이어진다 |
| S2-30 | 실행 중 타일 스트리밍 | 시뮬 실행 중 기체 위치에 따라 타일을 싣고 내린다 | UWP 타일 색인, 기체 위치 | 엔진에 실린 타일 집합 | S2-04, S2-22 | Gazebo는 우리 플러그인이 타일 모델을 넣고 뺀다. 충돌 타일은 기체 둘레 반경을 늘 싣는다. Isaac은 S6-04가 같은 규칙을 쓴다 | `collision_tile_loaded_before_vehicle_arrives`, `memory_flat_on_long_flight`, 운용 e2e `vehicle_crosses_tile_boundary` | 2 km를 넘는 월드를 기체가 건너도 충돌이 끊기지 않는다 |

- 8 GB 합격 시험. `vram_constrained_budget_completes`는 12 GB 기계에서 예산을 6 GB와 4 GB로 낮춰 `reference_site_mini`(기준 현장 전에는 공개 데이터셋 축소판) 전체 작업을 돌리고, 끝까지 가며 최대 VRAM이 예산 안인지 본다. 이 시험은 합격 기준이다. `full_reference_job_completes_on_8gb`는 RTX 4060 8 GB 기계에서 기준 작업 전체를 돌려 시간, VRAM, RAM을 기록한다. 끝나는 것만 보고 시간은 판정하지 않는다(측정, 비합격 기준).
- 라이선스. 아홉 단위 모두 우리 코드다. 증분 정합은 COLMAP을 부른다.

#### S2-31 사무실 품질 분석 경로 (보조)

- **목적.** 현장에서 분석하지 못한 촬영이나 사무실에서 다시 볼 촬영을 Studio가 같은 `capture-quality`로 분석해 같은 요청 경로로 보낸다.
- **입력.** 소티 아카이브(촬영 기록 포함), Studio Preview 모드 SfM, 촬영 목표.
- **출력.** `QualityMap`, `ReshootRequest`(출처 `Studio`).
- **의존.** S2-06, S2-07, S2-17, G6-19. 예측기 단계는 G6-21.
- **구현 범위.** `world::recon::quality`. Studio의 Preview SfM 결과를 `SparseModel`로 읽어 `capture_quality::assess`와 `plan_reshoot`를 부른다. GPU가 있으므로 예측기 단계(G6-21과 같은 ONNX 모델)를 기본으로 켠다. 분석 코드를 새로 쓰지 않는다. 요청은 S1-12 연결로 짝지은 GCS의 G4-34에 보낸다. 현장 분석 결과가 이미 있으면 그 요청의 다음 회차로 번호를 잇는다.
- **라이선스.** 우리 코드.
- **검증.** 계산. `studio_uses_capture_quality_unchanged`(같은 입력에서 GCS와 같은 요청), `round_number_continues_field_round`. `survey_archive_01`에서 일부러 뺀 띠 자리가 상위 대상으로 나온다.
- **완료 조건.** 띠 하나를 뺀 아카이브에서 그 자리가 대상으로 나오고 요청이 짝지은 GCS의 승인 대기에 선다.

#### S2-32 재방문 회차와 증분 반영

- **목적.** 승인되어 날아 온 재촬영 사진을 증분으로 넣고, 전후 지표를 회차로 기록한다.
- **입력.** `ReshootRequest`와 승인 기록, 재촬영 소티 아카이브, 이전 회차 기록.
- **출력.** 회차 기록 `RevisitRound { round, request, accepted, new_images, before, after }`, 갱신된 월드 버전.
- **의존.** S2-27, S2-31, G4-34.
- **구현 범위.** 재촬영 사진을 PnP로 붙이고(S2-27) 품질 지도를 다시 계산해 전후를 기록한다. 현장 회차와 사무실 회차를 한 줄로 잇는다. OpenFlyScan은 한 회차만 보고했지만 우리는 회차 상한을 설정으로 두고(기본 3) 이득이 문턱 아래면 다음 요청을 내지 않는다. 연산 `GET /api/world/v1/captures/{id}/rounds`.
- **라이선스.** 우리 코드.
- **검증.** 계산과 e2e. `round_stops_when_gain_below_threshold`, `field_rounds_imported_in_order`. e2e `reshoot_round_trip`(가짜 GCS가 승인하고 SITL 사진을 돌려줌).
- **완료 조건.** 한 회차가 요청 → GCS 승인 → 사진 → 증분 정합 → 전후 지표까지 돈다.

#### S2-33 벤치마크와 충실도 검증 하네스

- **목적.** 모든 엔진과 모드를 같은 기준 데이터셋과 보류 평가로 재고, 엔진 들이기와 회귀 판정의 근거를 만든다.
- **입력.** 기준 데이터셋(지금은 공개 데이터셋), 분할 규칙, 엔진 목록, 기계 프로필.
- **출력.** `BenchmarkRun` 기록(`ValidationRecord { kind: ReconBenchmark }`), UWP의 `BenchmarkReport` 산출물.
- **의존.** S2-17, S2-18. 엔진 단위가 합쳐질 때마다 항목이 는다.
- **구현 범위.**
  - `parity/recon/bench/`. 단계마다 벽시계 시간, 최대 VRAM·RAM, 디스크. 품질은 SfM 지표, 기하(검사점 수평·수직 RMSE, DSM 차이, 카메라 잔차), 겉모습(보류 사진 PSNR·SSIM·LPIPS), 출력 시간(Gazebo, Isaac), 렌더 FPS.
  - 분할 규칙과 데이터셋 정의는 8절.
  - 두 환경. 하네스는 Ubuntu 24.04 네이티브와 Windows 11 + WSL2 Ubuntu 24.04에서 같은 명령(`cargo xtask bench`)으로 돈다. 시작 때 `bench doctor`가 GPU 전달(`nvidia-smi`, 컨테이너 안 `torch.cuda.get_arch_list()`와 COLMAP 빌드의 sm 목록), 작업 폴더 파일 시스템, Docker 종류, WSL 메모리 상한을 보고 문제가 있으면 이유와 함께 멈춘다.
  - 기록은 기계 프로필(GPU, VRAM, CPU, RAM, OS, 환경 `UbuntuNative | Wsl2 { kernel, docker }`, 드라이버, CUDA)과 엔진 판을 함께 싣는다. 회귀 비교는 같은 환경의 이전 기록과만 한다. 이전 기록보다 나빠지면 실패다.
  - 공개 데이터셋 내려받기와 sha256 확인 스크립트, CC BY 출처 표기를 `BenchmarkReport`에 싣는다.
- **라이선스.** 우리 코드.
- **검증.** 모든 PR 수준과 시뮬 PC 주간. `split_is_deterministic`, `heldout_never_in_training`(학습 입력 목록과 보류 목록의 교집합이 비어 있음), `regression_flagged`, `machine_profile_records_environment`, `doctor_refuses_dataset_on_9p_mount`, `doctor_refuses_benchmark_under_docker_desktop`, `regression_compares_same_environment_only`.
- **완료 조건.** 공개 데이터셋에서 COLMAP+OpenMVS+3DGRUT와 COLMAP+gsplat의 기록이 Ubuntu와 WSL2 각각에서 나오고, 보류 사진이 학습에 들어가면 시험이 실패한다.

#### S2-34 GLUEMAP 대체 SfM

- **목적.** COLMAP 4.x가 품질 문턱을 넘지 못하는 촬영에서 GLUEMAP으로 다시 정합한다.
- **입력.** S2-07의 실패 판정, 사진, `CaptureRecord`.
- **출력.** `SfmModel`(엔진 `gluemap`), 판단 기록 `docs/decisions/alt-sfm.md`.
- **의존.** S2-07, S2-18, S2-33.
- **구현 범위.** `containers/gluemap`(판 고정, 기본 백본 Pi3, LightGlue 등 기본 의존). 레지스트리에 S2-07의 대체로 둔다. 같은 컨테이너에서 백본 VGGT-1B, VGGT-1B-Commercial(조건부 후보, 신청제), `map-anything` 판을 벤치마크로 비교하고 가장 나은 백본을 기본으로 고른다. 국방 고객이 없으므로 VGGT-1B-Commercial의 군사 용도 제외 조건은 걸리지 않는다. 납품 전 검토에서 백본을 바꿀 수 있게 비교 기록을 남긴다.
- **라이선스.** GLUEMAP BSD, Pi3·VGGT-1B·`map-anything` 가중치 CC BY-NC 4.0(정보).
- **검증.** 벤치마크 기록. `alt_sfm_only_on_gate_failure`, `gluemap_recovers_synthetic_repetitive_scene`(COLMAP이 문턱을 못 넘는 반복 무늬 합성 입력).
- **완료 조건.** COLMAP이 실패하는 시험 입력에서 GLUEMAP이 문턱을 넘고, 백본별 수치가 판단 기록에 남는다.

#### S2-35 Gazebo Gaussian 카메라 렌더러 (R&D 트랙)

- **목적.** Gazebo 시뮬 카메라가 Gaussian 층을 그리게 해서 Gazebo도 W3 겉모습을 내게 한다.
- **입력.** UWP의 `Gaussian` 층과 `CollisionMesh`, Gazebo 카메라 자세, 장면의 동적 물체(기체, 자산).
- **출력.** FHD 카메라 영상. 깊이 합성된 Gaussian 배경과 Gazebo 물체.
- **의존.** S2-19, S2-04, S1-10. S2 끝 조건과 무관하다.
- **구현 범위.** gz-sim 렌더링 센서 플러그인. gsplat CUDA 래스터라이저로 배경 색과 깊이를 그리고, Gazebo(Ogre) 장면의 깊이와 픽셀마다 앞뒤를 가린다. 센서 시각과 lockstep을 맞춘다. 단계는 오프라인 렌더 → 실시간 30 FPS → 그림자·노출 맞추기 순이다. 단계마다 판단 기록을 남기고, 목표에 못 미치면 멈추는 결정도 기록한다.
- **라이선스.** gsplat Apache-2.0, Gazebo Apache-2.0(정보).
- **검증.** 시뮬 PC. `gaussian_camera_fhd_fps`(목표 30 이상, 초기 목표), `vehicle_occludes_background_correctly`, `heldout_view_psnr_vs_isaac`.
- **완료 조건.** 기준 현장 월드에서 Gazebo FHD Gaussian 카메라가 초기 목표 FPS를 내고, 기체가 배경 앞에 바르게 그려진다.

#### S2-36 Gaussian 표면 기하 후보 (CityGaussianV2, GOF, GeoGS, TopoGS)

- **목적.** Gaussian 기반 표면 재구성이 OpenMVS 메시보다 센서 메시를 낫게 만드는 곳이 있는지 재고, 나으면 High Fidelity 사슬에 넣는다.
- **입력.** `SfmModel`, 사진, 타일 색인, 감지한 VRAM.
- **출력.** `SensorMesh` 후보(엔진별), 벤치마크 기록, 판단 기록 `docs/decisions/gaussian-surface.md`.
- **의존.** S2-20, S2-22, S2-33.
- **구현 범위.** 엔진마다 판 고정 컨테이너 하나(`containers/citygs2`, `containers/gof`, `containers/geogs`, `containers/topogs`). 모두 `sm_120`을 넣어 다시 빌드한다. 타일 단위로 돌려 S2-23 융합을 지난다. CityGaussianV2를 먼저 넣는다(도시 규모를 겨냥해 우리 작업과 가장 맞다). GOF와 GeoGS는 벽면·질감 없는 면 비교용, TopoGS는 벤치마크 후보다. Urban-GS는 코드가 공개되면 같은 자리에 더한다. 지표는 검사점 RMSE, OpenMVS 메시와의 Hausdorff, 얇은 구조 재현, 시간, VRAM이다.
- **라이선스.** CityGaussianV2 CC BY-NC-SA 4.0, GOF·GeoGS Inria 라이선스, TopoGS MIT(상위 미확인)(정보).
- **검증.** 시뮬 PC 주간. `surface_candidate_runs_per_tile_within_budget`, `surface_candidate_beats_openmvs_or_not_admitted`.
- **완료 조건.** 네 후보의 수치가 공개 데이터셋에서 나오고, OpenMVS를 이긴 후보만 High Fidelity 사슬에 들어간다.

#### S6-08 AirSim·Project AirSim 출력기 인터페이스 (인터페이스만)

- **목적.** 뒤의 대상인 AirSim 계열이 UWP만으로 붙을 수 있도록 인터페이스를 정해 둔다.
- **입력.** UWP 형식, `WorldExporter` trait.
- **출력.** `world-export::target::AirSim` 능력 선언(필요 층, 좌표 규칙), 문서 `docs/decisions/airsim-interface.md`. 실제 출력 코드는 없다.
- **의존.** S2-04, S2-15.
- **구현 범위.** `trait WorldExporter { fn target(&self) -> ExportTarget; fn needs(&self) -> LayerNeeds; fn export(&self, uwp: &UwpReader, out: &Path) -> Result<ExportReport, ExportError>; }`(S2-04가 처음 만든다). AirSim은 `needs`와 좌표 규칙(UE 단위 cm, 원점, 축 방향)만 구현하고 `export`는 `Unsupported`를 돌려준다.
- **라이선스.** 우리 코드.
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
| Gazebo SDF·메시 | S2-04(다시 씀) | `CollisionMesh`, `SensorMesh`(OpenMVS 텍스처), `Ortho`, `Dtm`, `Obstacles`, `TileIndex` | 첫 대상 |
| Gazebo Gaussian 카메라 | S2-35 | `Gaussian`, `CollisionMesh` | R&D 트랙 |
| Isaac Sim USD | S6-04(다시 씀) | `Gaussian { 3dgrut }`의 USD, `CollisionMesh`, `Dtm` | 둘째 대상. NuRec 컨테이너는 선택 경로 |
| AirSim, Project AirSim | S6-08 | 선언만 | 인터페이스만 |

## 3. 삭제 및 통합 대상

- 지운다.
  - G4-08의 `POST /api/ops/v1/missions/world-capture/reshoot`(GeoJSON). G4-34가 대신한다.
  - S2-06의 `GET /captures/{id}/supplement-mission`과 Ordered Mission Schema 0.2 파일 내보내기. Studio는 비행할 수 있는 임무를 만들지 않는다.
  - S6-04의 "3DGUT 라이선스 미확인" 위험과 그 조건 분기.
  - S2-05 라이선스 목록의 빼는 규칙(ODM·OpenMVS 제외). 목록은 정보로 남는다.
  - S2-09 `simi-recon-texture`의 텍스처 아틀라스 부분. OpenMVS `TextureMesh`가 대신한다. 진정사영상 부분은 남는다.
  - 계획의 "OpenMVS 라이선스 미확인, 쓰지 않음" 문장과 "이음새 보정 없음" 품질 한계 문장.
  - 첫 판에 있던 라이선스 관문 전부(`LicenseTag`, 제품·연구 범위, `UwpError::LicenseScope`, 연구 엔진의 범위 제한).
- 합친다.
  - S2-10의 재개와 내용 해시 재사용 → S2-25(체크포인트·재개), S2-26(산출물 캐시), S2-28(의존 추적).
  - S2-07의 조밀 재구성, 메시, `simi-recon-raster` → S2-20(기하 엔진).
  - 첫 판 S2-31의 품질 지도와 S2-32의 재촬영 고르기 → G6-19 `capture-quality`. Studio에는 얇은 경로(S2-31)와 회차 기록(S2-32)만 남는다.
  - 첫 판 G6-19의 GCS 단독 기하 대조 → G6-19 `capture-quality`의 `Geometry` 단계.
  - G4-23의 `structures` 칸 → G4-33의 `CaptureProfile::BuildingOrbit`.
  - `world::exporters::*` → 새 crate `world-export`(S2-04가 만든다).
- 남긴다.
  - gsplat(S2-09)은 기준선과 대체 엔진으로 남는다.
  - COLMAP PatchMatch와 Poisson·Delaunay mesher는 OpenMVS의 기준선으로 남는다.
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
    G618 --> G619[G6-19 capture-quality]
    G434 --> G619
    G603[G6-03 자동 받기] --> G620[G6-20 현장 분석 실행기]
    G619 --> G620
    G405[G4-05 지형] --> G620
    G620 --> G621[G6-21 Pi3X 예측기]
    G620 --> G435[G4-35 비행 중 분석 후순위]
  end
  subgraph Studio
    S201[S2-01 층 Δ] --> S215[S2-15 UWP 쓰기·읽기]
    G406 --> S215
    S205[S2-05 컨테이너 Δ] --> S217[S2-17 처리 모드]
    G619 --> S217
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
    S222 --> S220[S2-20 OpenMVS 기하·텍스처]
    S222 --> S219[S2-19 3DGRUT]
    S220 --> S223[S2-23 경계 융합]
    S219 --> S223
    S220 --> S209[S2-09 Δ 진정사영상]
    S215 --> S204[S2-04 Gazebo 출력기 Δ]
    S223 --> S210[S2-10 이어 붙이기]
    S210 --> S211[S2-11 정확도]
    S204 --> S230[S2-30 타일 스트리밍]
    S207 --> S231[S2-31 사무실 분석]
    G619 --> S231
    S228 --> S227[S2-27 증분 재구성]
    S231 --> S232[S2-32 재방문 회차]
    S227 --> S232
    G434 --> S232
    S233 --> S234[S2-34 GLUEMAP]
    S207 --> S234
    S220 --> S236[S2-36 Gaussian 표면 후보]
    S233 --> S236
    S219 --> S235[S2-35 Gazebo Gaussian R&D]
    S219 --> S604[S6-04 Isaac 출력기 Δ]
    S604 --> S609[S6-09 카메라 충실도]
    S204 --> S608[S6-08 AirSim 인터페이스]
    S211 --> S216[S2-16 수용 시험]
    S232 --> S216
  end
```

- 경계는 둘이다. GCS 쪽 형식과 공용 코드(G4-06 UWP, G4-34 재촬영 요청, G6-18 촬영 기록, G6-19 `capture-quality`)가 먼저 합쳐지고, Studio는 그것을 태그로 고정해 쓴다. 형식이나 공용 분석을 바꾸려면 simi-gcs PR이 먼저라는 지금 규칙을 그대로 쓴다.
- 현장 재촬영 고리(G6-18 → G6-19 → G6-20, G4-34)는 GCS 단계 안에서 끝난다. Studio를 기다리지 않는다.

## 5. 기술적 위험 요소

| 위험 | 내용 | 대응 |
| --- | --- | --- |
| 라이선스 | 납품 전 라이선스 검토. 지금은 하지 않는다(사용자 2026-12-09) | 레지스트리와 패키지 출처가 엔진·가중치별 라이선스 정보를 싣는다. 검토 때 이 목록 하나만 읽으면 된다 |
| NuRec·Isaac 약관 | 사용자가 법무 검토 없이 진행하기로 했다 | 기본 경로는 우리 출력기이고 NuRec는 선택 경로다 |
| VRAM 8 GB, 12 GB | 1 km², 4K 2,000장은 한 번에 올라가지 않는다. 학습과 조밀 재구성이 OOM을 낸다. WSL2와 Windows 화면이 VRAM 일부를 쓴다 | 감지한 VRAM에서 예산을 정하고(S2-22, S2-29) 적응 타일, out-of-core(S2-24), 체크포인트(S2-25)로 어떤 크기든 끝까지 돈다. OOM이 나면 타일을 나눠 다시 돌고 어림 표 오류로 기록한다. 예산을 낮춘 시험이 이것을 늘 확인한다(8절) |
| 연구 코드 품질과 빌드 | GLUEMAP, Pi3X, CityGaussianV2, GOF, GeoGS, TopoGS는 연구 저장소다. 판 고정이 느슨하고 Inria 래스터라이저 계열은 GPU 구조별 CUDA 빌드가 필요하다. sm_120 지원이 확인되지 않은 것도 있다(추정) | 엔진마다 판 고정 컨테이너 하나, 우리 포크 태그로 고정. `gpu_arch_supported`가 이미지마다 sm_120을 본다. 후보 엔진은 벤치마크를 이겨야 기본 사슬에 들어가므로, 빌드가 깨져도 기본 파이프라인은 멈추지 않는다 |
| OpenMVS 규모 | OpenMVS를 1 km² 한 장면으로 돌리면 RAM과 시간이 크다(추정) | 타일마다 돌린다(S2-22, S2-23). COLMAP 메시가 기준선으로 남아 OpenMVS가 실패한 타일을 대체한다 |
| Pi3X 예측기의 현장 비용 | 큰 변환기라 GPU 없는 노트북에서 시간 예산을 넘는다(추정). ONNX 내보내기가 안 될 수 있다 | 둘째 단계로 두고 GPU 기계에서만 켠다(G6-21). ONNX 내보내기를 첫 PR로 두고, 안 되면 보조 프로세스에 Python 런타임을 동봉한다. 서버 프로세스에는 Python이 들어가지 않는다 |
| 현장 노트북 사양 | 현장 PC가 GPU 없는 노트북이면 Preview SfM이 느리다 | 기하 단계는 늘 먼저 나오고, 시간 예산을 넘으면 짚은 셀만 정합하고, 그래도 넘으면 기하만으로 계획한다(G6-20). 최소·권장 사양을 설치 문서에 싣는다 |
| 3DGRUT 컨테이너와 CUDA 판 | 3DGRUT는 CUDA 11.8~12.8(기본 12.8), 13.0은 실험이다. tiny-cuda-nn은 GPU 구조별 빌드가 필요하다 | 컨테이너 하나를 CUDA 12.8로 판 고정하고 `sm_86;sm_89;sm_120`을 함께 빌드한다. Ubuntu 네이티브와 WSL2 Ubuntu 안의 Docker Engine이 같은 이미지를 쓴다 |
| RTX 5070 (Blackwell, sm_120) | PyTorch는 2.7.0부터 CUDA 12.8 wheel로 Blackwell을 받는다. Windows cu128 wheel의 sm_120 포함은 확인하지 못했다. COLMAP CUDA 빌드도 `CMAKE_CUDA_ARCHITECTURES`에 120이 있어야 한다 | 모든 이미지 PyTorch 2.7 이상, CUDA 12.8 이상. 시뮬 PC 시험 `gpu_arch_supported`가 이미지마다 `torch.cuda.get_arch_list()`와 COLMAP 빌드 정보에 sm_120이 있는지 본다. 드라이버는 CUDA 12.8을 받는 판 줄기로 고정한다. 컨테이너는 Linux wheel을 쓰므로 WSL2에서도 Windows wheel 문제를 비켜 간다 |
| WSL2 GPU 전달 | WSL2는 Windows NVIDIA 드라이버를 통해 GPU를 받는다. WSL 안에 Linux 드라이버를 깔면 깨진다. 드라이버가 낮으면 sm_120이나 CUDA 12.8이 안 보인다. VRAM 일부를 Windows 화면이 쓴다 | 설치 문서가 "Windows 쪽 드라이버만, WSL 안에는 CUDA 툴킷(WSL-Ubuntu 판)만"을 못 박는다. `bench doctor`가 WSL 안과 컨테이너 안에서 `nvidia-smi`와 sm 목록을 보고 모자라면 멈춘다. VRAM 예산은 감지한 남은 VRAM으로 정한다 |
| WSL2 9P 파일 I/O | `/mnt/c` 같은 Windows 드라이브는 9P로 붙어 수천 장 읽기·쓰기가 몇 배 느리다(추정). 시간 기록이 OS가 아니라 마운트를 재게 된다 | 데이터셋과 작업 폴더는 WSL ext4(VHDX) 안에 둔다. `bench doctor`가 경로의 파일 시스템을 보고 9P·drvfs면 멈춘다(`doctor_refuses_dataset_on_9p_mount`). 기록에 파일 시스템 종류를 싣는다. VHDX 크기 증가는 설치 문서에 적는다 |
| Docker Desktop과 WSL 안 Docker | Docker Desktop은 자기 WSL 배포판에서 돌아 bind mount가 배포판을 건너고 GPU 지원 경로가 다르다. 같은 기계에서 두 Docker가 섞이면 기록을 비교할 수 없다 | 지원 경로는 WSL Ubuntu 안의 Docker Engine + NVIDIA Container Toolkit 하나다(Ubuntu 네이티브와 같은 설치 스크립트). Benchmark 모드는 Docker Desktop에서 멈춘다(`doctor_refuses_benchmark_under_docker_desktop`). 개발용 `simi-dev`는 Docker Desktop도 허용한다 |
| WSL2 메모리 상한 | WSL2는 기본으로 호스트 RAM의 절반만 쓴다. 64 GB 기계에서 32 GB가 된다 | 설치 문서가 `.wslconfig` 메모리 값을 정한다. out-of-core 예산(S2-24)은 WSL이 보는 RAM에서 정하고 기록에 싣는다 |
| RTK 없는 기하 정확도 | RTK가 없으면 절대 위치가 m 수준으로 흐리고 축척이 표류할 수 있다. 재촬영은 상대 기하는 고치지만 절대 오차는 못 고친다 | 사진별 신뢰도로 사전 값 가중치를 정한다(S2-07). 공개 DEM 정합과 지상 기준점으로 정렬(S2-21). 정확도 보고서 등급이 낮게 적히고 충실도 근거에 따라간다. 3D 촬영 임무는 RTK 고정을 업로드 경고로 계속 알린다(G4-08) |
| Gazebo Gaussian 합성 | Ogre 장면과 Gaussian 래스터의 깊이 순서, 반투명 경계, 센서 시각, 30 FPS가 모두 열려 있다 | R&D 트랙(S2-35)으로 떼어 S2 끝 조건에서 뺀다. 단계마다 측정과 판단 기록. Gazebo는 메시로 W2를 낸다 |
| 공개 데이터셋 대표성 | EuroSDR 채석장은 0.09 km²(350 × 250 m)이고 건물이 없다. 피스타치오 과수원은 248장이다. 1 km² 시간과 건물 고리·벽면은 재지 못한다 | 단계별 처리율(장/시간, VRAM/장)로 1 km²를 어림하고 어림이라고 적는다. 건물 관련 시험과 전체 규모 초기 목표는 `reference_site_v1`이 정해진 뒤 잰다 |
| 디스크 | 4K 2,000장은 수십 GB(추정)이고 중간 산출물은 그보다 몇 배다. 후보 엔진 컨테이너도 각각 수 GB다(추정). 개발 PC 여유는 약 60 GB다 | 산출물 캐시 상한과 지우기(S2-26). 벤치마크 데이터셋은 저장소 밖 시뮬 PC에 두고 sha256 목록만 저장소에 둔다. 시뮬 PC 디스크 요구를 설치 문서에 적는다(1 TB 이상 제안) |
| 시간 초기 목표 | 첫 월드 48 h는 타일 수와 학습 반복 수에 크게 기댄다(추정) | 벤치마크로 단계별 시간을 먼저 재고(S2-33을 앞자리에 둔다), 가장 큰 단계부터 줄인다. 목표는 합격 기준이 아니라 추적 지표다 |
| 실시간 실행과 GPU 다툼 | 재구성이 시뮬 실행과 GPU를 다툰다 | S1-15 규칙 유지. S2-29가 체크포인트에서 양보한다 |

## 6. 예상 개발 공수

- 에이전트 PR은 계획의 PR 하나 크기다. 사람 주는 한 사람이 그 PR을 리뷰 가능한 상태까지 만드는 데 드는 어림이다. 모두 어림(추정)이다. Δ 줄은 지금 계획 대비 더하거나 빠지는 양이다.

| 단위 | 에이전트 PR | 사람 주 |
| --- | --- | --- |
| G4-06 Δ (UWP 판 1) | +1 | 0.5~1 |
| G4-08 Δ | 0(범위 이동) | 0.3~0.5 |
| G4-33 프로필 조합 | 1~2 | 1~2 |
| G4-34 재촬영 요청·승인 | 2 | 2~3 |
| G6-18 촬영 기록·신뢰도 | 2 | 2~3 |
| G6-19 `capture-quality` | 2 | 2~3 |
| G6-20 현장 분석 실행기 | 2 | 2~3 |
| G6-21 Pi3X 예측기 | 2 | 2~4 |
| G4-35 비행 중 분석(후순위) | 2~3 | 3~5 |
| **GCS 합** | **14~16** | **14.8~24.5** |
| S2-07 Δ COLMAP 4.x | +1 | 1~2 |
| S2-15 Δ UWP | +1 | 1~1.5 |
| S2-01, S2-04, S2-05, S2-06, S2-10 Δ | +0~1 | 1~2 |
| S2-09 Δ (아틀라스를 OpenMVS로) | 0 | −1~−0.5 |
| S6-04 Δ | +1 | 1~2 |
| S2-17 처리 모드 | 1 | 0.5~1 |
| S2-18 엔진 레지스트리 | 1 | 0.5~1.5 |
| S2-19 3DGRUT | 2 | 2~4 |
| S2-20 OpenMVS 기하·텍스처 | 2~3 | 3~5 |
| S2-21 정렬·공통 CRS | 1 | 1~2 |
| S2-22 적응 타일 | 2 | 2~3.5 |
| S2-23 경계 융합 | 2 | 2~4 |
| S2-24 out-of-core | 2 | 2~4 |
| S2-25 체크포인트·재개 | 1 | 1~2 |
| S2-26 산출물 캐시 | 1 | 1~1.5 |
| S2-27 증분 재구성 | 2 | 2~3 |
| S2-28 의존 추적 | 1 | 1~2 |
| S2-29 재구성 스케줄러 | 2 | 2~3 |
| S2-30 타일 스트리밍 | 2 | 2~4 |
| S2-31 사무실 분석 경로 | 1 | 0.5~1 |
| S2-32 재방문 회차 | 1~2 | 1~2 |
| S2-33 벤치마크 하네스(두 환경) | 3 | 3~4.5 |
| S2-34 GLUEMAP | 1~2 | 1.5~3 |
| S2-36 Gaussian 표면 후보 | 2~3 | 3~5 |
| S6-08 AirSim 인터페이스 | 1 | 0.5~1 |
| S6-09 카메라 충실도 | 1~2 | 1~2 |
| **Studio 합(R&D 제외)** | **35~41** | **35.5~66** |
| S2-35 Gazebo Gaussian R&D | 4~8 | 6~12 |

- 첫 판 대비. GCS는 9~11 PR, 9.8~16.5주에서 14~16 PR, 14.8~24.5주로 늘었다. 현장 분석(G6-19, G6-20)과 Pi3X 예측기(G6-21)가 GCS로 왔기 때문이다. Studio는 32~40 PR에서 35~41 PR로 늘었다. S2-31·S2-32가 줄고 S2-09 텍스처가 OpenMVS로 줄었지만, 두 환경 하네스(S2-33), VRAM 적응(S2-22, S2-29), GLUEMAP 구현(S2-34), Gaussian 표면 후보(S2-36)가 더해졌다. 첫 판 Studio 사람 주 합(34~61)은 표 합과 조금 달랐다. 이 판은 표에서 다시 더했다.

## 7. 우선순위와 권장 순서

| 등급 | 단위 | 이유 |
| --- | --- | --- |
| P0 | G4-06 Δ, G4-08 Δ, G4-33, G6-18, G4-34, G6-19, G6-20, S2-01 Δ, S2-05 Δ, S2-17, S2-18, S2-07 Δ, S2-21, S2-15 Δ, S2-04 Δ, S2-20, S2-09 Δ, S2-19, S2-22, S2-23, S2-24, S2-25, S2-26, S2-28, S2-29, S2-33 | 현장 재촬영 고리(같은 방문 안 재촬영), 한 번 재구성해 UWP로 내고 Gazebo에 띄우는 줄기, 어떤 크기든 8 GB와 12 GB에서 끝나는 데 필요한 것, 형식 셋 |
| P1 | G6-21, S2-31, S2-32, S2-27, S2-30, S2-34, S2-36, S6-04 Δ, S6-09 | 예측기 둘째 단계, 사무실 분석과 회차, 큰 월드 실행, 대체 SfM과 표면 후보, Isaac 둘째 대상 |
| P2 | S6-08, S2-35(R&D 트랙) | AirSim 인터페이스, Gazebo Gaussian |
| 후순위 | G4-35, 우리 데이터로 학습하는 품질 예측기 | 사용자 결정대로 비행 중 분석은 뒤. 학습 예측기는 데이터가 쌓인 뒤 |

- 첫 판 대비. G4-34와 현장 분석(G6-19, G6-20)이 P1에서 P0로 올라갔다. 사무실 분석(S2-31)과 회차(S2-32)는 P1에 남는다. S2-34는 P2에서 P1로 올라갔다(이제 구현 단위다).
- 권장 순서. 전체 순서(GCS → Studio → drone)는 그대로다.
  1. GCS G4 진행 중에 G4-06(UWP 판 1)과 G4-08 Δ, 그다음 G4-33. 형식을 먼저 굳힌다.
  2. 재촬영 계약 G4-34는 G4-21·G4-22 뒤, G4 끝 시연 전에 넣는다.
  3. GCS G6에서 G6-11 Δ → G6-18 → G6-19 → G6-20. 여기서 현장 재촬영 고리가 GCS만으로 끝난다(SITL e2e `field_reshoot_same_visit`).
  4. G6-21은 G6-20 뒤에 ONNX 내보내기 PR부터 시작한다. GPU 시험 기계가 필요하므로 Studio 시작과 겹쳐도 된다.
  5. Studio S2 앞자리. S2-01 Δ → S2-05 Δ → S2-17 → S2-18 → S2-33(하네스를 먼저 세워 이후 모든 엔진을 같은 자로 잰다. Ubuntu와 WSL2 둘 다) → S2-15 Δ → S2-04 Δ(W1 UWP로 Gazebo).
  6. S2-06 Δ → S2-07 Δ → S2-21 → S2-26 → S2-28 → S2-25 → S2-29 → S2-22 → S2-24.
  7. S2-20(OpenMVS) → S2-09 Δ → S2-19 → S2-23 → S2-08 → S2-10 → S2-11.
  8. S2-31 → S2-27 → S2-32 → S2-34 → S2-36 → S2-12~S2-14(화면은 UI 디자인 뒤) → S2-30 → S2-16.
  9. S6에서 S6-04 Δ → S6-09. S6-08은 S6 끝 전에 아무 때나.
  10. S2-35 R&D는 S2-19가 합쳐진 뒤 따로 돈다.

## 8. 검증 및 합격 기준

### 초기 목표 (합격 기준이 아님)

- 사용자가 준 초기 목표다. 합격 판정에 쓰지 않고 S2-33 하네스가 매주 추적한다.
- 전체 규모 목표는 `reference_site_v1`이 정해진 뒤 잰다. 그 전에는 공개 데이터셋에서 단계별 처리율을 재고, 1 km²로 늘린 값은 어림이라고 적는다.

| 항목 | 초기 목표 | 잴 때의 조건 |
| --- | --- | --- |
| 첫 월드 | 48 h 이하, 최적화 뒤 12 h 이하 | 기준 작업(1 km², 4K 약 2,000장), Standard 모드, 검증 기계(i7 13세대, RTX 5070 12 GB, RAM 64 GB). 촬영 들여오기부터 UWP 저장까지 벽시계. 실제 현장이 정해진 뒤 |
| Gazebo 출력 | 10분 이하 | 같은 월드 UWP에서 `world-export::gazebo` 시작부터 Gazebo가 띄울 수 있는 파일까지 |
| Isaac 출력 | 20분 이하 | 같은 UWP에서 `world-export::isaac` 시작부터 USD까지 |
| Gaussian 카메라 | FHD 30 FPS 이상 | Isaac(S6-09)과 Gazebo R&D(S2-35) 각각. 기체 하나, 실시간 배수 0.95 이상 유지 |
| RTX 4060 8 GB | 어떤 크기의 작업도 OOM 없이 끝난다. 시간은 상한 없음 | 같은 파이프라인, 감지한 VRAM 예산. 시간, 최대 VRAM, 최대 RAM을 기록한다 |
| 현장 분석 | 소티당 10분 안에 재촬영 요청(제안 값) | G6-20, 착륙 뒤 받기가 끝난 때부터 요청이 승인 대기에 설 때까지. GPU 없는 최소 사양 노트북과 권장 노트북 각각 |

### 기준 데이터셋

- `kr_skku_library`. 국내 기준 현장(사용자 결정 2026-12-09). github.com/reagan99/Library, IEEE VRW 2026 논문. 성균관대 본교 중앙도서관과 안뜰, 약 98,000 m², DJI Mavic 3 Pro, 고도 50·70 m 원형 궤적(사선 위주로 추정), 4K 학습 사진 4,000장, FHD 부분집합 100/200/400/800/1,600장, 공통 시험 사진 200장, 보정 자료 제공, 4K 묶음 40 GB, 바로 내려받기. 건물 장면의 외관 충실도(보류 사진 PSNR·SSIM·LPIPS), 장수별 SfM·Gaussian 비교, 건물 원형 촬영 재구성에 쓴다. 고정 시험 사진 200장이 보류 집합이다. 없는 것: GCP·RTK 검사점, 사진 GPS 확인 안 됨(받은 뒤 첫 작업으로 EXIF를 확인하고, 없으면 GPS 사전 값 시험은 다른 데이터셋으로 돈다), 면적이 목표의 약 1/10, 망원 렌즈.
- `reference_site_v1`. 항우연 첫 실제 촬영 가운데 건물이 있고 RTK 검사점 15개 이상을 둔 현장을 지정한다. G4-33 프로필로 찍는다. 약 1 km², 4K 약 2,000장, 연직 + 교차 격자 + 다섯 방향 사선 + 건물 고리, RTK 고정. 검사점은 지상 기준점으로 쓰지 않는다. 기하·좌표 정확도와 전체 규모 초기 목표는 이 데이터로 잰다. 그 전에는 `public_eurosdr_rpas`의 검사점으로 기하 정확도를 잰다.
- 지금 쓰는 공개 데이터셋(라이선스는 위 표).
  - `public_eurosdr_rpas`. EuroSDR RPAS benchmark(zenodo.org/records/10059050, CC BY 4.0, 상업 사용 가능, 출처 표기). 영국 Wards Hill 채석장 350 × 250 m 시험장, DJI Phantom 4 RTK와 Zenmuse P1 사진, Zenmuse L1과 Riegl MiniVUX 라이다, 측량한 지상 기준점과 독립 검사점 좌표 파일, 전체 43.1 GB. 주간 벤치마크의 주 데이터셋이다. 기하 보류(검사점)와 RTK 사전 값 시험에 맞다. 건물이 없다.
  - `public_pistachio_oblique`. 스페인 피스타치오 과수원 UAV 사진(zenodo.org/record/7271542, CC BY 4.0). 248장, 55 m에서 연직(−90°) 한 비행과 사선(−60°) 한 비행, DJI FC6310 20 MP, 지상 기준점. 연직·사선 섞기 시험과 야간 축소판(`reference_site_mini`의 임시 대신)에 쓴다.
  - 건물·도시 장면이 필요하면 UseGeo(도시, 라이다 기준값, 미러 기준 CC BY-NC-SA 4.0)를 더 붙일 수 있다. 라이선스는 정보로 기록한다. Mill 19는 데이터 라이선스 문구가 없어 지금은 넣지 않는다.
- 내부 데이터. 기존 측량 소티 아카이브 `survey_archive_01`도 계속 쓴다.
- 데이터는 저장소 밖 시뮬 PC에 두고, 사진마다 sha256과 출처를 적은 `parity/recon/datasets.toml`만 저장소에 둔다.

### 보류 평가

- 분할 규칙은 `parity/recon/split.toml`에 seed와 함께 고정한다.
  - 보간 보류. 띠마다 8장에 1장.
  - 외삽 보류. 프로필마다 띠 하나 전체와 고리 고도 하나 전체(공개 데이터셋은 비행 하나 전체).
  - 기하 보류. RTK 검사점(공개 데이터셋은 독립 검사점).
- 보류 사진은 SfM, 조밀 재구성, 학습 어디에도 들어가지 않는다. 학습이 끝나 모델이 얼면, 보류 사진의 자세는 언 모델에 PnP로 따로 구한다(모델은 고치지 않는다). 그 자세에서 렌더한 영상과 실제 사진을 비교한다. RTK 자세와의 차이도 함께 적는다.
- 지표. 겉모습은 PSNR, SSIM, LPIPS. 기하는 검사점 수평·수직 RMSE, DSM 차이, 카메라 잔차, 충돌 메시와 센서 메시의 Hausdorff. 하늘과 움직이는 물체는 마스크로 뺀다.
- `heldout_never_in_training`이 모든 벤치마크 실행에서 먼저 돈다. 하나라도 섞이면 그 실행은 무효다.

### 단위별 합격 시험

| 단위 | 시험 | parity 데이터 |
| --- | --- | --- |
| G4-33 | `compose_dedups_shared_points`, `quality_counts_union_of_profiles`, `terrain_follow_applies_to_every_profile`, `no_fixed_altitude_cap_in_profiles` | `parity/fixtures/world_capture/profiles_*.json`(합성 현장 셋) |
| G4-34 | `reshoot_never_uploads_without_approval`, `target_in_prohibited_airspace_dropped_with_reason`, `every_kept_target_passes_upload_checks`, `above_default_ceiling_needs_approval_number` | `world-api/tests/fixtures/reshoot-minimal.json`, 127.0.0.1 가짜 V-World |
| G6-18 | `capture_join_interpolates_pose`, `rtk_float_lowers_pose_confidence`, `captures_round_trip_in_archive` | `record-api/tests/fixtures/minimal.simisortie` |
| G6-19 | `geometry_stage_finds_missing_trigger_strip`, `sfm_stage_flags_unregistered_images`, `selection_respects_every_budget`, `same_input_same_request` | 합성 소티, `capture-quality/tests/fixtures/colmap_sparse_min/` |
| G6-20 | `cpu_only_analysis_completes_within_budget`, `falls_back_to_geometry_when_over_budget`, `field_reshoot_same_visit` | 120장 축소 소티(GPU 없는 CI), SITL 월드 캡처 소티 하나(트리거 띠 하나 끊음) |
| G6-21 | `onnx_export_matches_pytorch_scores`, `predictor_skipped_without_gpu`, `predictor_gain_on_heldout_rounds`(측정) | `public_pistachio_oblique`에서 띠 하나 뺀 판 |
| S2-07 | `registered_ratio ≥ 0.95`, 카메라 잔차 중앙값 0.1 m 이하 | `survey_archive_01`, `public_eurosdr_rpas` |
| S2-15 | `gcs_profile_terrain_is_egm2008`, `licenses_list_covers_every_engine_in_chain`, `world_package_to_gcs` | `world-api/tests/fixtures/minimal.simiworld` |
| S2-17·S2-18 | `preview_has_no_gaussian`, `preview_table_shared_with_capture_quality`, `fallback_runs_only_after_gate_failure`, `entry_without_benchmark_not_in_default_chain` | 단위 시험 |
| S2-19 | `grut_adapts_to_detected_vram`, `grut_vs_gsplat_heldout_psnr` | `public_pistachio_oblique` |
| S2-20 | `collision_within_epsilon_of_sensor_mesh`, `collision_tiles_watertight`, `texture_mesh_has_no_untextured_faces_in_covered_area` | `public_eurosdr_rpas` |
| S2-21 | `layers_share_one_alignment`, `egm2008_and_kngeoid18_conversions_match_reference` | 공개 검사점 |
| S2-22~S2-30 | 위 큰 월드 표의 시험 이름, `vram_constrained_budget_completes`(합격), `full_reference_job_completes_on_8gb`(측정, 비합격) | 축소판은 `public_pistachio_oblique`, 큰 규모는 `public_eurosdr_rpas` 주간, 현장이 정해진 뒤 `reference_site_v1` |
| S2-31·S2-32 | `studio_uses_capture_quality_unchanged`, `round_stops_when_gain_below_threshold`, `reshoot_round_trip` | `survey_archive_01`에서 띠 하나 뺀 판 |
| S2-33 | `split_is_deterministic`, `heldout_never_in_training`, `regression_flagged`, `doctor_refuses_dataset_on_9p_mount`, `doctor_refuses_benchmark_under_docker_desktop`. 같은 명령을 Ubuntu 네이티브와 WSL2에서 각각 | `split.toml`, `public_eurosdr_rpas` |
| S2-34 | `alt_sfm_only_on_gate_failure`, `gluemap_recovers_synthetic_repetitive_scene` | 합성 반복 무늬, `public_eurosdr_rpas` |
| S2-36 | `surface_candidate_runs_per_tile_within_budget`, `surface_candidate_beats_openmvs_or_not_admitted` | `public_eurosdr_rpas` |
| S6-09 | `fidelity_record_per_engine`, `isaac_gaussian_camera_fhd_fps` | 공개 데이터셋 보류 자세, 현장이 정해진 뒤 `reference_site_v1` |
| S2-16 Δ | 기존 셋 + `gazebo_world_from_uwp_only`, `benchmark_record_exists` | `reference_site_v1`(정해진 뒤), 그 전에는 `public_eurosdr_rpas` |

- 두 환경 운영. 주간 벤치마크는 검증 기계가 그 주에 쓰는 환경에서 돈다. 다른 환경은 `containers/*`나 S2-33을 고치는 PR과 릴리스 전마다 한 번 돈다. 기록은 환경별로 따로 쌓는다.

## 9. 승인되면 바뀌는 단위 수와 미결 질문

### 단위 수

| 계획 | 지금 | 승인 뒤 | 늘어난 단위 |
| --- | --- | --- | --- |
| GCS | `main` 125, PR #80 합친 뒤 142 | 149(PR #80 포함), PR #80이 빠지면 132 | G4-33, G4-34, G4-35, G6-18, G6-19, G6-20, G6-21 (7) |
| Studio | 98 | 120 | S2-17~S2-36 (20), S6-08, S6-09 (2) |

- 다시 쓴 단위(G4-06, G4-08, G6-11, S2-01, S2-04, S2-05, S2-06, S2-07, S2-09, S2-10, S2-15, S2-16, S6-04)는 수가 바뀌지 않는다. G4-21, G4-22의 고도 상한 변경은 별도 docs PR이다.
- S2-35는 R&D 트랙이라 Studio 끝 정의에 넣지 않는다. 숫자에는 넣었다.
- `python parity/check_plan_coverage.py`는 계획 PR에서 새 단위를 새 기능 행에 넣어야 통과한다.

### 미결 질문 (사용자 결정)

없음. 기준 현장은 `kr_skku_library`로 정했고, 정확도·전체 규모용 `reference_site_v1`은 항우연 첫 실제 촬영에서 지정한다.
