## 배포·탑재 AI

- 범위: 탑재 AI 모델 등록부, 작업 프로필, AI 배포(롤아웃·job·되돌리기), 기체 AI 상태, 전송 리스너, 드론 SW 라이브러리, 드론 SW 원격 업데이트(OTA).
- 기존 API: `/api/v1/ai/*`(탐지 WS `/api/v1/ai/detections/stream`은 ops 담당), `/api/v1/drone-releases*`, `/api/v1/vehicle-software*`. OpenAPI에 없는 전송 리스너(8010) 받기 경로 셋을 HOOK으로 함께 다룬다.
- 같은 묶음의 설정 API(`/api/v1/settings/ai*`, `/api/v1/settings/drone-release-keys*`)는 plt 담당이다. 여기서는 참조만 한다.
- 영역: 플릿(fleet). crate는 `fleet-models`(모델 등록부·ONNX 메타데이터 읽기), `fleet-deploy`(job·rollout·ticket 공통 엔진, 드론 SW 라이브러리, AI 상태), `fleet-config`(작업 프로필 저장·할당, 설정 Push), `fleet-agent`(전송 리스너).

### 모델 라이브러리

#### DEP-01 모델 올리기와 등록 검사
- 제품·위치: GCS > AI > 모델 > 모델 추가, 영역 crate `fleet-models`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: `.dxmodel`·`.onnx`를 옥텟 스트림으로 올리면 202와 `import_id`를 준다. 자식 프로세스가 파일·구조·GCS 시험 추론을 검사하고, `.onnx`는 출력 형식·클래스·전처리를 받아 다시 검사한 뒤 확정한다. 등록된 버전도 다시 검사할 수 있다. API `POST /ai/models`, `GET|DELETE /ai/models/imports/{import_id}`, `POST …/imports/{import_id}/recheck`, `POST …/imports/{import_id}/confirm`, `POST /ai/models/{digest}/recheck`. 화면 `frontend/src/ai/AddModelDialog.tsx`, `ai/models/OnnxImportSettingsStep.tsx`.
- 문제:
  - 등록 작업은 프로세스 메모리에만 있다. GCS가 재기동하면 검사 중이던 작업과 설정 대기 초안이 말없이 사라진다(코드: `backend/model_registry/model_import_jobs.py` `self._jobs`)(원칙: PRODUCT.md 3 상태는 정직하게).
  - `.dxmodel`과 `.onnx`만 받는다. 회사가 쓰는 PyTorch, TensorRT, TFLite, OpenVINO 모델은 올릴 수 없다.
  - "저장소 없음"이면 501 `storage_disabled`로 등록 자체를 막는 이중 모드가 있다(코드: `backend/api/routers/ai_models.py` `upload_model`).
- 결정(사용자, 2026-12-08): 모델은 회사가 사내에서 시험한 뒤에만 올린다. 낯선 사람이 만든 파일이 들어오지 않으므로 적대적 파일 대비(샌드박스 자식, zip 방어, 옛 등록 검사 그대로 옮기기)는 하지 않는다. 대신 일반 모델 형식을 받고 검사는 최소로 한다.
- 개선:
  - 받는 형식은 `.onnx`, `.pt`·`.pth`(PyTorch), `.engine`·`.plan`(TensorRT), `.tflite`, `.blob`(OpenVINO), `.dxmodel`이다. 확장자로 형식을 정하고, 서명 바이트가 있는 형식은 앞 바이트를 맞춰 본다. 모르는 확장자는 거절한다.
  - 올리기는 한 번의 multipart 요청으로 끝난다. 이름, 버전, 라벨, 메모는 같은 양식의 선택 칸이다. 비동기 등록 작업, 다시 검사, 설정 대기 초안은 없다.
  - 검사는 관리자 권한, 크기 상한(기본 4 GiB, 설정으로 바꾼다), sha256 계산뿐이다. 파일은 임시 이름으로 흘려 쓴 뒤 sha256 이름으로 바꿔 둔다. 같은 sha256을 다시 올리면 있던 모델을 돌려준다. 올리기마다 감사 행이 남는다.
  - 행마다 드론 런타임 지원 여부를 보인다. 지금 드론은 onnxruntime(TensorRT EP 포함)으로 ONNX를 돌리므로 ONNX와 `.dxmodel`만 지원이다(코드: 드론 `dxsky_ai/backends.py`).
  - 저장소는 늘 있으므로 `storage_disabled` 분기를 없앤다(폐기 이유: PostgreSQL 미설정 모드 전용).

#### DEP-02 모델 목록과 버전 상세
- 제품·위치: GCS > AI > 모델, 모델 상세, 영역 crate `fleet-models`
- 사용자: 운용자(읽기)
- 구분: 개선
- 우선순위: P0
- 현재: 릴리스를 `model_id`로 묶은 모델 목록(수명주기 상태, 승인 버전, 운용 대수, 등록 중 작업)과 모델 상세, 버전 상세(검증 기록, 파일 상태)를 보인다. 배포 마법사는 따로 평평한 릴리스 목록을 읽는다. API `GET /ai/model-families`, `GET /ai/model-families/{model_id}`, `GET /ai/models`, `GET /ai/models/{digest}`. 화면 `AiModelsScreen.tsx`, `AiModelFamilyDetailScreen.tsx`, `AiModelDetailScreen.tsx`, `api/ai_deploy_wizard_sources_api.ts`.
- 문제:
  - 같은 릴리스 집합을 두 목록 API가 다른 모양으로 낸다. 모델 화면은 `model-families`, 배포 마법사는 `models`를 읽는다(코드: `backend/api/routers/ai_model_families.py` `list_families`, `ai_models.py` `list_models`).
  - 두 목록 모두 "저장소 없음" 응답 모양(`storage: disabled`)을 따로 갖는다(코드: `ai_models.py` `storage_listing`).
