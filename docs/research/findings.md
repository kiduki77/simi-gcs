# 기존 dx-sky_gcs 분석 요약 (2026-12-07)

- 원본: `C:/workspace/01_company/gcs/old/dx-sky_gcs` (Python FastAPI 백엔드 13.6만 줄, React 프론트 16.5만 줄, 테스트 12.4만 줄)
- HTTP 연산 342개(openapi.json 경로 292개) + WS 3개, 마이그레이션 56개, 프론트 계약 `frontend/src/api/openapi.json`(정규화 OpenAPI, 868 KB) + `schema.d.ts`

## 실시간 코어 (comms·telemetry·commands)

- pymavlink가 블로킹이라 링크마다 OS 스레드 + `threading.Lock` + `concurrent.futures.Future` + `RxEventQueue`(sysid 레인, latest-wins 합치기) + `call_soon_threadsafe`가 있다. tokio 링크 태스크 + 기체 actor로 없어지는 층.
- 이벤트버스(`backend/platform/eventbus.py`, 27줄)는 정확한 타입 매칭, 등록 순서대로 순차 await, 격리 없음. 저장소가 경보보다 먼저 구독돼야 하는 순서 의존이 있다.
- WS `vehicles_snapshot`은 2 Hz 전체 스냅샷(diff 아님), 버스를 구독하지 않고 저장소를 폴링, 프레임은 주기당 한 번 만들어 공유.
- 기체 신원은 sysid 하나. 링크 여러 개가 같은 sysid를 나를 수 있고 우선순위(primary 10, secondary 50, recovery 90, 서명 −5)로 경로를 고른다.
- 명령: 단일 비행 future `(sys, cmd, comp)`, 재전송 없음, ACK 3 s, `IN_PROGRESS`는 수락.
- 동반 에이전트 collect stream이 두 번째 텔레메트리 원천. served 기체는 MAVLink 디코더 출력을 막고 폴백이 없다.
- PX4/ArduPilot 차이: 모드 인코딩, goto/takeoff 고도 프레임(PX4는 AMSL), CONDITION_YAW는 ArduPilot 전용, 정지 모드 BRAKE/LOITER, PX4 set_current는 메시지로, 모터 시험 ACTUATOR_TEST/DO_MOTOR_TEST, PX4는 SET_MESSAGE_INTERVAL 필요.
- 안전 불변식 25개(출처 포함)는 탐색 보고 원문을 아키텍처 문서 부록으로 옮긴다. 대표: 비행 중(alt>1 m) disarm 차단, 3 s 지난 텔레메트리는 모름, 지오펜스 5 m 클램프, 펌웨어 모르면 거부, sysid 충돌이면 전송 거부, 서명 링크는 FC 시각 확인 전 거부.
- 동등성 오라클: `tests/commands/test_commands.py`(123), `tests/comms/test_comms_adapter.py`(86), `tests/telemetry/test_telemetry.py`(125), `tests/e2e/*`(HTTP로 몰아서 Rust에도 그대로 쓸 수 있다).

## fleet·드론 계약

