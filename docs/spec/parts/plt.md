## 플랫폼·계정·설정·도우미 (plt)

- 근거의 코드 경로는 기존 저장소 `old/dx-sky_gcs` 기준이다.
- 영역: 계정·세션은 공용 crate `accounts`, 설정·첫 실행은 `apps/simi-gcs` 조립 코드(운용 링크·영상·플릿 RTK·계정을 함께 안다)와 `simi-store`의 설정 표, 백업·보존은 `simi-store`, 도우미는 `assistant`·`cli-sandbox`, 화면 틀은 `web/apps/gcs`와 `web/packages/*`.

### 계정·로그인

#### PLT-01 로그인·로그아웃·세션
- 제품·위치: GCS·Studio 공통 > 로그인 화면, 헤더 계정 메뉴, 영역 crate `accounts`
- 사용자: 운용자, 관리자, 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 아이디(가입자는 이메일)·비밀번호로 로그인하면 토큰을 응답 본문과 HttpOnly 쿠키 두 곳으로 준다. 화면은 토큰을 localStorage에 두고 Bearer로 보내고, WS만 쿠키를 쓴다. 세션은 idle 8 h·절대 24 h, DB에 `sha256(token)`만 저장, 30 s마다 재확인. `POST /auth/login`, `POST /auth/logout`, `GET /auth/me`. 화면 `auth/LoginScreen.tsx`, `auth/auth_store.ts`, `app/session_expiry.ts`
- 문제:
  - 인증 수단이 둘이다. localStorage 토큰은 화면 스크립트가 읽을 수 있어 XSS 한 번이면 세션이 새고, 쿠키와 Bearer를 따로 검사하는 코드가 두 벌이다 (코드: `frontend/src/auth/authenticated_fetch.ts`, `backend/api/routers/auth.py::_set_session_cookie`)
  - 계정 저장소가 JSON 파일과 PG 두 벌이고, 파일 계정은 재기동하면 세션이 사라지는 등 동작이 다르다 (코드: `backend/accounts/__main__.py::_open_store`, `docs/core/contracts.md` 저장 절)
  - 저장소 장애 시 계정 기능만 죽고 GCS는 뜨는 이중 모드(`storage_unavailable` 503)가 PG 때문에 있다 (코드: `backend/accounts/account_service.py::_tolerate_storage_failure`)
- 개선:
  - 세션은 HttpOnly·SameSite=Strict 쿠키 하나로만 운반한다. 한 바이너리 안은 같은 출처라 CORS가 없고(구조: 프로세스와 배포), 쓰기 요청은 Origin 검사로 막는다. 화면은 토큰을 보관하지 않는다
  - 계정·세션은 `gcs.db` 표 하나로. 파일 계정과 이관 코드를 없앤다(구조: 저장소)
  - 시도 제한(아이디·주소별, 429 + `Retry-After`), 가입 여부를 흘리지 않는 응답, idle·절대 수명, 로그아웃·역할 변경·비밀번호 변경·삭제 시 세션 행 삭제는 그대로
  - 세션이 끊기면 HTTP 401과 WS close 4401을 한 곳(`packages/auth`)에서 받아 로그인으로 보낸다. 오류 코드는 생성 클라이언트의 닫힌 enum이다(구조: 기술 스택 API 계약)
  - Studio도 같은 `accounts` crate와 화면 부품(`packages/auth`)을 쓴다. 계정은 제품마다 따로다