- 결정(사용자, 2026-12-08): DEP-01과 같다. 모델 하나는 올린 파일 하나이고 sha256으로 가린다.
- 개선:
  - 목록 API 하나로 합친다. 행마다 형식, 크기, sha256, 원래 파일 이름, 올린 사람, 양식의 이름·버전·라벨·메모, 드론 런타임 지원 여부를 싣는다. 배포 마법사도 같은 API를 쓴다.
  - ONNX는 IR 판, opset, 입력과 출력의 이름·자료형·모양을 서버가 파일에서 읽어 싣는다. 읽지 못하면 "메타데이터 없음"으로 보인다. `.dxmodel`은 `manifest.json`과 `labels.txt`를 싣는다. 다른 형식은 파일 사실만 싣는다.
  - 모델 화면 주소는 모델 하나(`/ai/models/{sha256}`)다. 옛 주소 리다이렉트(`ModelDetailAddressRedirect.tsx`)는 필요 없다.

#### DEP-03 기체 호환성 판정
- 제품·위치: GCS > AI > 모델 상세 > 호환 기체, 영역 crate `fleet-models`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 릴리스 하나에 대해 등록된 기체마다 호환 상태(`ACTIVE`·`INSTALLED`·`AVAILABLE`·`BUILD_REQUIRED` 등), 백엔드, 슬롯, 대안, 시뮬 여부를 낸다. API `GET /ai/models/{digest}/compatibility`, `GET /ai/model-families/{model_id}/compatible-vehicles`. 화면 `api/ai_models_api.ts`, `api/ai_model_families_api.ts`.
- 문제:
  - 같은 판정을 두 API가 다르게 낸다. 하나는 페어링 기체에 최대 2초 다시 묻고, 다른 하나는 캐시만 쓴다. 같은 기체가 화면에 따라 다른 판정으로 보일 수 있다(코드: `ai_models.py` `model_compatibility` `REFRESH_TIMEOUT_S`, `ai_model_families.py` `compatible_vehicles`).
- 개선:
  - API 하나로 합치고 `refresh` 인자를 명시한다. 행마다 `observed_at`, `stale`, 다시 묻기 결과(닿음·못 닿음·시간 초과)를 싣는다(원칙: PRODUCT.md 3).
  - 판정 함수(`judge_compatibility`)는 순수 함수로 옮기고 Python 결과를 fixture로 떠서 비교한다(시험: `tests/model_registry/test_model_compatibility.py`)(구조: 동등성 확인 Python fixture).

#### DEP-04 모델 승인·철회·검증 기록
- 제품·위치: GCS > AI > 모델 상세 > 승인, 영역 crate `fleet-models`
- 사용자: 관리자(쓰기), 운용자(읽기)
- 구분: 유지
- 우선순위: P0
- 현재: 승인 화면 정보(검사 요약, GCS 시험, 경고, 버튼 가능 여부, 그 순간 사실에서 만든 `approval_token`)를 주고, 토큰을 되돌려 보내야 승인된다. 예외 승인은 사유 최소 길이와 확인 체크가 필요하다. 철회 전에 운용 대수·대기 job·예약 작업 수를 미리 보인다. 사람이 적는 벤치·현장 기록을 증빙으로 남긴다. API `GET /ai/models/{digest}/approval`, `GET …/revoke-preview`, `POST …/approve`, `POST …/revoke`, `POST …/validations`. 화면 `ModelApprovalPanel.tsx`, `use_ai_model_approval.ts`.
- 문제:
  - 운용 대수 등 숫자는 조립 루트가 `fleet_facts`를 넣지 않으면 `null`이 된다. 선택 의존이라 빠뜨려도 조용하다(코드: `backend/api/routers/ai_model_approval.py` `create_ai_model_approval_router` 설명).
- 개선:
  - Studio AI 시뮬 검증(STU-54)의 서명된 검증 기록 파일을 증빙으로 들여온다. 같은 digest인지, 서명이 맞는지 확인하고, 충실도 조합과 조건별 지표를 승인 화면에 그대로 보인다. 시뮬 증빙은 시뮬이라고 표시하고 현장 기록과 섞지 않는다
  - 플릿 사실 조회를 필수 의존으로 받는다. 빠지면 빌드가 안 된다(구조: 영역 사이의 공개 인터페이스).
  - 토큰 비교와 저장 조건 재검사, 철회 시 전환 전 job 취소와 전환 뒤 job의 되돌리기 권장 표시는 그대로 둔다(시험: `tests/model_registry/test_model_approval_transitions.py`, `test_model_exception_approval.py`)(원칙: PRODUCT.md 2).

#### DEP-05 모델 보관·삭제
- 제품·위치: GCS > AI > 모델 상세 > 버전 메뉴, 영역 crate `fleet-models`
- 사용자: 관리자
- 구분: 유지
- 우선순위: P0
- 현재: 보관은 새 배포 목록에서만 빼고 깔린 기체는 그대로 돈다. 삭제는 그 버전을 슬롯에 가진 기체가 있으면 409 `release_in_use`(기체 번호 포함), 배포 중이면 409다. 파일 삭제는 미뤄질 수 있다. API `POST /ai/models/{digest}/archive`, `DELETE /ai/models/{digest}`. 화면 `ai/models/ModelVersionDialogs.tsx`.
- 문제: 없음
- 개선: 그대로. blob을 여러 버전이 나눠 쓰는 경우의 정리 규칙을 옮긴다(시험: `tests/model_registry/test_shared_blob_races.py`, `test_model_artifact_housekeeping.py`).

#### DEP-06 모델 패키지 내려받기
- 제품·위치: GCS > AI > 버전 상세 > 내려받기, 영역 crate `fleet-models`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P1
- 현재: 브라우저가 5분짜리 티켓 URL을 받아 세션 밖에서 `.dxmodel`을 내려받는다. 세션 인증 직접 경로도 있다. API `GET /ai/models/{digest}/package`, `POST …/package/download-ticket`, `GET /ai/model-downloads/{ticket}`. 화면 `api/ai_models_api.ts`.
- 문제:
  - 직접 경로 `GET …/package`는 화면 호출자가 없다(코드: `frontend/src/` 검색 결과 `download-ticket`만 사용).
  - 티켓은 로그인이 Bearer 토큰이라 링크 클릭에 인증이 안 붙어서 생긴 우회다(코드: `ai_models.py` `package_download_ticket`).