- wire 정규 JSON은 RFC 8785가 아니다. Python `json.dumps(sort_keys=True, separators=(",",":"), ensure_ascii=False, allow_nan=False)`이고 float는 Python repr(`1.0`, `1e-07`, `1e+21`). `serde_jcs` 쓰면 모든 digest가 깨진다. rfc8785는 GCS 임무 해시에만.
- config digest는 pydantic `model_dump(mode="json")` 결과에 묶여 있다. 있는 키·null 키·int/float 구분까지 맞춰야 한다.
- 서명 요청: Ed25519, 9줄 정규 문자열(`dxsky-v1`, device_id, METHOD, raw_path, raw_query, content-type 소문자, timestamp, nonce, sha256(body)). raw_path를 정규화하지 않고 서명한 그대로 보낸다. 응답 서명은 오류 응답까지 포함, 파싱 전에 검사.
- TLS는 Ed25519 자체서명 인증서, 공개키 pin. 인증서 DER을 바이트 단위로 맞춰야 한다(rcgen 확인 또는 TBS 직접 작성).
- 봉투 암호화: X25519 → HKDF-SHA256 → AES-256-GCM. 페어링 KDF scrypt(log2N 15, r 8, p 1, 32 바이트).
- 시험 벡터: `tests/platform/contract-vectors.json`(드론 저장소와 바이트 동일), `tests/fleet/vectors-collect-live.json`, `tests/model_registry/vectors-ai.json`, release bundle 바이트 시험. Rust 첫날 golden test로.
- 리스너 셋: 브라우저 API 8000, 전송 리스너 8010(TLS 전용, 드론이 Bearer 티켓으로 당겨 감), 드론 에이전트 8765.
- SITL은 docker CLI를 asyncio subprocess로. 기체마다 오토파일럿 SITL + Gazebo + 동반 컨테이너, 동반은 컨테이너 안에서 `dxsky_setup pair --json`으로 자동 페어링.
- AI 배포와 OTA의 작업 수명주기가 거의 복제다. 하나의 job/rollout/ticket 엔진으로 합칠 수 있다.
- 정적 데이터: 파라미터 메타데이터 6.7 MB(7파일), 부품 카탈로그 4.2 MB(JSON 12 + webp 168), airframe baseline 20 KB.
- 제안 crate(빌드 순서): wire → identity → agent-link → registry → config → deploy → model-registry(ONNX 검사는 처음엔 사이드카) → mav-setup → vehicle-catalog(마지막) → sim-orchestrator(마지막, 별도 바이너리 후보).

## 임무·공간·기록·영상·도우미

- pyproj는 실제로 4326↔5179(UTM-K)만 쓴다. 5186은 호출자 없음. 손으로 짠 Krüger TM 또는 `proj4rs`(순수 Rust).
- rasterio는 단일 밴드 EPSG:4326 GeoTIFF 읽기, 폴리곤 래스터화, 마스크 벡터화 3곳뿐. `tiff` + GeoKey 파싱 + `geo-rasterize`.
- shapely는 25파일에서 사실상 전부 쓴다(mitre/flat/single-sided buffer, buffer(0) 수리, minimum_clearance, STRtree 등). 판정 golden이 걸려 있어 순수 Rust `geo`로는 결과가 달라진다. 처음엔 `geos` crate(GEOS 바인딩), 단순 경로부터 `geo`로.
- numpy는 대부분 평범한 배열 계산. 어려운 곳: COLMAP 정렬 SVD/Umeyama, Whisper log-mel FFT, 히스토그램. `ndarray`/`nalgebra`/`realfft`.
- opencv: 녹화 영상 타임스탬프+1 Hz 썸네일(ffprobe/ffmpeg CLI로), 작은 형태학 연산 4개(`imageproc` 또는 직접).
- ctranslate2 Whisper: `ct2rs`로 기존 CT2 모델 유지. no_speech_prob 의미가 환각 필터에 걸려 있다.
- COLMAP은 이미 외부 exe. Python 자식 프로세스만 없애고 Rust에서 Job Object로 직접 띄운다.
- GIL 회피용 ProcessPoolExecutor 레인이 6개 이상. rayon/spawn_blocking + 레인별 세마포어로.
- 도우미 도구가 자기 HTTP 라우트를 in-process httpx로 다시 부른다. Rust에선 서비스 함수 직접 호출(등록부·비밀 제거·상한은 유지).
- 도우미 CLI 실행: 개발은 직접 spawn, 제품은 서비스 계정이라 Rust 데스크톱 셸의 named pipe로 위임. 백엔드가 Rust가 되면 argv 허용목록·Job Object 코드를 셸과 crate 하나로 공유.
- 보존할 파일 형식: 소티 아카이브(`sortie.json`, `events.jsonl`, `channels/*.jsonl`, 지문 디렉터리, `.partial` 재개), MBTiles + `gcs_regions`, 지형 패키지, 저장 임무 JSON(`dx-sky-gcs.saved-missions` v1), Ordered Mission Schema 0.2, pipe wire(`assistant_bridge_vectors.json`).
- 영상은 제어면만. MediaMTX http auth 훅, 경로 설정 재주입, kick. 영상 바이트는 백엔드를 안 지난다.
- 판정 golden 해시는 언어 간에 맞을 수 없다. Python으로 섹션 값을 덤프해 허용오차 비교. 포팅 전에 Python 출력(to_metric 쌍, 계획 경로, 지형 샘플, 형태학 마스크, log-mel)을 JSON fixture로 떠 둔다.
- 열린 질문: EPSG:5186 필요 여부, GLO-30 온라인 폴백 유지 여부, COLMAP 빠른 재구성의 제품 포함 여부.

