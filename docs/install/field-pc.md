# 현장 PC와 현장 분석

현장 GCS는 월드 캡처 소티가 착륙하면 그 사진을 받아 촬영 품질을 분석한다(REC-29, G6-20). 분석은 기록된 자세로 덮임을 재는 `geometry`, 판 고정한 COLMAP으로 사진을 정합하는 `preview_sfm`, 예측기를 섞는 `predictor` 순서로 돈다. 결과는 재촬영 요청이 되어 운용자 승인을 기다린다(MIS-48, G4-34).

## 기계 표

| 기계 | COLMAP 판 | 긴 변 | 매칭 이웃 | 예측기 | 자식 메모리 한도 |
|---|---|---|---|---|---|
| 기준 기계. NVIDIA GPU VRAM 4 GiB 이상(현장 팀은 RTX 4060 노트북 8 GB, RAM 32 GB) | CUDA 판 | 1600 px | 30 | 돈다(G6-21) | RAM의 절반, 많아야 16 GiB |
| GPU 없는 기계, 또는 VRAM 4 GiB 미만 | CPU 판 | 1000 px | 15 | 건너뛴다(`predictor_unavailable`) | RAM의 절반, 많아야 16 GiB |
| 다른 기체가 날 수 있을 때 운용자가 직접 시작한 분석. 코어 절반, 낮은 우선순위 | CPU 판 | 1000 px | 15 | 건너뛴다(`predictor_skipped_throttled`) | RAM의 4분의 1, 많아야 8 GiB |

- 매개변수는 `crates/capture-quality/preview@1.toml`이 정한다. Studio의 Preview도 같은 표를 쓴다.
- GPU는 시작할 때 `nvidia-smi`로 한 번 찾는다. 메모리가 가장 큰 NVIDIA GPU를 고른다. `nvidia-smi`가 없으면 GPU 없는 기계다.
- 자식 프로세스의 GPU 메모리는 재지 않는다. 그래서 분석 기록의 `peak_vram_bytes`는 늘 `null`이다. 0은 쓰지 않는다.
- 다른 기체가 날 수 있으면 자동 분석은 미룬다. 운용자가 직접 시작한 분석은 위 표의 셋째 줄로 돌고 감사 기록 `records.field_analysis_throttle`이 남는다(부록 B `FieldAnalysis`).

## COLMAP 설치

- 설치본은 COLMAP 4.0.4의 두 판을 싣는다. CUDA 판은 `<설치 폴더>/tools/colmap/cuda/`, CPU 판은 `<설치 폴더>/tools/colmap/cpu/`에 둔다. 실행 파일은 각 폴더의 `bin/colmap.exe`다.
- 판과 sha256은 `deploy/windows/colmap.version`에 고정한다. `simi-gcs`는 매번 실행 전에 실행 파일의 sha256을 이 줄과 맞춰 본다. 다르면 그 판을 실행하지 않는다.
- 받는 곳은 COLMAP 4.0.4 릴리스의 `colmap-x64-windows-cuda.zip`과 `colmap-x64-windows-nocuda.zip`이다. 압축 파일의 sha256도 같은 파일에 적었다.
- COLMAP이 없거나 고정한 판이 아니면 분석은 `geometry`만으로 계획하고 그 사실을 `colmap_missing` 또는 `colmap_mismatch` 메모로 남긴다.
- 작업 파일은 `var/field-analysis/<분석 id>/`에 둔다. 소티 보관소 밖이다. 분석이 끝나면 지우고, GCS가 시작할 때 남은 것을 모두 지운다.

## 예측기 설치

- 예측기는 OpenFlyScan 품질 머리와 공개 기본 Pi3X를 ONNX로 내보낸 세 모델을 도우미 `simi-predictor.exe`가 돌리는 것이다(G6-21). 설치본은 `<설치 폴더>/tools/predictor/`에 도우미와 `onnxruntime*.dll`을 두고, `models/`에 `backbone.onnx`, `dino.onnx`, `head.onnx`를 둔다.
- ONNX Runtime 판과 DLL sha256, 함께 두는 CUDA 12와 cuDNN 9 DLL 이름은 `deploy/windows/predictor.version`에 고정한다. 모델 sha256은 `crates/capture-quality/predictor@1.toml`에만 둔다. 도우미는 실행마다 세 모델을 이 값과 맞춰 본다. 다르면 돌리지 않고 `predictor_model_mismatch`를 남긴다.
- 도우미는 CUDA 실행기 하나로만 돈다. CPU로 넘기는 길은 막혀 있다. CUDA를 쓸 수 없으면 `predictor_unavailable`로 끝난다.
- 도우미가 없으면 분석은 예측기 없이 돈다. 시작 기록에 그 사실이 한 줄 남는다.
- Pi3X 가중치는 CC BY-NC 4.0이다. 출처와 사용 조건은 `apps/simi-predictor/NOTICE`에 적었다.