- 개선:
  - 경로를 하나만 남긴다. plt가 정하는 세션 방식이 같은 출처 쿠키로 일반 GET에 붙으면 세션 GET 하나로 끝내고 티켓 장부를 없앤다. 아니면 티켓 경로만 남기고 직접 경로를 없앤다.
  - 끊긴 전송 감지(`DisconnectAwareFileResponse`)와 파일 없음 404는 그대로 둔다.

### 작업 프로필

#### DEP-07 작업 프로필 편집과 리비전
- 제품·위치: GCS > AI > 프로필, 프로필 편집, 영역 crate `fleet-config`
- 사용자: 관리자(쓰기), 운용자(읽기)
- 구분: 개선
- 우선순위: P0
- 현재: 클래스, 신뢰도 기준, 관심 영역(ROI), 표적 추적 항목을 담은 프로필을 만들고 고친다. 본문이 바뀔 때만 새 리비전(불변 행)을 만들고, 화면이 연 리비전과 최신이 다르면 409다. 삭제는 soft delete이고 할당된 프로필은 409다. API `GET|POST /ai/task-profiles`, `GET|PUT|DELETE /ai/task-profiles/{profile_id}`, `GET …/{profile_id}/revisions`. 화면 `AiTaskProfilesScreen.tsx`, `task_profiles/AiTaskProfileEditScreen.tsx`, `task_profiles/RoiRegionEditor.tsx`.
- 문제:
  - 프로필 본문이 `dict[str, Any]`로 들어와 서비스 안에서 검사하고, 화면은 같은 규칙을 따로 손으로 짰다(코드: `backend/api/routers/ai_task_profiles.py` `TaskProfileBodyIn.body`, `frontend/src/ai/task_profile_body_rules.ts`).
- 개선:
  - 본문을 Rust 타입(클래스 목록, 기준, ROI 다각형, 추적 설정)으로 정하고 TS 타입을 생성한다. 화면 규칙 파일은 생성 타입과 서버 오류 코드로 바꾼다(구조: 기술 스택 API 계약).
  - 모델 라벨에 없는 클래스는 `unknown_classes`(어떤 클래스인지 함께)로 막는 규칙을 그대로 둔다(시험: `tests/fleet/test_ai_task_profile_service.py`).

#### DEP-08 관심 영역 미리보기 영상
- 제품·위치: GCS > AI > 프로필 편집 > ROI 편집, 영역 crate `fleet-config`
- 사용자: 관리자
- 구분: 유지
- 우선순위: P1
- 현재: 그 프로필을 쓰거나 할당된 기체 중 지금 영상이 나오는 첫 기체의 WHEP 주소를 준다. 화면이 그 영상 위에 ROI를 그린다. API `GET /ai/task-profiles/{profile_id}/preview-source`. 화면 `task_profiles/RoiPreviewFrame.tsx`.
- 문제:
  - 영상 목록은 운용 영역(영상 제어면) 사실인데 프로필 서비스가 직접 받는다(코드: `backend/fleet/ai_task_profiles/ai_task_profile_service.py` `preview_source` `_live_video`).
- 개선: 운용은 플릿을 모르므로 이 조립은 `apps/simi-gcs` 조립 코드에서 한다. 영상 목록은 `ops-api`로 읽는다(구조: 영역 사이의 공개 인터페이스).