## 저장소·플랫폼·배포

- PG를 고른 이유 셋(텔레메트리 40행/s, 파티션 drop, 별도 relay 동시 쓰기, 결정서 `2026-08-21_edge_storage_architecture.md` §7)이 다 사라졌다. 마이그레이션 `290cd0b7ea9c`(2026-10-01)가 텔레메트리 표를 지웠고 relay·중앙 동기화(`sync_change_log`)는 만든 적 없다.
- 표 57개(이름 있는 50 + 생성 `sortie_*` 7). 소티 일괄 적재를 빼면 정상 쓰기는 초당 1행 미만, 설정·등록부 성격. SQLite WAL 단일 writer에 맞는다.
- 가장 큰 표는 파생 캐시(`sortie_*` 채널, 31분 소티당 약 42 MB)인데 pg_dump가 백업하고, 정작 원본 아카이브 파일은 백업 번들에 없다(복원하면 경로만 남은 행).
- PG 전용 SQL은 약 19곳(uuid[] ANY, FILTER, jsonb, array_agg, advisory lock, FOR UPDATE 9파일, ON CONFLICT 17파일). 나머지는 partial unique index(SQLite도 된다), JSONB, UUID.
- advisory lock 7곳은 단일 프로세스면 프로세스 안 mutex + 파일 락으로.
- PG 때문에만 있는 코드 5천 줄 이상: storage_switch, storage_candidates, docker_exec_backup, restore의 DB 교체, startup_migration 별도 프로세스, 설치기의 PG·PostGIS·venv 단계, 서비스 런처, 화면의 저장소 연결 UI(`storage_connection_panel.tsx` 495줄 등), "저장소 없음" 이중 모드(501 `storage_disabled`).
- 인증: 로그인은 Bearer 토큰, WS/스트림은 쿠키 `sync_gcs_session`. 역할 admin|operator, 상태 pending|approved|rejected, scrypt(N=2^14), 세션 idle 8 h / 절대 24 h, 30 s마다 touch 동기화.
- 파일 저장소(`%ProgramData%\DX-Sky GCS\var`): basemap.mbtiles(이미 SQLite), companion-archive(원본), model-artifacts, drone-releases, software-updates, part-photos, terrain, speech-model, quick-reconstruction, operation journal, gcs-identity.key, gcs-secrets.json, gcs-config.json.
- Windows 배포: WinSW 서비스 3개(PG 5433, MediaMTX 8554/8889/8189/9997, GCS 8000/8010), 방화벽 MAVLink 14600–14849, 비컨 14549. Tauri 셸이 서비스 순서 기동 + 도우미 pipe. 업그레이드 8단계.
- 단일 Rust 바이너리 + SQLite면 서비스는 GCS 하나(+MediaMTX), 업그레이드는 exe 교체 + 열 때 자동 마이그레이션 + 사전 `VACUUM INTO` 사본.
- 기존 고객 PG 데이터가 있으면 한 번 쓰는 PG→SQLite 이관기가 필요하다. 소티 캐시는 이관하지 않고 파일에서 다시 만든다.