## 예측기 실행

- 예측기는 꺼진 채로 나간다. 공개 기본 Pi3X에서 돌린 머리는 띠 하나를 뺀 판에서 이득을 보이지 못했다(G6-21). 켜려면 설정 창의 `map.field_analysis.predictor`를 켠다.
- 켜면 예측기는 GPU가 있는 기계에서 `geometry` 뒤에 돈다. `preview_sfm`이 돌았으면 그 뒤에 돈다. `preview_sfm`이 건너뛰거나 실패해도 돈다.
- 해상도 사다리는 `predictor@1.toml`의 `levels`다. 시작할 때 `nvidia-smi`로 빈 GPU 메모리를 읽고, 들어가는 가장 큰 단부터 돈다. 큰 단이 들어가지 않아 낮췄으면 `predictor_reduced_resolution`을 남긴다. 메모리가 모자라 실패하면 다음 단으로 다시 돈다. 마지막 단도 모자라면 `predictor_over_memory`다.
- 빈 메모리가 마지막 단보다 적거나 읽을 수 없으면 돌리지 않는다(`predictor_low_vram`).
- 시간 예산에서 `preview_sfm`은 예측기 몫(사진 수 × 단의 `s_per_photo`)을 먼저 떼고 맞춘다. 남은 시간이 예측기 몫보다 적으면 돌리지 않는다(`predictor_over_budget`).
- 도우미도 COLMAP과 같은 자식 프로세스 고리로 돈다. 다른 기체가 날 수 있게 되면 다음 점검(2초마다)에서 도우미를 끝낸다. 자동 분석은 미루었다가 그 단부터 다시 돌고, 운용자가 직접 시작한 분석은 `predictor_skipped_throttled`를 남긴다(부록 B `FieldAnalysis`).
- 도우미는 `var/field-analysis/<분석 id>/predictor/`에 요청과 결과만 쓴다. 소티 보관소에는 쓰지 않는다.
- 점수는 칸마다 0과 1 사이이고 `weights@1.toml`의 `predictor` 비중으로 품질 지도에 섞인다. 점수가 하나도 없으면 섞지 않고 `predictor_no_scores`를 남긴다.

## 시스템 점검

| 코드 | 상태 | 뜻 |
|---|---|---|
| `field_analysis_gpu` | 정상 | CUDA 판이 `params.name` GPU(`params.vram_bytes`)에서 돈다 |
| `field_analysis_cpu_only` | 경고 | 쓸 GPU가 없어 CPU 판으로 돈다 |
| `colmap_missing` | 경고 | COLMAP 판 하나가 설치되지 않았다 |
| `colmap_mismatch` | 경고 | COLMAP 판 하나가 고정한 판이 아니다 |

## 설정

설정 창의 지도 구역(`map`) 아래 `field_analysis`에 둔다. 저장한 바꿈은 10초 안에 분석기에 닿는다.

| 칸 | 기본값 | 범위 | 뜻 |
|---|---|---|---|
| `auto` | 켬 | | 월드 캡처 소티가 착륙하면 분석한다 |
| `time_budget_s` | 600 | 60~3600 | 분석 하나가 쓸 수 있는 시간, 초. 사진 받기와 미룬 시간은 세지 않는다 |
| `predictor` | 끔 | | GPU 기계에서 예측기를 돌린다. 끄면 `predictor_disabled`를 남기고 건너뛴다 |
| `reshoot.max_images` | 200 | 1 이상 | 재촬영 요청 한 비행의 사진 수 |
| `reshoot.max_path_m` | 3000 | 0 초과 | 재촬영 비행 거리, m |
| `reshoot.max_time_s` | 600 | 0 초과 | 재촬영 비행 시간, 초 |
| `reshoot.alt_agl_m` | [20, 120] | 낮은 쪽 5~500, 높은 쪽은 낮은 쪽부터 20000 | 지면 위 비행 높이, m |