#### DEP-09 기체별 프로필 할당
- 제품·위치: GCS > 기체 관리 > 기체 설정 > AI 칸, GCS > AI > 프로필 > 사용 현황, 영역 crate `fleet-config`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 기체×워크로드별로 프로필을 할당하거나 푼다. 할당은 원하는 상태(desired)만 바꾸고, 기체로 보내는 일은 프로필 변경 작업(DEP-10의 `profile_change`)이나 설정 Push가 한다. API `GET /ai/task-profile-assignments`, `PUT /ai/vehicles/{sysid}/task-profile`. 화면 `ai/VehicleAiSetupPanel.tsx`, `task_profiles/ProfileUsageCard.tsx`.
- 문제:
  - 할당만 저장되고 기체에는 안 가는데 화면이 그 자리에서 보낼 수 없었다(이슈 #603).
  - 보낸 뒤에도 기체가 옛 구성으로 돌아 "구성 불일치"가 남은 사례가 있다(이슈 #604).
  - 저장만 하는 길과 보내는 길이 나뉘어 있어 "할당됐지만 안 간" 상태가 생긴다.
- 개선:
  - 할당 변경은 곧바로 그 기체 한 대짜리 프로필 변경 작업을 만든다. 저장만 하는 길을 없앤다.
  - 화면은 "기체: 리비전 N, 할당: 리비전 M"을 나란히 보이고, 다르면 그 자리에 "기체에 적용" 버튼과 진행·실패 사유를 둔다(이슈 #603)(원칙: PRODUCT.md 1).
  - 60초 안에 기체 보고 리비전이 목표와 같아지지 않으면 `profile_not_applied`로 실패를 보인다. 이 규칙을 유지한다.
- 안전: 부록 B(AI 작업 프로필 적용). 바뀐 경로가 모두 `ai.`일 때만 비행 중 적용을 허용하는 예외를 그대로 둔다.

### AI 배포

#### DEP-10 배포 마법사(미리보기와 실행)
- 제품·위치: GCS > AI > 배포, 영역 crate `fleet-deploy`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 모델(또는 프로필만), 프로필 방식, 대상 기체, 적용 시점(`when_ready`·`install_only`), 전략(`all_at_once`·`canary`·`manual_batches`), 동시 수, 실패 상한, 대역폭, 예약 시각을 받아 미리보기한다. 대상을 배포 가능·준비 필요·이미 적용·제외로 나누고 600초짜리 `plan_id`를 준다. 실행은 그 plan을 승인 판정부터 다시 보고 돌린다. 기체 한 대 장착도 한 대짜리 작업이다. 도우미 승인 카드도 같은 두 API를 쓴다. API `POST /ai/rollouts/preview`, `POST /ai/rollouts`. 화면 `AiDeployScreen.tsx`, `deploy_wizard/*`, `assistant/assistant_card_routes.ts`.
- 문제:
  - 요청 16개 필드와 응답을 화면이 손으로 변환한다(코드: `frontend/src/api/ai_rollouts_api.ts` `wizardPreviewRequestToWire`, `wizardPreviewFromWire`).
  - 시뮬 기체 첫 배포가 영상이 들어오는데도 사전 점검 `video_unavailable`로 실패한 사례가 있다. 사유가 실제 원인을 가리키지 않았다(이슈 #452)(원칙: PRODUCT.md 3).
- 개선:
  - 요청·응답과 거름 사유를 Rust 타입과 닫힌 enum으로 정하고 TS 클라이언트를 생성한다(구조: 기술 스택 API 계약).
  - 미리보기와 실행은 DEP-23 공통 엔진의 `preview`/`run`을 쓴다. OTA(DEP-22)도 같은 마법사 틀을 쓴다.
  - 기체가 낸 사전 점검 사유는 낱말과 진단 문장을 그대로 보이고, 시뮬 기체면 "시뮬 카메라 영상 확인"처럼 시뮬에 맞는 할 일을 붙인다(이슈 #452).
  - 미리보기 거름 순서(받기 주소 → sysid 불일치 → 도는 job → `armed_state_unknown` → 무장·낡은 표본 → 저장 공간 → 승인 → 호환성)는 그대로 둔다(시험: `tests/fleet/test_ai_rollout_redesign.py`, `test_ai_deployment_service.py`). `armed_state_unknown`과 무장 기체는 빼지 않는다. 내려받기와 준비까지 하고 활성화만 착륙 뒤로 보류한다(부록 B 결정 1).
- 안전: 부록 B(AI 모델 활성화 `AiActivate`, `armed_state_unknown` 포함).

#### DEP-11 배포 초안
- 제품·위치: GCS > AI > 배포(이어 쓰기), GCS > AI > 작업 상세 > 남은 기체로 다시 배포, 영역 crate `fleet-deploy`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P1
- 현재: 사용자마다 배포 초안 하나를 서버에 저장한다. 끝난 작업의 중지·실패·건너뛴 기체로 초안을 덮어쓸 수 있다. API `GET|PUT|DELETE /ai/rollout-draft`, `POST /ai/rollouts/{rollout_id}/remaining-draft`. 화면 `deploy_wizard/deploy_wizard_state.ts`, `use_ai_deploy.ts`.
- 문제:
  - `PUT` 본문이 형식 없는 `dict`라 OpenAPI에 모양이 없고 서버가 `invalid_rollout_draft`로만 거른다(코드: `backend/api/routers/ai_deploy.py` `put_draft`).
- 개선:
  - 초안을 미리보기 요청과 같은 타입(모든 필드 선택)으로 정한다.
  - 초안을 작업 종류(AI 배포, 프로필 변경, OTA)별로 하나씩 둔다. OTA도 "남은 기체로 다시"를 쓸 수 있다(DEP-22).

#### DEP-12 작업 목록과 진행 제어
- 제품·위치: GCS > AI > 작업, 작업 상세, 영역 crate `fleet-deploy`
- 사용자: 운용자(읽기), 관리자(제어)
- 구분: 개선
- 우선순위: P0
- 현재: 작업 목록(검색, 종류, 기간)과 작업 상세(기체별 job 표, 단계, 멈춤 사유)를 보인다. 작업을 멈추고, 수동 단계나 카나리 멈춤에서 다음 단계를 열고, 실패한 기체 한 대를 같은 작업에서 다시 보낸다. 작업 상태 7개는 저장하지 않고 job에서 파생한다. API `GET /ai/rollouts`, `GET /ai/rollouts/{rollout_id}`, `POST …/cancel`, `POST …/resume`, `POST …/vehicles/{sysid}/retry`. 화면 `AiJobsScreen.tsx`, `jobs/AiJobDetailScreen.tsx`, `jobs/RolloutVehicleTable.tsx`.
- 문제:
  - 진행 중 3초, 평소 15초로 폴링한다(코드: `frontend/src/ai/use_ai_deploy.ts` `ROLLOUT_ACTIVE_POLL_MS`).
  - AI 작업과 OTA 실행이 다른 화면, 다른 API, 다른 상태 어휘를 쓴다(코드: `backend/fleet/ai_deployment/`, `backend/fleet/software_deployment/`)(구조: 영역과 소유 데이터 `fleet-deploy`).
- 개선:
  - 작업 목록 하나에 AI 배포, 되돌리기, 프로필 변경, 드론 SW 업데이트를 함께 싣고 종류 필터로 나눈다. 작업 상세 틀도 하나다.
  - 진행은 DEP-25 구독으로 받는다.
  - 카나리 규칙(첫 단계 커밋 뒤 `canary_hold_s` 동안 `normal`이어야 다음 단계)과 실패 상한 멈춤은 그대로 둔다(시험: `tests/fleet/test_ai_rollout_waves.py`).

#### DEP-13 job 조회와 개별 제어
- 제품·위치: GCS > AI > 작업 상세 > 기체 행, GCS > AI > 기체 AI 상세 > 작업 탭, 영역 crate `fleet-deploy`
- 사용자: 운용자(읽기), 관리자(제어)
- 구분: 개선
- 우선순위: P0
- 현재: job은 기체 하나·워크로드 하나의 실행 단위다. 목록(기체·상태로 거름)과 단건을 읽고, 설치만 한 job을 전환으로 보내고, 전환 전 job을 취소하고, 기체를 기다리지 않고 사유와 함께 강제로 닫는다. 취소는 의도로 기록하고 감시자가 기체에 닿을 때마다 이어 보낸다. API `GET /ai/jobs`, `GET /ai/jobs/{job_id}`, `POST …/activate`, `POST …/cancel`, `POST …/abandon`. 화면 `fleet_status/VehicleAiJobsTab.tsx`, `api/ai_rollouts_api.ts` `activateRolloutJob`.
- 문제:
  - 강제 종료, job 단위 취소, 단건 조회는 화면 호출자가 없다. 기체가 돌아오지 않으면 job을 닫을 길이 API 직접 호출이나 페어링 해제뿐이다(코드: `frontend/src/` 검색에 `/abandon`·`/jobs/{id}/cancel` 호출 없음)(시험: `tests/fleet/test_ai_deploy_cancel_and_abandon.py`)(원칙: PRODUCT.md 5 현장에서 혼자 끝남).
- 개선:
  - 작업 상세 기체 행에 "취소"(전환 전만)와 "기다리지 않고 닫기"(사유 입력 필수, 관리자)를 둔다. 닫기는 기체가 일정 시간 응답하지 않을 때 앞에 보인다.
  - 취소 결과(`pending`·`confirmed`·`too_late`·`unsent`)를 행에 그대로 보이고, `too_late`면 "취소 불가, 되돌리기 필요"와 DEP-14 버튼을 잇는다(원칙: PRODUCT.md 1).
  - 같은 동작을 OTA job에도 쓴다(DEP-23).

#### DEP-14 되돌리기
- 제품·위치: GCS > AI > 작업 상세 > 되돌리기, GCS > AI > 기체 AI 상세 > 이전 판으로, 영역 crate `fleet-deploy`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 작업 단위 되돌리기는 미리보기(되돌아갈 판 목록) 뒤 확정된 기체를 이전 판으로 보내는 새 작업(`kind: rollback`)을 만든다. 적용 시점은 `after_landing`·`when_ready` 둘이다. 기체 한 대 되돌리기는 따로 job을 바로 낸다. 보관 버전은 직전 하나다. API `GET /ai/rollouts/{rollout_id}/rollback-preview`, `POST /ai/rollouts/{rollout_id}/rollback`, `POST /ai/vehicles/{sysid}/rollback`. 화면 `jobs/RollbackRolloutDialog.tsx`, `api/ai_fleet_status_api.ts` `rollbackVehicleAi`.
- 문제:
  - 기체 한 대 되돌리기는 적용 시점을 받지 않고 다른 코드 길을 탄다. 작업 단위와 규칙이 다르다(코드: `ai_deploy.py` `RollbackIn`과 `RolloutRollbackIn`).
- 개선:
  - 기체 한 대 되돌리기도 한 대짜리 되돌리기 작업으로 만든다. 같은 미리보기, 같은 적용 시점 선택, 같은 작업 목록 기록을 쓴다.
  - `ai_rollback_deferred` 능력이 없는 기체는 `after_landing`처럼 붙잡는 규칙과 "즉시 적용" 없음 규칙을 그대로 둔다.
  - 결과(`committed`·`reverted`·`revert_failed`·`revert_pending`)를 비행 기록 사건 `ai_model`로 남기는 연동을 유지한다. 플릿은 ops-records를 모르므로 조립 코드에서 잇는다(시험: `tests/fleet/test_ai_deploy_outcome_events.py`)(구조: 영역 사이의 공개 인터페이스).
- 안전: 부록 B(AI 배포).

#### DEP-15 전송 리스너와 받기 경로
- 제품·위치: GCS > AI > 배포(리스너 배너), GCS > 기체 관리(OTA 사전 점검), 영역 crate `fleet-agent`(리스너), `fleet-deploy`(티켓)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 기체 에이전트가 모델 blob, AI 릴리스 묶음, 드론 SW 번들을 8010 TLS 전송 전용 리스너에서 job 티켓으로 받아 간다. 동시 상한 4, 넘치면 503과 `Retry-After: 5`. 화면은 리스너 상태(`ok`·`degraded`·`off`, 붙은 주소, 실패 주소)를 30초마다 본다. API `GET /ai/transfer-status`, HOOK `/api/v1/ai/transfer/blobs/{blob_sha256}`, `/api/v1/ai/transfer/releases/{release_file}`, `/api/v1/software/transfer/bundles/{bundle_sha256}`. 화면 `ai/TransferListenerBanner.tsx`, `api/ai_transfer_status_api.ts`.
- 문제:
  - AI 받기와 OTA 받기 라우터가 같은 코드(`_GrantedFile`, `_ticket`, `_answer`)를 복사해 갖는다(코드: `backend/api/routers/ai_transfer.py`, `software_transfer.py`).
  - 시뮬 컴패니언은 `host.docker.internal`로 같은 PC의 리스너에 닿는다고 가정한다(코드: `docs/core/contracts.md` 탑재 AI 원격 배포 절). Studio가 다른 PC에서 시뮬 기체를 붙이면 이 주소가 맞지 않는다(구조: 프로세스와 배포 "같은 PC든 다른 PC든").
- 개선:
  - 받기 문지기(티켓 검사, 동시 슬롯, 끊기면 슬롯 반환, Range 응답)를 `fleet-deploy`에 하나 두고 세 경로가 같이 쓴다. 드론이 쓰는 경로 문자열과 응답 모양은 바꾸지 않는다(구조: 드론 wire 계약)(시험: `tests/fleet/test_ai_transfer_gate.py`, `test_ai_transfer_range_serving.py`).
  - 시뮬 기체 받기 주소는 sim-api 연결 요청이 알려 준 시뮬 호스트 기준으로 정한다. 같은 PC면 지금처럼, 다른 PC면 운용망 광고 주소다. 리스너 상태에 "시뮬 호스트에서 닿는가"를 더한다.
  - 리스너 상태를 AI 배포 화면과 OTA 사전 점검이 함께 쓴다.

### 기체 AI 상태

#### DEP-16 편대 AI 상태와 요약
- 제품·위치: GCS > AI > 기체(첫 화면), GCS 사이드바 AI 배지, 영역 crate `fleet-deploy`
- 사용자: 운용자
- 구분: 유지
- 우선순위: P0
- 현재: GCS가 기체 사실에서 AI 상태 12개를 우선순위 9단계로 정한다(`no_response` → 진행 중 작업 → `runtime_error` → … → `normal`). 탭(주의 필요, 배포 중, 응답 없음, 정상, AI 꺼짐), 검색, 정렬로 편대 목록을 보이고 사이드바에 요약 수를 보인다. API `GET /ai/summary`, `GET /ai/fleet/status`. 화면 `fleet_status/FleetAiStatusScreen.tsx`, `AiSidebar.tsx`.
- 문제:
  - 요약 5초, 목록 4초 폴링(코드: `frontend/src/ai/fleet_status/use_fleet_ai_status.ts`).
- 개선:
  - 상태 판정 규칙(`derive_fleet_ai_status`)을 순수 함수로 옮기고 Python 결과 fixture로 비교한다(시험: `tests/fleet/test_fleet_ai_status_rules.py`).
  - 갱신은 DEP-25 구독으로 받는다.
  - 성능 저하 기준(fps, 지연 p95, 드롭률)은 plt 설정 AI 절에서 읽는 그대로 둔다.

#### DEP-17 기체 AI 상세와 관측
- 제품·위치: GCS > AI > 기체 AI 상세(개요·버전·작업·로그 탭), GCS > 운용 > 영상 카드 AI 칩, 영역 crate `fleet-deploy`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 기체 한 대의 파생 상태와 근거(런타임, 모델 슬롯, 지표, 프로필 리비전, 진행 중 작업)를 보인다. 원시 관측(능력 보고의 AI 블록)은 따로 읽고, `refresh=true`면 최대 2초 다시 묻는다. 영상 카드는 전체 기체 원시 관측 목록을 읽어 AI 칩을 정한다. API `GET /ai/vehicles/{sysid}/status`, `GET /ai/vehicles`, `GET /ai/vehicles/{sysid}`. 화면 `fleet_status/VehicleAiDetailScreen.tsx`, `VehicleAiOverviewTab.tsx`, `VehicleAiVersionsTab.tsx`, `video/ai_chip_state.ts`.
- 문제:
  - 한 기체의 AI 사실을 세 API가 겹쳐 낸다. 파생 상태와 원시 관측이 다른 시점 값을 보일 수 있다(코드: `backend/api/routers/ai_fleet_status.py` `vehicle_status`, `ai_models.py` `list_vehicle_ai`, `get_vehicle_ai`).
  - 운용 화면(영상 카드)이 플릿 API를 직접 읽는다(코드: `frontend/src/video/ai_chip_state.ts`).
- 개선:
  - 기체 AI 자원 하나로 합친다. 파생 상태, 근거, 원시 관측, `observed_at`, `stale`을 한 응답에 싣고, 다시 묻기는 별도 동작으로 결과(닿음·못 닿음·시간 초과·에이전트 구판)를 보인다(원칙: PRODUCT.md 3).
  - 영상 카드 AI 칩에 필요한 사실(AI 켜짐, 모델 이름, 상태)은 `apps/simi-gcs` 조립 코드가 운용 영상 카드 응답에 붙인다. ops는 fleet을 모른다(구조: 영역 사이의 공개 인터페이스).
  - 드론 새 필드가 없으면 값 없음으로 표시하고 차분으로 메우는 값은 "추정"으로 표시하는 옛 에이전트 관용을 유지한다.

#### DEP-18 기체 AI 로그
- 제품·위치: GCS > AI > 기체 AI 상세 > 로그 탭, 영역 crate `fleet-deploy`
- 사용자: 운용자
- 구분: 유지
- 우선순위: P1
- 현재: 기체 에이전트에서 AI 런타임 로그 끝 N줄(상한 있음)을 받아 보인다. `ai_logs` 능력이 없으면 막는다. API `GET /ai/vehicles/{sysid}/logs`. 화면 `fleet_status/VehicleAiLogsTab.tsx`.
- 문제: 없음
- 개선: 그대로. 못 닿음·에이전트 구판 사유를 생성 오류 코드로 낸다.

#### DEP-19 AI 켜기·끄기
- 제품·위치: GCS > AI > 기체 AI 상세, 영역 crate `fleet-deploy`
- 사용자: 운용자
- 구분: 유지
- 우선순위: P0
- 현재: 기체의 추론만 멈추거나 다시 켠다. 비행 중에도 허용하고 사유를 남길 수 있다. 환경 변수로 강제된 상태(`forced_by_env`)와 전달 상태를 돌려준다. API `PUT /ai/vehicles/{sysid}/ai-enabled`. 화면 `fleet_status/VehicleAiStatusCallout.tsx`, `api/ai_fleet_status_api.ts`.
- 문제: 없음
- 개선: 그대로. 전달 상태(`pending`·`applied`·`failed`)와 강제 상태를 화면에 숨기지 않는다(원칙: PRODUCT.md 3).

### 드론 SW(OTA)

#### DEP-20 드론 SW 라이브러리
- 제품·위치: GCS > 기체 관리 > 드론 SW 라이브러리, 영역 crate `fleet-deploy`
- 사용자: 관리자(쓰기), 운용자(읽기)
- 구분: 개선
- 우선순위: P0
- 현재: 서명된 드론 릴리스 번들(`.tar.xz`)을 올리면 manifest 두 항목만 풀어 모양과 서명을 등록 키로 확인하고 더한다. 설치기 동봉본은 읽기 전용으로 함께 보인다. 올린 판은 최근 3개만 남긴다. 같은 경로로 판의 시뮬 컴패니언 이미지 파일도 받는다(`added: sim_companion_image`). 판을 지우면 진행 중 업데이트가 쓰는 판은 409다. API `GET|POST /drone-releases`, `DELETE /drone-releases/{version}`. 화면 `fleet/drone_release_library_panel.tsx`, 서명 키는 `setup/drone_release_keys_card.tsx`(plt).
- 문제:
  - 시뮬 컴패니언 이미지(수 GB)가 현장 GCS의 드론 SW 라이브러리 업로드에 섞여 있다. 시뮬은 Studio 영역이다(코드: `backend/api/routers/drone_release_library.py` `upload_release`)(구조: 영역과 소유 데이터).
  - 설치본은 서명 판, 신뢰 키, 이미지 파일이 다 있어야 시뮬이 떠서 새 PC에서 사실상 못 썼다(이슈 #474).
  - 라이브러리 저장은 `entry.json` 파일 묶음이고 백업에 들어가지 않는다(코드: `docs/core/contracts.md` 드론 SW 라이브러리 절).
- 개선:
  - GCS 라이브러리는 드론 번들만 받는다. 시뮬 컴패니언 이미지는 Studio 시뮬 영역(stu 담당)이 받고, Studio는 드론 번들을 파일로 들여와 같은 서명 검사를 한다. `simi-dev`는 둘 다 담는다(구조: 제품 사이 파일 연동).
  - 항목 메타데이터는 SQLite 표, 번들 바이트는 파일로 둔다. 업로드 전 `Content-Length`와 디스크 여유 검사, `.partial` 정리, 서명 메시지 형식은 그대로 둔다(시험: `tests/fleet/test_drone_release_library.py`)(구조: 드론 wire 계약 release bundle 바이트 시험).
  - 백업 화면에 "드론 SW 라이브러리는 백업에 없음, 원본 번들을 따로 보관"을 보인다(원칙: PRODUCT.md 3).

#### DEP-21 기체 SW 판과 계약 호환 현황
- 제품·위치: GCS > 기체 관리 > 기체 목록·기체 상세 > 소프트웨어 카드, 영역 crate `fleet-deploy`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 기체마다 보고한 SW 판, 계약 호환 상태, 업데이트 가능 여부, 최근 업데이트 job 요약, 시뮬 여부를 보이고, 라이브러리의 가장 높은 호환 판을 함께 준다. API `GET /vehicle-software`. 화면 `fleet/drone_software_card.tsx`, `fleet/vehicle_software_display.tsx`.
- 문제:
  - GET이 부수 효과로 판을 아직 못 본 페어링 기체에 다시 묻는다(코드: `backend/api/routers/vehicle_software.py` `vehicle_software`, `backend/fleet/vehicle_software.py` `observe_unseen`).
  - 응답을 만들 때 동봉 번들을 읽는 블로킹 I/O가 있다(코드: `backend/fleet/vehicle_software.py` `overview`).
- 개선:
  - 판은 에이전트 능력 보고가 들어올 때 플릿 상태에 적고, GET은 읽기만 한다. 다시 묻기는 명시 동작으로 둔다.
  - 판 비교(앞머리 숫자 판, 못 비교하면 막지 않음)와 `update_available` 규칙은 그대로 둔다(시험: `tests/fleet/test_vehicle_software.py`).

#### DEP-22 드론 SW 원격 업데이트
- 제품·위치: GCS > 기체 관리 > 기체 상세 > 업데이트, 기체 목록 > 일괄 업데이트, 영역 crate `fleet-deploy`
- 사용자: 관리자(실행), 운용자(읽기)
- 구분: 개선
- 우선순위: P0
- 현재: 라이브러리의 한 판으로 기체들을 한 대씩 업데이트한다. 대상 하나라도 걸리면 전체를 거절하고(대상별 사유), 다음 기체로 갈 때 무장을 다시 보며, 첫 실패에서 멈춘다. 낮은 판은 `allow_downgrade` 확인이 있어야 한다. 실행 기록은 작업 저널 파일, 티켓은 메모리에 두고 재기동 뒤 같은 `request_id`와 새 티켓으로 다시 보낸다. API `POST|GET /vehicle-software/updates`, `GET …/updates/{run_id}`, `POST …/updates/{run_id}/cancel`. 화면 `fleet/vehicle_software_update.tsx`, `fleet/fleet_batch_update_dialog.tsx`.
- 문제:
  - AI 배포와 수명주기가 거의 같은데 별도 엔진, 별도 저장(작업 저널 파일 대 DB), 별도 화면이다(코드: `backend/fleet/software_deployment/software_update_service.py` `_runs`, `OperationJournal`)(구조: 영역과 소유 데이터 `fleet-deploy`)(근거: `docs/research/findings.md` fleet·드론 계약).
  - 단계 배포, 기체 한 대 재시도, 남은 기체로 다시 보내기가 없다. 한 대가 실패하면 실행 전체가 멈추고 남은 기체는 새로 시작해야 한다(코드: `software_update_run.py` `advance`).
  - 진행 중 3초 폴링(코드: `docs/core/contracts.md` OTA 화면 설명).
- 개선:
  - DEP-23 공통 엔진 위에 `kind: software`로 올린다. 실행 기록은 SQLite, 티켓은 지금처럼 원문을 저장하지 않고 해시만 둔다.
  - 기본 전략은 지금처럼 한 대씩, 첫 실패에서 멈춤으로 둔다. 선택으로 카나리(한 대 커밋 뒤 확인 시간)와 수동 단계를 연다. 기체 한 대 재시도와 남은 기체로 초안(DEP-11)을 더한다.
  - 시작은 모두 아니면 하나도 규칙을 유지한다(비행 SW라 부분 시작보다 안전이 앞선다)(원칙: PRODUCT.md 2).
  - 화면에 "이전 판으로 되돌리기"를 명시 동작으로 둔다. 서버에서는 `allow_downgrade` 확인을 거치는 같은 업데이트다(원칙: PRODUCT.md 4).
  - 진행은 DEP-25 구독으로 받는다.
- 안전: 부록 B(OTA). 시작 판정과 다음 기체 차례의 무장 재판정, 텔레메트리 낡음 거절(`telemetry_stale`), 요청의 `allow_armed: false`를 그대로 둔다. 기체 root의 무장 재검사는 드론 쪽이라 바꾸지 않는다.

### 신규

#### DEP-23 배포 공통 엔진(AI·OTA)
- 제품·위치: GCS > AI > 작업, GCS > 기체 관리 > 업데이트(엔진), 영역 crate `fleet-deploy`
- 사용자: 관리자
- 구분: 신규
- 우선순위: P0
- 현재: AI 배포(`backend/fleet/ai_deployment/`, 약 5천 줄, PostgreSQL)와 OTA(`backend/fleet/software_deployment/`, 약 1천 줄, 작업 저널)가 미리보기, job 상태 기계, 티켓 발급, 재발송, 재기동 복구, 무장 보류를 각자 갖는다. API 없음.
- 문제:
  - 같은 수명주기의 복제다(근거: `docs/research/findings.md` "AI 배포와 OTA의 작업 수명주기가 거의 복제다").
  - 무장 정보 원천이 없는 구성이면 AI 배포 단계 판정이 보류 없이 보낸다(코드: `backend/fleet/ai_deployment/ai_rollout_waves.py` `gate`의 `armed_of is None` 분기). 부록 B의 "모르면 거부"와 어긋날 수 있는 길이다.
- 개선:
  - `fleet-deploy`에 rollout(전략·단계·동시 수·실패 상한·예약), job(종류별 상태 기계), ticket(발급·해시 저장·재발송), 재기동 복구를 하나로 둔다. 종류는 `ai_model`, `ai_rollback`, `ai_profile`, `software`다. 종류별 차이(요청 본문, 기체 상태 어휘, 관찰 규칙)는 trait 구현 하나씩이다.
  - 기체마다 job 감시는 기체 actor 상태 변화(`watch`)를 받아 움직인다. 기체 하나가 느려도 다른 기체 감시를 막지 않는다(구조: 실시간 코어).
  - 무장 판정은 `ops-api::ArmedGuard`를 필수 의존으로 받는다. 무장 원천이 없는 구성은 만들 수 없게 한다. 모르면 보류한다(구조: 부록 B).
  - 드론으로 가는 요청 본문, 서명, 멱등 digest는 바이트 단위로 같게 둔다(시험: `tests/model_registry/vectors-ai.json`, `tests/fleet/test_ai_deploy_vectors.py`)(구조: 드론 wire 계약).
- 안전: 부록 B(AI 배포, AI 작업 프로필 적용, OTA).

#### DEP-24 배포·모델 데이터 이관
- 제품·위치: 없음
- 사용자: 관리자
- 구분: 폐기
- 우선순위: P2
- 현재: 모델 릴리스, 승인·검증 기록, 작업 프로필과 리비전·할당, 롤아웃·job, 다운로드 티켓 장부가 PostgreSQL에 있다. 모델 파일은 `model-artifacts`, 드론 번들은 `drone-releases` 폴더, OTA 실행은 작업 저널 파일이다. API 없음.
- 문제:
  - 새 GCS는 SQLite로 바뀐다. 이관이 없으면 승인한 모델과 프로필을 다시 등록·승인해야 하고, 기체에 깔린 모델의 승인 근거가 사라진다(구조: 저장소 "기존 PG 설치본은 새 설치기가 한 번 이관")(구조: 열린 질문 고객 데이터).
- 개선:
  - 이관기가 위 표를 SQLite로 옮기고 모델·번들 파일은 경로만 다시 잇는다. 승인 상태, `approval_basis`(`signature_legacy` 포함), 리비전 번호, job 끝 상태를 그대로 옮긴다.
  - 끝나지 않은 job은 옮기지 않고 업그레이드 전 검사에서 막는다. 진행 중 배포가 있으면 업그레이드를 미루라고 알린다.
  - 다운로드 티켓 장부와 등록 작업(메모리)은 옮기지 않는다(짧은 수명 데이터).
- 안전: 부록 B(설치기 업그레이드). 시동 걸린 기체나 시동 상태를 모르는 기체가 있으면 진행하지 않는 규칙을 그대로 따른다.
- 결정: 버린다. 기존 설치본이 없다(사용자, 2026-12-07). 위 개선안은 기록으로만 남긴다.

#### DEP-25 배포·AI 상태 변경 구독
- 제품·위치: GCS > AI 전체, GCS > 기체 관리 > 업데이트 진행, 영역 crate `fleet-deploy`
- 사용자: 운용자
- 구분: 신규
- 우선순위: P2
- 현재: 화면이 모델 등록 1초, 등록 중 버전 3초, 작업 3초·15초, 요약 5초, 편대·기체 4초, job 10초, 리스너 30초, OTA 3초·15초로 각각 폴링한다(코드: `frontend/src/ai/use_ai_models.ts`, `use_ai_deploy.ts`, `fleet_status/use_fleet_ai_status.ts`). API 없음.
- 문제:
  - 같은 변화를 화면마다 다른 주기로 따로 묻는다. 탭을 여러 개 열면 요청이 곱으로 는다. 상태가 바뀌어도 다음 폴링까지 늦게 보인다(원칙: PRODUCT.md 1).
- 개선:
  - WS 하나로 등록 작업, 작업·job, 기체 AI 상태, 리스너 상태의 변경 이벤트를 보낸다. 메시지 형식은 serde enum에서 스키마를 생성한다(구조: 기술 스택 WS 계약).
  - 쿠키 인증, Origin 검사, 세션 폐기 시 닫기는 기체 스냅샷 WS 규칙을 따른다. 끊기면 화면은 지금 주기 폴링으로 물러난다.

### 영역 요약
- AI 배포와 OTA를 `fleet-deploy` 엔진 하나로 합친다. 작업 화면, 상태 어휘, 저장, 재기동 복구가 하나가 되고 OTA는 단계 배포·재시도·남은 기체 재배포를 얻는다.
- 무장 판정은 `ArmedGuard` 필수 의존으로 묶어, 무장 원천 없이 보내는 길을 타입으로 없앤다. 부록 B의 비행 중 예외(`ai.` 프로필, 다운로드만 허용)는 그대로 둔다. 돌고 있는 모델의 활성화·교체·되돌리기는 시동 중이거나 모르면 막는다(부록 B `AiActivate`).
- 겹치는 읽기 API(모델 목록 둘, 호환성 둘, 기체 AI 셋, 패키지 내려받기 둘)를 하나씩으로 줄이고, 응답마다 관측 시각과 낡음을 싣는다.
- 저장은 SQLite 하나로 모은다. 메모리에만 있던 등록 작업과 파일 저널이던 OTA 실행이 재기동을 견디고, `storage_disabled` 이중 모드는 없앤다.
- 화면에서 못 하던 일(job 강제 종료·개별 취소, 할당한 프로필 바로 적용)을 그 자리에 둔다. 시뮬 컴패니언 이미지는 Studio로 옮긴다.