#### PLT-02 첫 관리자 만들기
- 제품·위치: GCS·Studio 공통 > 로그인 화면(관리자 없을 때), 영역 crate `accounts`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 관리자가 0명이면 로그인 화면이 첫 관리자 만들기와 백업 복원을 띄운다. 이 PC에서 온 요청은 바로, 다른 PC는 설치 토큰 파일 값이 있어야 만든다. 성공하면 바로 로그인된다. 환경 변수 `GCS_ADMIN_PASSWORD`로 시드 관리자를 만드는 길도 따로 있다. `GET/POST /auth/first-admin`. 화면 `auth/LoginScreen.tsx`
- 문제:
  - 첫 관리자를 만드는 길이 둘(화면, 환경 변수 시드)이다. 시드는 공개 기본 비밀번호 사고가 있었고(이슈 #145) 지금은 첫 로그인 강제 변경으로 막고 있다 (코드: `backend/accounts/account_service.py::seed_admin`)
- 개선:
  - 제품 바이너리에서 환경 변수 시드를 없앤다. 첫 관리자는 화면 하나로만 만든다. 개발용 `simi-dev`만 시드를 허용한다
  - 원격 선점 방지(로컬 요청 또는 설치 토큰), 동시 요청 중 하나만 성공, `admin_exists`·`identifier_taken` 거절은 그대로
  - 설치 토큰은 관리자가 생기면 폐기하고, 관리자가 없거나 계정 표를 못 읽을 때만 만든다(지금 규칙)

#### PLT-03 가입 신청과 관리자 승인
- 제품·위치: GCS·Studio 공통 > 로그인 화면 가입, 계정 창 > 사용자, 영역 crate `accounts`
- 사용자: 운용자(신청), 관리자(승인)
- 구분: 개선
- 우선순위: P0
- 현재: 이름·회사·부서·전화·이메일·비밀번호로 가입하면 언제나 `pending`. 관리자가 계정 창에서 승인·거절하고, 헤더 사람 아이콘에 대기 건수 배지가 뜬다. `POST /auth/signup`, `GET /auth/users`, `POST /auth/users/{account_id}/approve`, `POST /auth/users/{account_id}/reject`. 화면 `auth/UserAccountModal.tsx`, `auth/AccountMenuButton.tsx`, `auth/signup_form_policy.ts`
- 문제:
  - 대기 건수는 계정 창을 열거나 다시 읽어야 바뀐다. 현장에서 신청자가 옆에 있어도 관리자가 알 길이 없다 (코드: `frontend/src/auth/use_user_directory.ts`)
  - 폼이 칸별 오류를 스스로 판정한다. 서버 422로는 어느 칸이 왜 틀렸는지 알 수 없어서다 (코드: `frontend/src/auth/signup_form_policy.ts` 머리말)
- 개선:
  - 서버 검증 오류를 `{field, code}` 목록으로 돌려주고 생성 타입으로 칸에 붙인다. 화면 쪽 중복 규칙은 길이·형식 안내만 남긴다
  - 새 가입 신청을 관리자 알림함(PLT-38)에 넣는다
  - 가입 응답이 계정 존재를 알려 주지 않는 규칙(언제나 201 `pending`)은 그대로

#### PLT-04 사용자 관리(역할·비밀번호 재설정·삭제)
- 제품·위치: GCS·Studio 공통 > 계정 창 > 사용자, 영역 crate `accounts`
- 사용자: 관리자
- 구분: 유지
- 우선순위: P0
- 현재: 관리자가 역할(admin/operator)을 바꾸고, 다른 사람 비밀번호를 재설정(다음 로그인에서 변경 강제)하고, 계정을 지운다. 자기 재설정·시드 관리자 삭제·마지막 관리자 제거는 막는다. `PUT /auth/users/{account_id}/role`, `PUT /auth/users/{account_id}/password`, `DELETE /auth/users/{account_id}`. 화면 `auth/UserAccountModal.tsx`
- 문제: 없음
- 개선: 그대로. 시드 관리자 개념은 PLT-02에서 시드가 사라지므로 "마지막 관리자 제거 금지" 규칙 하나로 합친다

#### PLT-05 내 비밀번호 변경과 강제 변경
- 제품·위치: GCS·Studio 공통 > 계정 창, 비밀번호 변경 필수 화면, 영역 crate `accounts`
- 사용자: 운용자, 관리자
- 구분: 유지
- 우선순위: P0
- 현재: 현재 비밀번호를 확인하고 바꾼다. 성공하면 다른 세션은 끊긴다. 변경이 필요한 계정은 `GET /me`·`PUT /me/password`·`POST /logout` 외 모든 API가 403 `password_change_required`, WS는 close 4403. `PUT /auth/me/password`. 화면 `auth/PasswordChangeRequiredScreen.tsx`, `auth/PasswordChangeForm.tsx`
- 문제: 없음
- 개선: 그대로. 서버 강제(미들웨어 한 곳)와 scrypt 해시는 옮기되 기존 해시를 그대로 검증한다(이전 설치본이 없어 옮길 해시도 없다)

#### PLT-06 계정 화면 설정(언어·테마·배경지도·시작 위치)
- 제품·위치: GCS > 설정 > 일반·지도, 영역 crate `accounts`
- 사용자: 운용자, 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 언어(ko/en), 테마(dark/light), 받아 둔 배경지도 사용, 지도 시작 위치를 계정에 저장해 기기를 바꿔도 같게 한다. 칸마다 API가 하나씩이다. `PUT /auth/me/language`, `PUT /auth/me/theme`, `PUT /auth/me/local-basemap`, `PUT /auth/me/start-location`. 화면 `setup/SettingsGeneralPage.tsx`, `setup/SettingsMapPage.tsx`, `app/document_preferences.ts`
- 문제:
  - 같은 모양의 쓰기가 칸마다 따로 있다. 칸이 늘 때마다 라우트·검증·감사 동작이 하나씩 는다 (코드: `backend/api/routers/auth.py` `/me/*` 5개)
  - 알림 선호(소리·토스트)만 브라우저 localStorage에 있어서 기기를 바꾸면 사라진다. 계정에 두는 다른 선호와 규칙이 다르다 (코드: `frontend/src/app/notification_preferences.ts`, `backend/accounts/account_records.py` domain 주석)
- 개선:
  - `PATCH /me/preferences` 하나로 합친다. 본문은 닫힌 타입(언어, 테마, 배경지도 사용, 시작 위치, 알림 선호)이고 칸별 검증 오류를 돌려준다
  - 알림 선호를 계정으로 옮긴다(PLT-39)
  - 기본값(한국어, 어두운 테마, 받아 둔 지도 켬)은 그대로. 받아 둔 지도가 현장의 유일한 지도이기 때문이다(원칙: 현장에서 혼자 끝남)

#### PLT-07 운용 도메인 선택
- 제품·위치: GCS > 설정 > 고급, 영역 crate `accounts`
- 사용자: 운용자, 관리자
- 구분: 폐기
- 우선순위: P2
- 현재: 계정에 운용 도메인을 저장한다. 고를 수 있는 값은 `default-gcs` 하나뿐이다. `PUT /auth/me/domain`. 화면 `setup/SettingsAdvancedPage.tsx`
- 문제:
  - 선택지가 하나라 아무 일도 하지 않는다. 도메인 값을 읽어 동작을 바꾸는 코드가 없다 (코드: `frontend/src/setup/SettingsAdvancedPage.tsx` options 한 줄, `backend/accounts/account_records.py::DEFAULT_DOMAIN`)
- 개선: 버린다. 계정 표에 칸을 두지 않는다. 실제 도메인 구분이 필요해지면 그때 요구로 다시 설계한다

#### PLT-08 서버 CLI 비밀번호 재설정
- 제품·위치: GCS·Studio 공통 > 서버 명령줄(`reset-password`), 영역 crate `accounts`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 서버 셸에서 `python -m backend.accounts reset-password admin`. 셸 접근이 곧 권한이라 인증이 없다. DB 계정은 세션 행 삭제로 30 s 안에 끊긴다. API 없음 (코드: `backend/accounts/__main__.py`)
- 문제:
  - 저장소 종류(파일·PG·미설치)에 따라 다른 저장소를 여는 분기가 있다 (코드: `backend/accounts/__main__.py::_open_store`)
- 개선: exe 하위 명령(`simi-gcs reset-password <id>`)으로 옮긴다. SQLite를 `busy_timeout`으로 직접 쓰고, 서버는 30 s 재확인으로 반영한다(구조: 저장소). 관리자가 모두 잠겼을 때의 유일한 복구 길이므로 교체 전 필수다

#### PLT-09 Studio 연동 서비스 토큰
- 제품·위치: GCS > 설정 > 보안, 영역 crate `accounts`
- 사용자: 관리자
- 구분: 신규
- 우선순위: P1
- 현재: 없음. 지금은 SITL 기동이 GCS 안에서 일어나 제품 사이 인증이 필요 없다
- 문제:
  - 새 구조에서 Studio가 시뮬 기체를 GCS에 붙이려면 GCS 공개 API를 불러야 하고, 그 인증은 GCS 관리자가 발급한 서비스 토큰이다 (구조: 영역 사이의 공개 인터페이스 `sim-api`, 프로세스와 배포 "두 제품 사이 인증")
- 개선:
  - 관리자가 이름·만료일을 정해 토큰을 발급하고 목록에서 폐기한다. 원문은 발급 때 한 번만 보이고 DB에는 해시만 둔다
  - 토큰 권한은 시뮬 기체 연결에 필요한 연산(sysid 할당, 링크 열기·닫기, 동반 페어링, 시뮬 카메라 등록, 영상 relay 경로, 정리)으로만 닫는다. 기체 명령·임무·펜스는 부를 수 없다
  - 토큰 사용은 감사 기록(PLT-25)에 행위자 "서비스: <이름>"으로 남는다
  - GCS 교체 자체를 막지 않으므로 P1. Studio→GCS 흐름(단계 8) 시작 전에 있어야 한다

### 첫 실행·GCS 설정

#### PLT-10 첫 실행 마법사 진행과 적용
- 제품·위치: GCS > 첫 실행 마법사, 설정 > 일반(마법사 다시 실행), 영역 crate `apps/simi-gcs`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 설정이 끝나지 않은 GCS는 운용 화면 대신 마법사를 연다. 단계는 시스템 점검·저장소·보안·간편/고급·이름·네트워크·자동 검색·영상·지도·RTK·연결 확인이고, 서버의 `completed_steps`로 이어 한다. 완료하면 GCS 신원 키를 만들고(있으면 절대 덮지 않음), 재기동이 필요한 항목이 있으면 무장·상태 모름 기체가 없을 때만 스스로 재시작한다. 초기화도 같은 조건. `GET /setup/state`, `POST /setup/complete`, `POST /setup/reset`. 화면 `setup/FirstRunSetupScreen.tsx`, `setup/SetupGate.tsx`, `setup/SetupRepairScreen.tsx`, `setup/use_gcs_restart_wait.ts`
- 문제:
  - 단계 목록이 서버 `_STEPS`와 화면 `SETUP_STEPS`에 따로 있다 (코드: `backend/api/routers/setup_wizard.py`, `frontend/src/setup/setup_wizard_steps.ts`)
  - MAVLink 고정 endpoint, 영상 서버 주소 셋, 네트워크 주소는 재기동해야 반영된다. 그래서 마법사 연결 확인이 응답하는 영상 서버를 실패로 보인 일이 있었다 (코드: `setup_wizard.py::_restart_required_items`, 이슈 #552)
  - 설정 파일(`gcs-config.json`)이 깨지면 살려 쓰는 코드와 복구 화면이 따로 있다 (코드: `setup_wizard.py::_salvaged`, `frontend/src/setup/SetupRepairScreen.tsx`)
  - 저장소 단계는 PG 접속을 묻는다 (코드: `frontend/src/setup/SetupStorageStep.tsx`)
- 개선:
  - 저장소 단계를 없앤다. 단계는 시스템 점검·보안·간편/고급·이름·네트워크·자동 검색·영상·지도·RTK·연결 확인. 단계 enum은 Rust가 정하고 화면은 생성 타입을 쓴다
  - 설정을 `gcs.db` 설정 표에 둔다. 손상 JSON 살리기를 없애고, DB가 깨졌을 때의 복구는 백업 복원(PLT-23) 하나로 모은다(구조: 저장소)
  - MAVLink 고정 endpoint는 링크 관리자 actor의 `LinkControl`로 재기동 없이 붙이고 뗀다. 떼는 링크가 무장·상태 모름 기체의 유일한 경로면 `ArmedGuard`로 거부한다. 영상 서버 주소도 MediaMTX 광고를 다시 걸어 즉시 반영한다. 재기동이 남는 항목은 바인딩 주소뿐이다
  - 스스로 재시작과 초기화는 `ArmedGuard`를 그대로 부른다. 거부하면 막은 기체 목록을 보인다(원칙: 안전이 편의보다 앞섬)
  - GCS 신원 키는 `O_EXCL`로 한 번만 만들고 어떤 길로도 덮지 않는 규칙을 그대로 시험으로 고정한다
- 안전: B(설치기 업그레이드와 종료에 준하는 재시작, 마법사 초기화)

#### PLT-11 GCS 설정 문서 읽기·저장·미리보기
- 제품·위치: GCS > 첫 실행 마법사 각 단계, 설정 > 일반·네트워크·영상·RTK·고급, 영역 crate `apps/simi-gcs`
- 사용자: 관리자(쓰기), 운용자(읽기)
- 구분: 개선
- 우선순위: P0
- 현재: GCS 이름, 신원(공개값), 네트워크 어댑터·주소, 자동 검색(비컨 포트 14549·링크 포트), MAVLink 고정 endpoint, 링크 스트림 주기(무전 4 Hz·IP 10 Hz), 영상, RTK 필수 여부, 저장소, 시뮬 기본 월드, AI, 드론 SW 키, 측량 도우미, 도우미, 마법사 진행을 한 문서로 읽고 부분 병합으로 저장한다. 미리보기는 저장 없이 실효 값과 경고를 준다. 첫 설치 중엔 누구나, 끝난 뒤엔 관리자만 쓴다. `GET /setup/config`, `PUT /setup/config`, `POST /setup/preview`. 화면 `setup/setup_config_queries.ts`, `setup/SettingsGeneralPage.tsx`, `setup/SettingsNetworkPage.tsx`, `setup/SettingsVideoPage.tsx`, `setup/SettingsAdvancedPage.tsx`, `setup/link_stream_rates_card.tsx`
- 문제:
  - 성격이 다른 설정(링크, 영상, AI 키, 도우미, 드론 SW 키)이 한 문서에 들어 있어서, 칸 하나를 바꾸는 화면도 전체 문서를 읽고 병합한다. 다른 영역 데이터(AI 키, 시뮬 월드)도 이 문서에 있다 (코드: `backend/platform/bootstrap_config.py::BootstrapConfig`)
  - 설정이 `.env`, 설정 파일, Secret Store 세 곳에서 합쳐진다. 어느 값이 이겼는지 화면이 `source`로 따로 알려야 한다 (코드: `bootstrap_config.py::merge_settings`, `backend/api/routers/setup_map.py`)
- 개선:
  - 설정을 주인 영역별로 나눈다. GCS 조립 설정(이름, 네트워크, 자동 검색, 링크, 스트림 주기, 영상, RTK 필수)만 여기 남기고, AI·드론 SW 키는 플릿(PLT-28~30), 도우미는 PLT-32, 시뮬 기본 월드는 Studio로 간다(구조: 영역과 소유 데이터)
  - 원천은 DB 하나. 환경 변수 덮어쓰기는 `simi-dev`만 허용한다
  - 저장 응답에 칸별 오류 `{field, code, params}`와 경고를 생성 타입으로 준다. 미리보기는 그대로 둔다
  - 첫 설치 중 무인증 쓰기 허용은 "관리자 없음 그리고 마법사 미완료"일 때만이라는 지금 규칙을 유지한다(`SetupWriteGuard`)

#### PLT-12 시스템 점검
- 제품·위치: GCS > 첫 실행 마법사 > 시스템 점검·연결 확인, 설정 > 진단, 영역 crate `apps/simi-gcs`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 데이터 폴더, DB 접속·스키마, 포트(이 GCS가 쥔 포트 구분), 비컨 수신, 영상 서버, 네트워크, 디스크, 시간 동기, RTK 프로필을 한 줄씩 `{id, code, ok, status, params}`로 준다. 문장은 화면 카탈로그가 만든다. `GET /setup/system-check`. 화면 `setup/SetupSystemCheckStep.tsx`, `setup/system_check_text.ts`, `setup/SettingsDiagnosticsPage.tsx`
- 문제:
  - DB 점검이 PG 설치·접속·PostGIS·마이그레이션 사유를 다룬다 (코드: `docs/core/contracts.md` 계정·첫 관리자·설정 마법사 절 `params.reason`)
  - 점검 코드와 화면 카탈로그 짝을 시험으로 맞춘다 (시험: `tests/platform/test_system_check_catalog_coverage.py`)
- 개선:
  - DB 점검을 SQLite 상태(파일 잠금 보유, `PRAGMA integrity_check` 빠른 판, 남은 디스크, 마지막 백업 나이)로 바꾼다
  - 점검 코드를 닫힌 enum으로 OpenAPI에 내고 화면 카탈로그 누락을 타입 검사로 잡는다
  - 서버는 문장을 싣지 않는 규칙을 유지한다(한국어·영어 동등)

#### PLT-13 네트워크 어댑터 목록
- 제품·위치: GCS > 첫 실행 마법사 > 네트워크, 설정 > 네트워크, 영역 crate `apps/simi-gcs`
- 사용자: 관리자
- 구분: 유지
- 우선순위: P0
- 현재: 이 PC의 네트워크 어댑터와 주소를 준다. 운용 어댑터를 고를 때 쓴다. `GET /setup/network-interfaces`. 화면 `setup/SetupNetworkStep.tsx`, `setup/SettingsNetworkPage.tsx`
- 문제: 없음
- 개선: 그대로. 자동 검색을 켜고 끌 때 비컨 포트를 다른 프로그램이 쥐고 있으면 그 사실을 바로 알려 주는 동작(`discovery_problem`)도 그대로

#### PLT-14 영상 서버 연결 시험
- 제품·위치: GCS > 첫 실행 마법사 > 영상, 설정 > 영상, 영역 crate `apps/simi-gcs`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 저장 전 영상 서버 주소 셋(API, WHEP, RTSP 수신)으로 MediaMTX에 시험 접속한다. 루프백·사설망·`.env`가 가리키는 호스트만 허용한다(DNS가 아무 곳으로나 풀리는 것을 막음). `POST /setup/video-test`. 화면 `setup/SetupVideoStep.tsx`, `setup/SettingsVideoPage.tsx`
- 문제:
  - 시험이 통과해도 실행 중인 GCS는 재기동 전까지 옛 설정이라 연결 확인이 실패로 보였다 (이슈 #552)
- 개선:
  - 영상 주소 변경을 즉시 반영해(PLT-10) 시험 결과와 실제 상태가 어긋나지 않게 한다
  - 허용 호스트 규칙은 그대로. MediaMTX를 자식 프로세스로 둘지 서비스로 둘지는 열린 질문(구조: 열린 질문)이고 시험 동작은 어느 쪽이든 같다

#### PLT-15 설치 토큰 위치와 보안 확인
- 제품·위치: GCS > 첫 실행 마법사 > 보안, 영역 crate `accounts`
- 사용자: 관리자
- 구분: 유지
- 우선순위: P0
- 현재: 관리자 이름·아이디와 설치 토큰 파일 위치를 보여 준다. 토큰 값은 싣지 않는다. 이 단계 저장은 `security_acknowledged: true`가 있어야 한다. `GET /setup/security`. 화면 `setup/SetupSecurityStep.tsx`
- 문제: 없음
- 개선: 그대로. 영구 복구 토큰을 두지 않는 규칙도 그대로

#### PLT-16 온라인 지도(VWorld) 키
- 제품·위치: GCS > 첫 실행 마법사 > 지도, 설정 > 지도, 영역 crate `apps/simi-gcs`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: VWorld 인증키를 넣고 뺀다. 비밀 저장소에 두고 저장 즉시 배경지도 받기 원천을 바꾼다. 키가 없으면 `.env` 키를 쓰고 `source`로 알려 준다. `GET /setup/map`, `PUT /setup/map/vworld-key`, `DELETE /setup/map/vworld-key`. 화면 `setup/vworld_key_panel.tsx`, `setup/SettingsMapPage.tsx`
- 문제:
  - 키 원천이 둘이라 지워도 다른 키가 살아 있을 수 있다 (코드: `backend/api/routers/setup_map.py::delete_vworld_key` 주석)
- 개선: 원천을 비밀 저장소 하나로. 키 형식 검사(422 `vworld_key_malformed`)와 즉시 적용은 그대로. 키를 넣으면 시험 타일 하나를 받아 키가 실제로 통하는지 보여 준다(원칙: 상태는 정직하게)

#### PLT-17 외부 저장소(PG) 연결·스키마 올리기
- 제품·위치: GCS > 첫 실행 마법사 > 저장소, 설정 > 저장소, 영역 crate 없음
- 사용자: 관리자
- 구분: 폐기
- 우선순위: P2
- 현재: PG 후보를 찾고, 접속을 시험하고, 실행 중 DB를 바꾸고, 관리자 없이도 로컬 요청과 설치 토큰으로 스키마를 올린다. `GET/PUT /setup/storage`, `GET /setup/storage/candidates`, `POST /setup/storage/test`, `POST /setup/storage/schema-upgrade`. 화면 `setup/storage_connection_panel.tsx`, `setup/SettingsStoragePage.tsx`, `setup/storage_schema_setup_section.tsx`
- 문제:
  - PG 때문에만 있는 코드가 5천 줄 이상이고 화면 연결 패널만 495줄이다 (코드: `backend/platform/storage/storage_switch.py`, `backend/platform/storage/storage_candidates.py`, `frontend/src/setup/storage_connection_panel.tsx`, 분석: `docs/research/findings.md` 저장소 절)
- 개선: 버린다. 내장 SQLite라 고를 저장소가 없다(구조: 저장소 "첫 실행 마법사의 저장소 단계와 설정 저장소의 호스트·포트·암호 입력은 새 화면에 없다"). 설정 > 저장소 자리는 상태 표시(DB 크기, 파일 보관소 용량, 마지막 백업)로 바꾸고 PLT-26 진단과 같은 자료를 쓴다. 스키마 올리기는 기동 때 자동 마이그레이션(PLT-43)으로 대신한다

#### PLT-18 기존 PG 설치본 이관
- 제품·위치: 없음
- 사용자: 관리자
- 구분: 폐기
- 우선순위: P2
- 현재: 없음
- 문제:
  - 기존 고객 설치본에 PG 데이터가 있으면 새 판으로 바꿀 때 계정·등록부·임무·펜스·설정·감사가 사라진다 (구조: 저장소 "기존 PG 설치본은 새 설치기가 한 번 이관한다", 열린 질문 1)
- 개선:
  - 설치기가 한 번 실행하는 `simi-gcs migrate-from-pg`. PG에 직접 붙어 읽고 `gcs.db`를 새로 만든다. 소티 캐시는 옮기지 않고 아카이브 파일에서 다시 만든다
  - 옮긴 행 수를 표마다 비교한 보고서를 남기고, 하나라도 어긋나면 새 판을 켜지 않고 옛 판으로 되돌린다
  - 비밀번호 해시, GCS 신원 키, 비밀 저장소, 서명 키는 바이트 그대로 옮긴다(재페어링·재로그인 없음)
  - 실제 고객 PG 백업으로 시험한다(구조: 단계 3 끝 조건). 고객 데이터가 없다고 확인되면 P2로 내린다
- 결정: 버린다. Simi는 새 제품이고 기존 Python GCS를 쓰는 설치본이 없다(사용자, 2026-12-07 "이전버전은 어차피 사용하는 사람도 없어"). 위 개선안은 기록으로만 남긴다

#### PLT-19 설정 화면 틀과 분류
- 제품·위치: GCS > 설정(운용 화면 위 창), 영역 crate `web/apps/gcs`
- 사용자: 운용자(읽기), 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 설정 창 한 개에 14칸(일반, 네트워크, 지도, 저장소, RTK, 현장 프로필, 페이로드, 영상, 알림, 시뮬 월드, 백업, 데이터 보존, 진단, 고급). 저장 안 한 칸이 있으면 떠날 때 묻는다. API 없음. 화면 `setup/SettingsModal.tsx`, `setup/settings_modal_navigation.ts`, `setup/setup_wizard_copy.ts::SETTINGS_SECTION_IDS`
- 문제:
  - 고급 칸에 운용 도메인, MAVLink endpoint, 검색 포트, AI 서명 키, 모델 저장 위치, AI 성능 기준, 도우미, 드론 SW 키가 섞여 있다. 운용자가 찾을 곳을 짐작할 수 없다 (코드: `frontend/src/setup/SettingsAdvancedPage.tsx` 머리말, 원칙: 전달력 먼저)
  - 칸 id 목록이 화면과 도우미 서버에 따로 있다 (코드: `backend/assistant/assistant_screens.py::SETTINGS_SECTION_IDS`)
  - 시뮬 월드 칸은 Studio 일이다 (구조: 영역과 소유 데이터, 월드)
- 개선:
  - 칸을 주제로 다시 나눈다: 일반(이름·신원·언어·테마), 네트워크·링크, 지도, 영상, 알림, RTK·현장 프로필, 페이로드, 보안(서비스 토큰·AI 모델 서명 키·드론 SW 서명 키·설치 토큰 위치), AI 도우미, 백업·보존, 감사 기록, 진단. 고급 칸과 시뮬 월드 칸은 없앤다
  - 칸 id는 Rust가 정한 enum 하나에서 화면과 도우미 화면 이동 목록이 함께 생성된다
  - 읽기는 운용자, 쓰기는 관리자인 칸은 운용자에게 읽기 전용으로 보이고 이유를 적는다

### 백업·복원·보존

#### PLT-20 정기 백업과 즉시 백업
- 제품·위치: GCS > 설정 > 백업, 영역 crate `simi-store`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 하루 한 번 DB 덤프를 만들고 일간 7개·업그레이드 전 3개를 둔다. 무장 기체나 상태 모름 기체가 있으면 미룬다. 마지막 백업 시각, 다음 예정, 미룬 이유, 실행 기록을 보여 주고 "지금 백업"을 누를 수 있다. `GET /backups`, `POST /backups/run`. 화면 `setup/SettingsBackupPage.tsx`, `setup/run_history_table.tsx`
- 문제:
  - 정기 백업은 `pg_dump` 결과만이고 키·비밀·설정은 내보내기에만 들어간다 (코드: `docs/core/contracts.md` 백업·복원 절 "정기 백업은 하루 1회 DB 덤프만")
  - 덤프가 파생 캐시(소티 채널, 31분 소티당 약 42 MB)까지 담는다 (분석: `docs/research/findings.md` 저장소 절)
- 개선:
  - 백업은 `VACUUM INTO` DB 사본 + 키·비밀·설정 묶음. 소티 캐시 파일은 빼고 복원 뒤 다시 만든다(구조: 저장소)
  - 무장·상태 모름이면 미루는 규칙은 `ArmedGuard`로 그대로. 미룬 이유와 막은 기체를 화면에 보인다
  - 보관 개수와 주기는 지금 값 유지
- 안전: B(DB 백업 미룸)

#### PLT-21 백업 내보내기(다운로드·USB)
- 제품·위치: GCS > 설정 > 백업, 영역 crate `simi-store`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 관리자 백업 암호로 DB 덤프·GCS 신원·비밀·설정을 AES-GCM(scrypt 키)으로 묶어 내려받거나 이동식 드라이브에 쓴다. USB면 모델 파일을 옆에 `.dxsmodels`로 함께 낼 수 있다. `POST /backups/export`, `GET /backups/removable-drives`. 화면 `setup/SettingsBackupPage.tsx`, `setup/backup_restore_copy.ts`
- 문제:
  - 소티 아카이브 원본 파일이 묶음에 없어서 다른 PC에 복원하면 경로만 남은 소티 행이 생긴다 (분석: `docs/research/findings.md` 저장소 절, 구조: 열린 질문 "소티 아카이브를 백업 번들에 넣을지")
- 개선:
  - 묶음에 아카이브 목록과 각 파일 sha256을 넣는다. USB 내보내기는 "비행 기록 원본 포함"을 고를 수 있게 하고(용량을 미리 보여 줌), 포함하지 않으면 복원한 GCS의 검토 화면이 "원본 없음, 백업 USB에서 가져오기"로 정직하게 보인다
  - 암호 형식(AES-GCM, scrypt)과 묶음 바이트 형식은 그대로 두어 옛 묶음도 복원할 수 있게 한다
- 안전: B(DB 백업 미룸)

#### PLT-22 AI 모델 파일 복원(USB)
- 제품·위치: GCS > 설정 > 백업, 영역 crate `fleet-models`
- 사용자: 관리자
- 구분: 유지
- 우선순위: P1
- 현재: 이동식 드라이브의 `.dxsmodels` 목록을 보고, 백업 암호로 풀어 모델 저장소에 되돌린다. 같은 DB의 묶음인지, 디스크 여유(묶음의 2배 + 1 GiB)를 먼저 본다. `GET /backups/models/files`, `POST /backups/models/restore`. 화면 `setup/SettingsBackupPage.tsx`
- 문제: 없음
- 개선: 그대로. 모델 등록부를 가진 `fleet-models`가 복원 함수를 내고 백업 화면은 그것을 부른다. 복원 후 "이미 있음·DB에 없는 모델" 구분 결과도 그대로

#### PLT-23 백업에서 복원
- 제품·위치: GCS > 로그인 화면(관리자 없을 때) 백업에서 복원, 첫 실행 마법사, 설정 > 백업, 영역 crate `simi-store`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 묶음을 올리고(최대 32 GiB, 여유 1 GiB 남김), 암호로 격리 DB에 풀어 보고, 확인하면 다음 기동이 적용한다. 관리자가 없으면 로컬 요청과 설치 토큰(`X-Setup-Token`)으로만. `GET /setup/restore`, `DELETE /setup/restore`, `PUT /setup/restore/bundle`, `POST /setup/restore/stage`, `POST /setup/restore/confirm`. 화면 `setup/SetupRestorePanel.tsx`
- 문제:
  - 확인 뒤 적용이 "서비스를 다시 시작하면"이고, 재시작 전에 무장 기체를 보는 검사가 없다 (코드: `backend/api/routers/setup_restore.py::confirm`)
  - 적용은 기동 전 별도 마이그레이션 프로세스가 PG DB 이름을 바꿔 한다 (코드: `docs/core/contracts.md` 백업·복원 절)
- 개선:
  - 확인하면 GCS가 `ArmedGuard`를 통과한 경우에만 스스로 재시작해 적용한다. 막히면 막은 기체를 보인다
  - 적용은 exe가 DB를 열기 전에 파일을 바꿔 넣는 것으로 끝난다. 실패하면 직전 DB로 되돌린다
  - 첫 실행 화면에서 복원하는 길(새 노트북을 옛 GCS 상태로)과 인가 규칙은 그대로
  - 복원은 한 번의 요청(`POST /api/platform/v1/restore`)이다. 올린 묶음을 단계로 두지 않으므로 단계 조회와 버리기(`GET /setup/restore`, `DELETE /setup/restore`)는 없다(2026-12-27)
- 안전: B(DB 교체 재시작은 설치기 업그레이드와 같은 규칙)

#### PLT-24 데이터 보존 정책과 정리
- 제품·위치: GCS > 설정 > 백업·보존, 영역 crate `simi-store`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P1
- 현재: 비행 사건·임무 업로드(기본 365일, 최소 90일), 감사(3년, 최소 1년)를 정해 둔 날보다 오래되면 지운다. 소티·데이터 계보는 바꿀 수 없고 무기한. 최근 백업이 없거나 스키마가 최신이 아니면 정리를 미룬다. `GET /retention`, `PUT /retention/policies`, `POST /retention/run`. 화면 `setup/SettingsRetentionPage.tsx`
- 문제:
  - 정리 대상이 DB 행뿐이다. 디스크를 실제로 채우는 소티 아카이브·영상·모델 파일은 보존 정책도 용량 한도도 없다 (코드: `docs/core/contracts.md` 작업 복구 절 "아카이브와 journal 보존 정책·용량 한도는 운영 설정으로 별도 결정해야 한다")
  - 삭제가 PG 배열 SQL(`ANY(CAST(:ids AS uuid[]))`)이다 (코드: `backend/platform/storage/retention_sweeps.py`)
- 개선:
  - 파일 보관소 사용량(소티 아카이브, 기내 영상, 모델, 드론 SW)을 같은 화면에 보이고, 남은 디스크가 기준 아래면 관리자 알림을 띄운다
  - 소티 원본은 자동 삭제하지 않는다. 관리자가 오래된 소티를 골라 지우는 것은 검토 영역(rec)의 삭제 기능을 쓰고, 여기서는 후보 목록만 보여 준다
  - "백업 없이 지우지 않는다", 기본값·하한 규칙은 그대로. 삭제 SQL은 SQLite 배치 DELETE로

#### PLT-25 감사 기록 조회
- 제품·위치: GCS > 설정 > 감사 기록, 영역 crate `simi-store`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P1
- 현재: DB 감사 행(행위자, 행동, 대상, 결과, 오류 코드, 안전한 맥락)을 시간 창과 행동·행위자로 거르고 쪽 넘김으로 읽는다. 따로 설정 변경 쓰기 요청을 파일 journal(`operation-audit/`)에 남긴다. `GET /audit-events`. 화면 없음
- 문제:
  - 이 API를 부르는 화면이 없다. 관리자가 누가 무엇을 바꿨는지 볼 길이 없다 (코드: `frontend/src` 전체에 `audit-events` 호출 없음)
  - 감사가 두 군데(DB 표, 파일 journal)이고 journal은 경로 조각 문자열로 추적 대상을 고른다. 새 라우트가 조각에 안 맞으면 조용히 빠진다 (코드: `backend/api/operation_audit.py::_TRACKED_FRAGMENTS`)
- 개선:
  - 감사를 `gcs.db` 표 하나로 합친다. 라우트를 만들 때 감사 여부를 라우터 정의의 필수 속성으로 적게 해 빠지면 빌드가 실패한다
  - 설정 > 감사 기록 화면: 기간·행위자·행동 필터, 결과(수락·거절·결과 모름) 표시, CSV 내보내기
  - 비밀번호·토큰·요청 본문을 남기지 않는 규칙, 비행 명령 전송을 감사 디스크 쓰기에 묶지 않는 규칙은 그대로

### 상태·관측

#### PLT-26 GCS 상태(생존·준비·상세)
- 제품·위치: GCS > 설정 > 진단, 첫 실행 마법사 연결 확인, 재시작 대기, 영역 crate `apps/simi-gcs`
- 사용자: 운용자, 관리자
- 구분: 개선
- 우선순위: P0
- 현재: `/health/live`는 저장소가 죽어도 ok, `/health/ready`는 기동 적재가 끝나면 200 아니면 503. `/health`는 비로그인이면 판·빌드만, 로그인이면 저장소·스키마·마이그레이션·펜스 적재·배경지도·영상·API 리스너·인스턴스 잠금·백그라운드 작업·빠른 재구성 상태를 준다. `GET /health`, `GET /health/live`, `GET /health/ready`. 화면 `setup/SettingsDiagnosticsPage.tsx`, `api/gcs_health_api.ts`, `setup/use_gcs_restart_wait.ts`
- 문제:
  - 상세 상태의 절반이 PG 사정(저장소 `disabled`·`failed`·`degraded`, 스키마 불일치, 기동 전 마이그레이션 기록)이다 (코드: `backend/api/routers/health.py::health`)
  - 진단은 설정 창 깊은 곳에만 있다. 펜스 미적재나 영상 서버 끊김 같은 운용에 닿는 상태가 운용 화면에서 바로 보이지 않는다 (원칙: 상태는 정직하게)
- 개선:
  - 상세 상태를 닫힌 타입으로: DB(열림·무결성·크기), 마지막 백업 나이, 펜스 적재, 배경지도, 영상 서버, 링크 리스너, 비컨, 백그라운드 작업, 기체 actor 수와 밀린 이벤트 수
  - 운용 화면 헤더에 GCS 상태 점 하나를 두고 정상이 아닌 항목만 펼쳐 보인다. 펜스 미적재처럼 명령 안전에 닿는 항목은 빨간색
  - 리스너가 닫혀도 비행 중 기체가 있으면 내려가지 않는 규칙(`closed_holding_for_flight`)은 그대로 상태에 보인다
  - live·ready 의미는 그대로(설치기·데스크톱 셸이 쓴다)

#### PLT-27 지표 수집
- 제품·위치: GCS > 서버(`/metrics`), 영역 crate `apps/simi-gcs`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P1
- 현재: Prometheus 텍스트로 링크·기체·명령·HTTP 응답 시간·로그 버림·기록 쓰기·동반 컴퓨터 AI·작업·스레드풀 큐를 낸다. 수집기는 기동마다 파일로 건네는 토큰으로, 사람은 운용자 로그인으로 읽는다. `GET /metrics` (코드: `backend/api/prometheus_metrics.py`, `backend/api/metrics_scrape_token.py`)
- 문제:
  - 지표 일부가 Python 구조 그대로다(`gcs_bus_rx_backlog`, `gcs_threadpool_queue_depth`, `gcs_bus_rx_coalesced_total`). 새 실시간 코어에는 그 큐가 없다 (분석: `docs/research/findings.md` 실시간 코어 절)
- 개선:
  - 이름은 대시보드 호환을 위해 유지하되 Python 전용 지표를 기체 actor 메일함 깊이, `broadcast` 뒤처짐으로 버린 수, writer actor 대기열로 바꾼다
  - 수집 토큰 방식과 "인증 없는 조회를 새로 열지 않는다" 방침은 그대로 (이슈 #440)

### 신뢰 키·AI 설정

#### PLT-28 AI 성능 기준과 모델 저장 위치
- 제품·위치: GCS > 설정 > 보안·AI(지금 고급), 영역 crate `fleet-models`
- 사용자: 운용자(읽기), 관리자(쓰기)
- 구분: 개선
- 우선순위: P0
- 현재: 기체 AI 상태 판정의 성능 저하 기준(지연 80 ms, fps 비 0.8, 손실 5%)과 모델 저장 폴더(용량 표시, 옮기기)를 보고 바꾼다. 읽을 때 신뢰 키 목록도 함께 준다. `GET /settings/ai`, `PUT /settings/ai/thresholds`, `PUT /settings/ai/model-store`. 화면 `setup/ai_settings_section.tsx`, `setup/ai_thresholds_draft.ts`
- 문제:
  - 값이 GCS 설정 파일(`ai` 절)에 있고 `.env` 키를 한 번 들여오는 표시(`legacy_keys_imported`)까지 들고 있다 (코드: `backend/platform/bootstrap_config.py::AiSettings`)
- 개선: 값은 `fleet-models` 표로 옮기고 화면은 AI 작업 공간의 설정 탭과 설정 > 보안·AI 두 곳에서 같은 부품을 쓴다. `.env` 들여오기는 없다. 모델 폴더 옮기기 중 바쁨(`store_busy`)·용량 부족 거절은 그대로

#### PLT-29 AI 모델 서명 신뢰 키
- 제품·위치: GCS > 설정 > 보안, 영역 crate `fleet-models`
- 사용자: 관리자
- 구분: 유지
- 우선순위: P0
- 현재: 모델 서명을 검증할 Ed25519 공개키(PEM 또는 base64)를 더하고 뺀다. 재기동 없이 다음 검증부터 쓴다. 화면에는 지문(sha256)만. `POST /settings/ai/trusted-keys`, `DELETE /settings/ai/trusted-keys/{key_id}`. 화면 `setup/ai_signing_keys_card.tsx`
- 문제: 없음
- 개선: 그대로. 키 추가·삭제를 감사 기록(PLT-25)에 남긴다

#### PLT-30 드론 SW 서명 신뢰 키
- 제품·위치: GCS > 설정 > 보안, 영역 crate `fleet-deploy`
- 사용자: 운용자(읽기), 관리자(쓰기)
- 구분: 유지
- 우선순위: P0
- 현재: 드론 SW 릴리스 서명 공개키를 보고 더하고 뺀다. `GET/POST /settings/drone-release-keys`, `DELETE /settings/drone-release-keys/{key_id}`. 화면 `setup/drone_release_keys_card.tsx`
- 문제: 없음
- 개선: 그대로. 저장 위치만 GCS 설정 파일에서 `fleet-deploy` 표로. release digest 계산은 `simi-wire` golden 시험을 따른다

### AI 도우미

#### PLT-31 도우미 대화 한 턴
- 제품·위치: GCS > 도우미 패널(오른쪽, Ctrl+E), 영역 crate `assistant`
- 사용자: 운용자, 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 말 한 마디(최대 500자)와 화면 맥락(주소, 기체, 소티, 비교 소티, 열린 카드)을 보내면 답글, 근거가 맞는 사실, 추정, 다음 확인, 화면 이동, 승인 카드, 보고서를 받는다. LLM 없는 빠른 길(화면 이동, 기체 명령 요청 거절)이 먼저 돈다. 답글의 숫자·식별자가 이번 턴 도구 결과에 없으면 답글을 버린다. 턴 상한 60 s, 대화는 주인만 닫는다. `POST /assistant/turns`, `DELETE /assistant/conversations/{conversation_id}`. 화면 `assistant/AssistantAside.tsx`, `assistant/AssistantAnswer.tsx`, `assistant/assistant_context.ts`, `assistant/assistant_navigation.ts`
- 문제:
  - 근거 대조가 맞는 답도 버린다. "지난주(10월 19일~25일)", "최근 7일", 상대 시각 같은 날짜 숫자가 결과에 없다고 답이 통째로 사라지고 칩만 남았다 (이슈 #377, #431, 코드: `backend/assistant/answer_evidence.py`)
  - 도구가 GCS 자기 HTTP 라우트를 프로세스 안에서 다시 부른다 (분석: `docs/research/findings.md`, 구조: 영역과 소유 데이터 도우미)
  - 화면 이동 허용 목록이 서버와 화면에 따로 있고 시험으로 맞춘다 (코드: `backend/assistant/assistant_screens.py`, `frontend/src/assistant/assistant_navigation.ts`)
- 개선:
  - 근거 보관소에 턴 맥락(현재 현지 시각, 시간대, 질문의 기간을 서버가 해석한 시작·끝 날짜)을 근거 행으로 넣는다. 날짜 숫자도 같은 대조 규칙으로 통과하고, 대조 규칙 자체는 약하게 하지 않는다
  - 답을 버렸을 때는 빈 칸 대신 "근거와 맞지 않는 숫자가 있어 답을 숨겼습니다"와 버린 이유, 다시 묻기 버튼을 보인다(원칙: 상태는 정직하게)
  - 도구는 각 영역의 공개 서비스 함수를 사용자 계정으로 부른다. 비밀 칸 제거, 상한은 그대로
  - 화면 이동 목록은 Rust의 화면 enum에서 생성해 화면과 공유한다
  - 기체 명령 요청은 LLM 전에 거절하는 빠른 길을 그대로 둔다

#### PLT-32 도우미 공급자와 작업별 모델
- 제품·위치: GCS > 설정 > AI 도우미, 영역 crate `assistant`
- 사용자: 운용자(읽기), 관리자(쓰기)
- 구분: 개선
- 우선순위: P0
- 현재: Claude Code·Codex 공급자를 켜고 끄고, 작업 종류(조회, 해설, 요약, 이미지)마다 공급자·모델·도구 사용을 정한다. 이 PC에 CLI가 깔렸는지·로그인됐는지 상태를 함께 보인다. `GET /assistant/settings`, `PUT /assistant/settings`. 화면 `setup/assistant_settings_card.tsx`, `setup/assistant_settings_queries.ts`
- 문제:
  - 값이 GCS 설정 파일 `assistant` 절에 있어 다른 설정과 함께 읽고 쓴다 (코드: `backend/platform/bootstrap_config.py::AssistantSettingsSection`)
  - CLI 설치·로그인 상태를 셸에 못 닿으면 "쓸 수 있다"로 둔다. 화면이 실제 상태를 모른다 (코드: `backend/api/routers/assistant.py::installed_provider_status` 주석)
- 개선:
  - 도우미 설정을 `assistant` 표로 옮긴다
  - 공급자 상태를 설치됨·로그인됨·셸에 닿지 못함(모름)으로 나눠 보이고, 모름일 때 데스크톱 앱을 켜라고 안내한다(원칙: 상태는 정직하게)

#### PLT-33 도우미 도구 통로(MCP)와 도구 등록부
- 제품·위치: GCS > 서버 내부(이 PC의 도우미 CLI 전용), 영역 crate `assistant`
- 사용자: 운용자, 관리자(간접)
- 구분: 개선
- 우선순위: P0
- 현재: 이 PC에서 띄운 CLI만 대화 자격으로 JSON-RPC 도구를 부른다. 브라우저 헤더가 있으면 거절, 본문 16 KiB, 호출마다 사용자 세션을 다시 확인하고 로그아웃·만료·역할 변경이면 대화를 닫는다. 부를 수 있는 도구는 등록부의 약 50개뿐이고, 앱의 모든 쓰기 라우트는 금지·카드·부작용 없는 조회로 사람이 분류해 둔다. HOOK `/api/v1/assistant/mcp` (코드: `backend/api/routers/assistant_mcp.py`, `backend/assistant/assistant_tool_registry.py`, `backend/assistant/assistant_forbidden_routes.py`)
- 문제:
  - 새 쓰기 라우트가 분류표에 없으면 시험이 실패하는 구조라 다른 영역 작업 때마다 도우미 시험이 깨졌다 (이슈 #635, 시험: `tests/assistant/test_assistant_tool_registry.py`)
  - 분류가 (메서드, 경로) 문자열 표다. 경로가 바뀌면 표와 실제가 조용히 어긋날 수 있다 (코드: `assistant_forbidden_routes.py::FORBIDDEN_ROUTES`)
- 개선:
  - 각 영역 라우터 정의에 도우미 분류(금지, 카드, 조회)를 필수 속성으로 붙인다. 빠지면 빌드가 실패하고 표를 따로 두지 않는다. 기본값은 없다(애매하면 금지)
  - 기체·탑재 컴퓨터에 닿거나 펜스·서명 키·링크를 바꾸는 쓰기는 금지라는 기준은 그대로
  - 로컬 전용, 브라우저 거절, 대화 자격 재확인, 본문 상한은 그대로

#### PLT-34 승인 카드
- 제품·위치: GCS > 도우미 패널 카드, 영역 crate `assistant`
- 사용자: 운용자, 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 도우미는 쓰기를 제안만 한다. 카드 종류는 시뮬 시작·정지, 파라미터 쓰기, AI 배포, GCS 설정, 재점검 임무, 기준 설정이고 한 턴 최대 5장. 바뀌기 전 값은 이번 턴 도구 결과에서만 온다. 화면이 만료·관리자 전용·무장 중·낡은 상태를 보고, 승인하면 카드의 요청을 그 사람 세션으로 하나씩 보내 첫 실패에서 멈춘다. 안전 파라미터가 섞인 변경은 사람이 검토할 화면으로 넘기는 카드가 된다. API 없음(카드 안의 요청은 각 영역 API). 화면 `assistant/AssistantApprovalCard.tsx`, `assistant/assistant_card_gate.ts`, `assistant/assistant_card_requests.ts`, `assistant/assistant_card_routes.ts`, `assistant/AssistantHandoffCard.tsx`
- 문제:
  - 카드에 요청이 여럿이면 중간 실패 때 앞의 것만 적용된 채 남는다 (코드: `frontend/src/assistant/assistant_card_requests.ts` "첫 실패에서 멈춘다")
  - 승인 직전 값이 카드를 만든 뒤 바뀌었는지는 화면 판정뿐이다. 서버는 그 사이 바뀐 값을 모른 채 쓴다 (코드: `frontend/src/assistant/assistant_card_gate.ts`)
  - 카드가 부를 수 있는 라우트 표가 화면과 서버에 따로 있다 (시험: `tests/assistant/test_assistant_card_screen_routes.py`)
- 개선:
  - 서버가 카드를 id로 보관하고 `POST /assistant/cards/{id}/approve`로 실행한다. 실행은 승인한 사람의 계정으로 각 영역 공개 함수를 부르므로 권한, `ArmedGuard`, 명령 안전 규칙이 일반 화면 조작과 똑같이 걸린다
  - 실행 전 카드의 "바뀌기 전 값"을 현재 값과 대조해 다르면 409 `card_stale`로 아무것도 쓰지 않는다. 결과는 단계별(적용, 건너뜀, 실패)로 돌려준다
  - 화면 쪽 라우트 표를 없앤다. 카드 금지 대상(기체 명령, 임무 업로드, 펜스, 보정)은 그대로 카드로도 열 수 없다
  - 카드는 제안일 뿐이고 쓰기는 사람이 승인할 때만 일어난다는 원칙은 그대로
- 안전: B(파라미터 쓰기, AI 배포는 승인 실행에서도 `ArmedGuard`)

#### PLT-35 음성 입력과 읽어 주기
- 제품·위치: GCS > 도우미 패널 마이크, 영역 crate `assistant`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P1
- 현재: 마이크로 말하면 WAV를 서버의 Whisper(CTranslate2) 모델이 받아쓴다. 답은 이 PC에 깔린 한국어 음성으로만 읽는다(네트워크 음성 금지). 말로 승인할 수 있는 카드는 시뮬 시작·정지뿐이고 예·아니요는 고정 표로 판정한다. `POST /assistant/transcriptions`. 화면 `assistant/use_assistant_voice.ts`, `assistant/assistant_voice_machine.ts`, `assistant/assistant_voice_speaker.ts`, `assistant/assistant_voice_confirmation.ts`
- 문제:
  - 음성 모델은 따로 받아 두어야 하고 없으면 503 `speech_model_missing`이다. 설치 직후 운용자는 마이크가 왜 안 되는지 모른다 (코드: `backend/api/routers/assistant.py::post_transcription`)
- 개선:
  - `ct2rs`로 기존 모델과 `no_speech_prob` 환각 필터 의미를 그대로 옮긴다(구조: 기술 스택 음성)
  - 시스템 점검(PLT-12)에 음성 모델 줄을 넣고, 패널은 모델이 없으면 마이크를 끄고 이유를 적는다
  - 말로 승인하는 범위(시뮬 시작·정지)를 넓히지 않는다. 말 승인도 버튼과 같은 판정을 지난다
  - 교체 끝 조건(단계 7)에 음성이 들지 않아 P1

#### PLT-36 비행 보고서 만들기
- 제품·위치: GCS > 도우미 패널 보고서 카드, 영역 crate `assistant`
- 사용자: 운용자, 관리자
- 구분: 유지
- 우선순위: P1
- 현재: 소티 하나(재점검 비행 포함) 또는 하루(기체로 좁힘) 범위의 비행 기록 읽기를 묶어 HTML 보고서를 만든다. 새 탭으로 열어 인쇄하거나 파일로 저장하고 서버에는 남기지 않는다. API 없음(턴 응답의 `report`). 화면 `assistant/AssistantReportCard.tsx`, 코드 `backend/assistant/flight_report_tool.py`
- 문제: 없음
- 개선: 그대로. 보고서 값은 검토 영역(rec)의 공개 함수로 읽는다

#### PLT-37 도우미 CLI 실행 위임
- 제품·위치: GCS > 데스크톱 셸(Tauri), 영역 crate `cli-sandbox`
- 사용자: 운용자, 관리자(간접)
- 구분: 개선
- 우선순위: P0
- 현재: 개발 모드는 백엔드가 `claude`·`codex` CLI를 직접 띄운다. 설치판은 서비스 계정이라 사용자 로그인을 못 쓰므로 사용자 세션의 데스크톱 셸이 named pipe로 받아 정해진 CLI를 정해진 인자 모양으로만 띄운다. 지침은 파일로 넘긴다. API 없음 (코드: `backend/assistant/desktop_shell_cli_host.py`, `backend/assistant/local_cli_host.py`)
- 문제:
  - 서비스 계정은 사용자 PATH·홈·CLI 로그인 정보에 닿지 못한다 (이슈 #465)
  - 지침을 명령줄 인자로 넘기다 Windows 한도(32,767자)를 넘어 요약 질문이 전부 실패했다 (이슈 #616)
  - argv 허용목록과 Job Object 코드가 Python 백엔드와 Rust 셸에 따로 있다 (분석: `docs/research/findings.md` 도우미 절)
- 개선:
  - argv 허용목록과 Job Object spawn을 `cli-sandbox` crate 하나로 두고 백엔드와 셸이 함께 쓴다(구조: 저장소 구조)
  - pipe wire는 바이트 그대로 유지하고 기존 벡터(`deploy/windows/desktop_app/shell/tests/fixtures/assistant_bridge_vectors.json`)로 시험한다
  - 지침 파일 전달(`--system-prompt-file`)과 실제 지침으로 만든 명령줄 길이 시험을 그대로 둔다
  - 임의 명령 실행 통로를 만들지 않는다

### 앱 틀

#### PLT-38 알림함과 토스트
- 제품·위치: GCS > 헤더 벨(알림함), 화면 아래 토스트, 영역 crate `web/apps/gcs`
- 사용자: 운용자, 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 활성 경보(텔레메트리 파생)와 지나간 일을 한 목록으로 합친다. 같은 경보가 3대 이상이면 한 건으로 묶고(예: 통신 두절 12대), 켜지면 토스트·소리·줄 강조, 풀리면 이력에 남긴다. 이력은 최대 50건, 이 브라우저 메모리에만 있다. 사건의 행동 링크로 해당 화면에 간다. API 없음(운용 WS 소비). 화면 `app/NotificationCenter.tsx`, `app/NotificationToasts.tsx`, `app/use_operator_events.ts`, `app/active_alert_bundles.ts`, `app/notice_announcer.ts`
- 문제:
  - 이력이 브라우저 메모리에만 있어 새로 고침하거나 다른 PC에서 열면 지나간 경보가 사라진다 (코드: `frontend/src/app/notification_store.ts` 머리말)
  - 경보 판정이 화면에서 텔레메트리 값으로 다시 이뤄진다. 서버 경보와 화면 경보가 다른 규칙이 될 수 있다 (코드: `frontend/src/telemetry/active_alerts.ts`)
- 개선:
  - 경보는 기체 actor의 경보 판정(구조: 실시간 코어 3단계) 결과를 WS로 받아 그대로 보인다. 화면은 묶기·표시만 한다
  - 지나간 경보는 운용 영역의 사건 기록(비행 사건)에서 읽어 새로 고침에도 남게 한다
  - 관리자 알림(가입 신청, 디스크 부족, 백업 미룸)을 같은 알림함에 넣는다
  - 묶기 기준, 심각도 하나가 아이콘·색을 정하는 규칙, 움직임 줄이기 설정 존중은 그대로

#### PLT-39 알림 선호
- 제품·위치: GCS > 설정 > 알림, 영역 crate `accounts`(선호 저장), `web/apps/gcs`
- 사용자: 운용자, 관리자
- 구분: 개선
- 우선순위: P1
- 현재: 위험 소리(기본 켬), 주의 소리(끔), 웨이포인트 토스트(끔), 성공 토스트(켬)를 이 브라우저 localStorage에 둔다. API 없음. 화면 `setup/SettingsNotificationsPage.tsx`, `app/notification_preferences.ts`
- 문제:
  - 다른 선호는 계정에 있는데 이것만 브라우저에 있어 기기를 바꾸면 기본값으로 돌아간다 (코드: `frontend/src/app/notification_preferences.ts`)
- 개선: 계정 선호(PLT-06 `PATCH /me/preferences`)로 옮긴다. 위험 소리는 끌 때 한 번 더 묻는다(원칙: 안전이 편의보다 앞섬)

#### PLT-40 API 오류 표시와 재시도
- 제품·위치: GCS·Studio 공통 > 모든 화면, 영역 crate `web/packages/ui`, `web/packages/api-*`
- 사용자: 운용자, 관리자, 엔지니어
- 구분: 개선
- 우선순위: P0
- 현재: 5xx와 네트워크 오류만 재시도하고 4xx·401은 재시도하지 않는다. 조회 실패를 알림으로 모아 보인다. 오류 봉투 `{detail: {code, message, errors, params}}`의 `code` 문자열로 화면이 분기한다. 화면 `app/query_client.ts`, `app/query_failure_notices.ts`, `app/InlineNotice.tsx`, `app/ErrorBoundary.tsx`
- 문제:
  - OpenAPI에 오류가 전부 일반 4XX/5XX라 화면이 코드 문자열을 손으로 맞춘다. 서버가 코드를 바꾸면 화면이 조용히 일반 실패로 떨어진다 (구조: 기술 스택 API 계약)
- 개선:
  - 영역별 닫힌 오류 enum을 생성 클라이언트 타입으로 받고, 화면 문구 카탈로그가 모든 코드를 덮는지 타입 검사로 본다
  - 막은 이유(무장 기체 목록, 칸별 오류)를 그대로 보여 주는 규칙을 공용 부품 하나로(원칙: 안전이 편의보다 앞섬, 막은 이유를 보여 준다)
  - 재시도 규칙은 그대로

#### PLT-41 같은 화면 중복 열림 감지
- 제품·위치: GCS > 모든 화면, 영역 crate `web/apps/gcs`
- 사용자: 운용자
- 구분: 유지
- 우선순위: P1
- 현재: 같은 GCS 화면이 다른 탭에도 열려 있으면 BroadcastChannel로 알아채고 알린다(5 s ping, 90 s 만료). API 없음. 화면 `app/duplicate_window_watch.ts`
- 문제: 없음
- 개선: 그대로. 두 창에서 같은 기체에 명령을 보내는 혼선을 줄이는 안내다

#### PLT-42 데스크톱 셸 종료 확인
- 제품·위치: GCS > 데스크톱 셸(Tauri) 종료, 영역 crate `web/apps/gcs`, 데스크톱 셸
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 셸이 종료할 때 화면이 window에 놓은 함수로 무장·비행 중·확인 불가 기체 목록을 읽어 바로 끌지 물을지 정한다. 화면이 답하지 못한 것도 값으로 본다. 링크 끊김·시뮬 여부도 함께 보인다. API 없음. 화면 `app/shell_quit_probe.ts`, 셸 `deploy/windows/desktop_app/shell/src/quit_probe.rs`
- 문제:
  - 기체 목록을 화면이 가진 텔레메트리 사본에서 판정한다. 화면이 닫혀 있거나 WS가 끊기면 셸이 판정 근거를 잃는다 (코드: `frontend/src/app/shell_quit_probe.ts`)
  - 판정 규칙이 서버의 `ArmedGuard`와 별개다 (구조: 부록 B 규칙 한 벌)
- 개선:
  - 셸이 서버의 `ArmedGuard` 결과를 직접 묻는다(`GET` 한 개, 로컬 전용). 화면이 없어도 같은 답을 받는다
  - 서버에 닿지 못하면 확인 불가로 보고 종료를 확인받는다(fail closed)
- 안전: B(설치기 업그레이드와 종료)

#### PLT-43 설치·업그레이드 관문
- 제품·위치: GCS > 설치기, 영역 crate `apps/simi-gcs`, `simi-store`
- 사용자: 관리자
- 구분: 개선
- 우선순위: P0
- 현재: 업그레이드는 8단계(무장 확인, 서비스 정지, PG 덤프, 파일 교체, 별도 프로세스 마이그레이션, 서비스 기동 등). 서비스 정지 뒤 남은 프로세스 때문에 실패하고 되돌리기도 실패한 일이 있었다. API 없음 (시험: `tests/deploy/test_windows_upgrade_checks.py`, 이슈 #492)
- 문제:
  - 단계가 많고 PG·venv·서비스 런처 단계가 실패 지점을 늘린다 (분석: `docs/research/findings.md` 저장소 절)
- 개선:
  - 무장 또는 상태 모름 기체가 있으면 진행하지 않는다(`ArmedGuard`, `/health/ready` 대신 전용 로컬 조회)
  - 서비스 정지, `VACUUM INTO` 사본, exe 교체, 기동 때 자동 마이그레이션, 실패하면 사본과 이전 exe로 되돌림(구조: 프로세스와 배포 업그레이드)
  - 같은 DB에 GCS 둘이 붙는 것은 파일 락으로 막고 상태(PLT-26)에 보인다
  - 설치기가 개인 네트워크용 방화벽 규칙(HTTP API, 전송, MAVLink 수신, 영상)을 넣는다. 다른 PC의 시뮬 PC가 붙이기 API로 닿아야 하기 때문이다(STU-49)
- 안전: B(설치기 업그레이드와 종료)

### 영역 요약
- 저장소를 내장 SQLite 하나로 바꾸면서 PG 연결·스키마 올리기·이중 계정 저장소·기동 전 마이그레이션 화면과 코드를 버리고, 그 자리를 상태 표시와 자동 마이그레이션으로 채운다.
- 설정 한 문서를 주인 영역별로 나누고 설정 화면 분류를 주제별로 다시 짠다. 고급 칸과 쓰이지 않는 운용 도메인을 없앤다.
- 재기동·복원·백업·셸 종료·업그레이드가 모두 같은 `ArmedGuard`를 지나게 하고, 재기동이 필요했던 링크·영상 설정은 actor로 즉시 반영해 재기동 자체를 줄인다.
- 화면과 서버에 따로 있던 목록(마법사 단계, 설정 칸, 화면 이동, 카드 라우트, 도우미 분류, 오류 코드)을 Rust 정의 하나에서 생성해 동기화 시험을 없앤다.
- 도우미는 근거 대조와 카드 원칙을 지키면서, 카드 실행을 서버로 옮겨 낡은 값 대조와 단계별 결과를 주고, 맞는 답이 버려지던 날짜 문제를 근거 쪽에서 푼다.
- 감사 기록을 표 하나로 합치고 화면을 붙여, 관리자가 누가 무엇을 바꿨는지 현장에서 확인할 수 있게 한다.
