## 실시간 운용 (ops)

- 범위: 기체 상태 실시간 보기, 명령, 경보·준비 상태, 지오펜스, MAVLink 링크, 영상 제어면과 탐지 스트림, 운용 지도·기체 목록 화면.
- 옛 경로 표기는 `/api/v1/...` 그대로다. 새 API는 `/api/ops/v1` 아래에서 Rust가 다시 정한다(구조: 프로세스와 배포).
- 옛 연산 25개 + WS 3개 + HOOK 1개를 아래 기능에 하나씩 묶었다. 대응표는 `parity/feature_map/ops.tsv`.

### 실시간 기체 상태

#### OPS-01 기체 상태 스트림
- 제품·위치: GCS > 운용(지도·기체 목록·인스펙터 전체), 영역 crate `ops-vehicle`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: WS `/api/v1/vehicles/stream`이 0.5 s마다 전체 스냅샷을 보낸다. 프레임 하나에 기체 상태, 시뮬 인스턴스, 활성 경보, 업로드된 임무 요약이 함께 들어 있다. 프레임은 주기마다 한 번 만들어 모든 연결이 나눠 쓴다. Origin 검사, 쿠키 인증, 세션 폐기 시 4401로 닫기, 전송 기한 2 s가 있다(코드: `backend/api/routers/vehicle_stream.py`, 화면 `frontend/src/telemetry/use_vehicle_stream.ts`).
- 문제:
  - 프레임 모양이 계약에 없다. 화면이 `VehicleState` dataclass를 손으로 베껴 쓴다(코드: `frontend/src/api/vehicle_wire_types.ts:1-3`). 백엔드 필드가 바뀌어도 빌드가 못 잡는다.
  - 서버가 이벤트를 받지 않고 저장소를 폴링한다(코드: `vehicle_stream.py:1-3`). 경보 판정은 저장소가 먼저 구독돼야 맞는 순서 의존이 있다(코드: `backend/telemetry/vehicle_alerts.py` `attach`의 주석).
  - 운용 모듈의 프레임에 플릿의 시뮬 인스턴스가 섞여 있다(코드: `vehicle_stream.py:45-50`). 새 구조에서 운용은 시뮬을 모른다(구조: 영역 사이의 공개 인터페이스, 의존 규칙).
- 개선:
  - 기체 actor가 reduce 끝에 `watch`로 게시한 스냅샷을 모아 2 Hz 전체 스냅샷으로 보낸다. 폴링과 구독 순서 의존이 사라진다(구조: 실시간 코어).
  - 메시지는 `OpsStreamMessage` enum 하나로 정하고 스키마를 생성해 `web/packages/api-ops`에서 타입으로 쓴다. 손으로 베낀 타입 파일은 없앤다(구조: 기술 스택 WS 계약).
  - 프레임 구성: `vehicles`(OPS-02와 같은 타입), `alerts`(OPS-11), `missions`(OPS-27), `server_time`(벽시계와 단조 시각 둘 다). 시뮬 인스턴스는 빼고 기체마다 `origin` 표시만 남긴다(OPS-28).
  - 메시지 로그 새 줄(OPS-04), 영상 스트림 상태 변경(OPS-21), 짐벌 지향 상태(OPS-10)를 같은 연결의 이벤트 메시지로 싣는다. 지금 화면이 5 s마다 따로 묻는 것들이다.
  - 느린 소비자는 지금처럼 전송 기한으로 끊는다. 재연결 규칙(0.5 s에서 5 s까지 배로, 4401이면 로그아웃)은 그대로 둔다(코드: `frontend/src/telemetry/reconnecting_socket.ts`).
- 안전: A-2 (신선도 판정의 근거 시각을 스냅샷에 실어야 한다)

#### OPS-02 기체 상태 조회
- 제품·위치: GCS > 운용, 도우미 도구, 영역 crate `ops-vehicle`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `GET /api/v1/vehicles`, `GET /api/v1/vehicles/{vehicle_id}`가 관측한 기체 상태와 읽을 때 계산하는 값(status, firmware_version, firmware_support, rtk_fix, pending_land_here)을 돌려준다(코드: `backend/api/routers/vehicle_management.py`, `backend/api/vehicle_payloads.py`). 화면 호출자는 없고 도우미 도구가 쓴다(코드: `backend/assistant/assistant_tool_registry.py:351`).
- 문제:
  - 응답 스키마가 `additionalProperties: true`인 빈 객체다(코드: `frontend/src/api/openapi.json`의 두 연산). 생성 클라이언트가 아무것도 알 수 없다.
  - 같은 기체를 경로마다 `{vehicle_id}`와 `{sysid}`로 다르게 부른다(코드: `openapi.json`의 readiness·diagnostics·identity-alert 경로).
  - 링크를 잃어도 마지막 관측을 지우지 않는 규칙이 있다(코드: `docs/core/contracts.md` 안전 절 "링크를 잃어도 관측을 지우지 않는다"). 이 규칙은 지켜야 한다.
- 개선:
  - `VehicleSnapshot`(ops-api의 불변 타입)을 그대로 응답 타입으로 쓴다. 필드마다 관측 시각을 싣는다(OPS-03).
  - 경로 변수는 `{sysid}` 하나로 통일한다. 기체 신원은 sysid 하나다(코드: `docs/research/findings.md` 실시간 코어).
  - status 파생 규칙(`derive_status`)은 기체 actor의 reduce 단계로 옮기고 시험으로 고정한다(코드: `backend/telemetry/vehicle_status.py`).
  - 도우미는 HTTP를 다시 부르지 않고 `VehicleStates` trait를 직접 부른다(구조: 영역과 소유 데이터, 도우미).

#### OPS-03 텔레메트리 원천 병합과 신선도
- 제품·위치: GCS > 운용(모든 값 표시), 영역 crate `ops-vehicle`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 신선도는 화면이 판정한다. 3 s 지나면 stale(기울임), 10 s면 Offline(값 대신 "—")이다(코드: `frontend/src/telemetry/stale_policy.ts`). 통신두절 경보도 화면이 만든다(코드: `frontend/src/telemetry/active_alerts.ts`, `docs/core/contracts.md` "경보 임계는 서버, 통신두절은 화면"). 동반 에이전트 collect stream이 맡은 기체는 MAVLink 디코더 출력을 막고, 스트림이 끊겨도 MAVLink로 돌아가지 않는다(코드: `backend/app.py:620-622`).
- 문제:
  - 같은 3 s 기준이 서버(명령 판정)와 화면(`STALE_AFTER_MS`) 두 곳에 있다. 화면 안에서도 GPS 방위 대체에 같은 상수를 다시 쓴다(코드: `frontend/src/telemetry/vehicle_snapshot_adapter.ts:60-68`).
  - 화면이 통신두절을 판정하는 이유는 서버 경보가 표본이 와야 돌기 때문이다(코드: `contracts.md` 같은 항목). 기체 actor는 자기 타이머가 있으므로 이 이유가 사라진다(구조: 실시간 코어).
  - 동반 스트림만 죽고 FC 링크는 살아 있어도 기체 값이 멈춘다. 동반 컨테이너가 죽자 기체 전체가 실패로 바뀐 사례가 있다(이슈 #386).
  - 링크가 끊긴 동안 펜스 판정이 멈춘 채 정상으로 보일 수 있다(이슈 #87).
- 개선:
  - 기체 actor가 필드 묶음(위치, 고도, 방위, 속도, 배터리, 시동, 모드)마다 관측 시각과 `fresh | stale | unknown` 판정을 스냅샷에 넣는다. 기준값(3 s, 10 s)은 `ops-vehicle` 한 곳에 둔다. 화면은 판정을 그대로 그린다(원칙: PRODUCT.md 3 상태는 정직하게).
  - actor 타이머가 기체 침묵을 판정해 `link_loss` 경보를 서버에서 낸다(OPS-11). 화면에 남는 판정은 GCS 서버 연결이 끊긴 경우 하나다(지금 `use_vehicle_stream.ts`의 5 s 정지 감지).
  - 원천 우선순위 병합을 reduce 2단계 규칙 하나로 만든다(구조: 실시간 코어 2). 동반 스트림이 정한 시간 넘게 조용하면 MAVLink 원천으로 돌아가고, 스냅샷에 지금 원천(`companion | mavlink`)과 바뀐 이유를 싣는다. 돌아간 사실은 경보로도 알린다.
  - 위치가 stale이면 펜스 판정 결과에도 `basis_stale`을 붙인다(OPS-16).
- 안전: A-2, A-4, A-20

#### OPS-04 기체 메시지 로그
- 제품·위치: GCS > 운용 > 인스펙터 로그, 영역 crate `ops-vehicle`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `GET /api/v1/vehicles/{vehicle_id}/messages?limit=`가 기체별 STATUSTEXT 최근 50줄(메모리)을 돌려준다. 화면은 10줄을 5 s마다 다시 묻는다(코드: `backend/telemetry/vehicle_message_log.py`, `frontend/src/fleet/VehicleInspector.tsx:206-209`).
- 문제:
  - PreArm 실패 같은 사유가 최대 5 s 늦게 보인다(코드: 같은 화면 파일의 폴링 주기). 시동 거부 사유를 바로 읽어야 하는 순간이다(원칙: PRODUCT.md 1 전달력).
  - 응답 스키마가 비어 있다(코드: `openapi.json`).
- 개선:
  - 새 줄은 OPS-01 연결의 이벤트로 바로 보낸다. REST는 처음 열 때 지난 줄을 채우는 용도로만 남긴다.
  - 줄마다 심각도, 벽시계 수신 시각, 단조 시각을 타입으로 싣는다. 여러 STATUSTEXT로 나뉜 PX4 문구를 묶어 한 줄로 보여 줄 수 있게 청크 정보도 싣는다(코드: `vehicle_message_log.py:15`의 주석).
  - 보관은 지금처럼 메모리 50줄이다. 오래 남길 기록은 사건 기록(rec 영역)이 가진다.

#### OPS-05 채널 실시간 패널
- 제품·위치: GCS > 운용 > 인스펙터 채널, 영역 crate `fleet-agent`(collect stream 허브), 조립 `apps/simi-gcs`
- 사용자: 운용자, 엔지니어
- 구분: 개선
- 우선순위: P1
- 현재: WS `/api/v1/vehicles/{vehicle_id}/channels/stream`에 화면이 `{type:"subscribe", channels:[{channel,max_hz}]}`를 보내면 동반 에이전트의 정규화 채널을 원하는 주기로 받는다. 인증·Origin·전송 기한은 OPS-01과 같다(코드: `backend/api/routers/vehicle_channels_stream.py`, 화면 `frontend/src/fleet/VehicleChannelPanel.tsx`, `frontend/src/telemetry/use_channel_stream.ts`).
- 문제:
  - 구독 상한 32개와 최대 20 Hz를 화면이 "서버와 같아야 함"이라는 주석과 함께 손으로 베낀다(코드: `use_channel_stream.ts:18-21`).
  - 잘못된 구독은 `bad_subscribe` 문자열 하나로만 돌아온다(코드: `vehicle_channels_stream.py`).
- 개선:
  - 구독·응답 메시지를 생성 스키마로 만들고 상한을 스키마 상수로 내보낸다. 거절 사유는 닫힌 enum(`too_many_channels`, `rate_out_of_range`, `unknown_channel`)으로 나눈다.
  - 경로는 `{sysid}`로 맞춘다(OPS-02).

### 명령

#### OPS-06 기체 명령
- 제품·위치: GCS > 운용 > 명령 콘솔·지도 메뉴·영상 카드, 영역 crate `ops-vehicle`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `POST /api/v1/vehicles/{vehicle_id}/commands`에 `{verb, params}`를 보낸다. verb 23개(arm, disarm, takeoff, land, rtl, set_mode, change_speed, pause, continue, mission_start, set_current, goto, land_here, change_altitude, set_yaw, hold_yaw, capture, gimbal, point_gimbal_at, point_gimbal_clear, stop_tracking, motor_test, motor_stop). 수락 응답은 지오펜스 클램프 결과(`adjusted`, 조정 전후 좌표, 펜스 이름)를 싣고 거절은 코드와 상태로 돌아온다(코드: `backend/api/routers/vehicle_commands.py`, `backend/commands/dispatch.py`, `backend/api/errors.py` `COMMAND_ERR_STATUS`, 화면 `frontend/src/fleet/use_dispatch_command.ts`). 발행 기록은 사건 기록으로 남는다(코드: `backend/flight_records/flight_event_recorder.py:48`).
- 문제:
  - `verb`가 그냥 문자열이고 `params`가 `dict[str, float|str|bool]`이다(코드: `vehicle_commands.py` `CommandRequest`). 화면이 verb 목록을 손으로 베끼고(코드: `frontend/src/fleet/vehicle_command_intents.ts:3,13-36`) 잘못된 이름이나 단위는 서버에 가서야 `invalid_param`으로 걸린다.
  - 기체가 돌려준 결과 코드가 수락 아니면 전부 `rejected` 하나로 뭉친다. 다시 해도 되는 TEMPORARILY_REJECTED와 아예 안 되는 DENIED·UNSUPPORTED를 화면이 구분하지 못한다(코드: `backend/comms/adapters/pymavlink/pymavlink_command_transport.py:78-80`, 이슈 #110).
  - `ack_timeout`이 응답을 못 받은 것과 실행했지만 응답이 사라진 것을 구분하지 못한다. 화면은 이것을 `delivery_unknown`으로 따로 보이지만 근거가 약하다(이슈 #83, 코드: `frontend/src/api/vehicle_command_api.ts:16-27`).
  - 시동 직후 mission_start, 모드 변경 직후 takeoff가 1 Hz HEARTBEAT 지연 때문에 거짓 거부된다(이슈 #128, #111). 명령 확인과 실행 사이에 공유 가변 상태가 있어 경쟁이 생길 수 있는 구조다(구조: 실시간 코어).
  - 모드 표가 펌웨어별이지만 같은 펌웨어 안의 기체 종류(멀티콥터·고정익)를 가르지 않는다(이슈 #67).
- 개선:
  - 요청을 verb별 판별 유니언으로 바꾼다. 예: `Goto { lat, lon, alt_m }`, `MotorTest { motor, throttle_pct, duration_s }`. 범위(스로틀 ≤ 30 %, 시간 ≤ 3 s 등)는 타입 생성자에서 검사하고 OpenAPI에 그대로 나타난다. 화면의 손 사본은 생성 타입으로 바꾼다(구조: 기술 스택 API 계약).
  - 오류는 영역의 닫힌 enum으로 OpenAPI에 나타낸다. 기체 결과는 `vehicle_rejected { result: temporarily_rejected | denied | unsupported | failed | cancelled }`로 나눠, 화면이 다시 시도 버튼을 낼지 정한다. 옛 `COMMAND_ERR_STATUS`의 상황은 하나도 빠지지 않게 오류 의미 표 시험으로 확인한다(구조: 동등성 확인).
  - 명령은 기체 actor로 보낸다. actor가 최신 스냅샷으로 검증·인코딩·전송·ACK 대기를 한 흐름으로 처리한다. 시동 ACK를 받으면 actor가 그 결과를 바로 상태에 반영해(`armed: true, basis: ack`) 다음 mission_start 판정에 쓴다. 텔레메트리가 다르게 말하면 텔레메트리가 이긴다.
  - 모드 표와 verb 허용 표는 펌웨어별 표 하나다. Simi는 멀티로터만 받는다(사용자, 2026-12-09). 고정익, VTOL, 헬리콥터처럼 멀티로터가 아닌 기체는 프로필이 `unsupported`이고 펌웨어를 모를 때처럼 모든 모드 verb와 임무·펜스 올리기를 거부한다. 사유는 `vehicle_unsupported`다.
  - 수락 응답은 지금 모양(조정 전후 좌표, 펜스 이름, 사람용 문장)을 유지한다.
  - 운용자 신원과 벽시계 시각을 명령 기록에 계속 싣는다.
  - 비상 정지용 강제 disarm(param2=21196)과 비행 종료 명령은 넣지 않는다(이슈 #69가 요청했지만 코드에 없음). A-1(비행 중 disarm 차단)을 우회하는 경로가 되기 때문이다. 고객이 요구하면 별도 안전 결정과 시험으로 다룬다.
- 안전: A-1~A-19, A-22, A-23, A-26

#### OPS-07 명령 가능 여부 미리보기
- 제품·위치: GCS > 운용 > 명령 콘솔·인스펙터·지도 메뉴, 영역 crate `ops-vehicle`
- 사용자: 운용자
- 구분: 신규
- 우선순위: P0
- 현재: 화면이 서버 판정을 흉내 내 버튼을 막는다. PX4 기수 명령 없음, 방위 모름, 위치 모름, stale, disarmed, 지상, GUIDED 아님(코드: `frontend/src/fleet/vehicle_command_preconditions.ts:1-3`). 콘솔의 비활성 사유는 "대상 없음"뿐이다(코드: `frontend/src/fleet/FleetCommandConsole.tsx`).
- 문제:
  - 판정 규칙이 서버(`dispatch.py`)와 화면 두 곳에 있다. 서버 규칙이 바뀌면 화면은 다른 말을 한다(코드: `vehicle_command_preconditions.ts:2`의 주석).
  - 막은 이유를 발행 전에 보여 주지 못하고 거부된 뒤에야 안다(원칙: PRODUCT.md 2 막은 이유를 그대로 보여 준다).
- 개선:
  - 기체 actor가 reduce마다 verb별 `CommandAvailability { allowed, reason }`을 계산해 스냅샷에 싣는다. 실제 발행 때 쓰는 검증 함수와 같은 함수다.
  - 화면은 이 값으로 버튼을 막고 사유 코드를 i18n 문구로 보여 준다. 화면의 규칙 사본은 없앤다.
  - 미리보기는 안내일 뿐이다. 발행 때 actor가 다시 검증한다. 미리보기가 허용이어도 발행이 거부될 수 있다.
  - A-26의 명령(set_mode, change_speed, rtl, land, pause, continue)은 비행 중 항상 `allowed: true`여야 한다는 것을 시험으로 고정한다.
- 안전: A-1~A-11, A-26

#### OPS-08 비상 조작
- 제품·위치: GCS > 운용 > 명령 콘솔 비상 묶음·사이드바 전체 정지, 화면 `web/apps/gcs`, 영역 crate `ops-vehicle`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: HOLD(verb `pause`)는 확인 없이 바로 나가고 RTL·LAND는 확인 대화를 거친다. 사이드바의 HOLD ALL은 선택한 기체 모두에 확인 없이 HOLD를 보낸다(코드: `frontend/src/fleet/vehicle_command_intents.ts:135-151`, `frontend/src/fleet/FleetCommandBar.tsx:60`). 단축키는 영상 열기(`V`) 하나뿐이다.
- 문제:
  - 사전 점검표가 RTL 단축키와 확인 팝업을 요구하는데 단축키가 없다(코드: `docs/references/preflight_safety_checklist.md` 1절).
  - 확인 없는 명령을 "비상 정지만"이라고 적었지만 실제로는 사진(capture), 짐벌 ROI, ROI 해제까지 넷이다(코드: `vehicle_command_intents.ts:78, 141, 151, 281-282`). 규칙과 코드가 어긋난다.
  - 여러 기체에 보낸 비상 명령의 부분 실패가 묶음 알림 하나에 섞인다(이슈 #80, 코드: `use_dispatch_command.ts`).
- 개선:
  - 확인 없이 나가는 명령을 표 하나로 정하고(HOLD, 사진, 짐벌 ROI·해제) 이유를 적는다. HOLD는 계속 확인 없이 보낸다. 오동작 중인 기체에 확인 단계를 두면 더 위험하다(코드: `vehicle_command_intents.ts:78`의 주석).
  - 단축키: HOLD(선택 기체), RTL(확인 대화를 연다). 입력 칸에 초점이 있으면 동작하지 않는다. 화면에 단축키를 표시한다.
  - 여러 기체 비상 명령의 결과는 기체별 줄(수락, 거부 사유, 응답 없음)로 보여 주고 실패한 기체만 다시 보낼 수 있게 한다.
  - 비상 묶음은 기체 상태와 상관없이 항상 누를 수 있다(OPS-07 시험과 같은 규칙).
- 안전: A-26

#### OPS-09 지도에서 이동·지정 착륙
- 제품·위치: GCS > 운용 > 지도 우클릭 메뉴, 화면 `web/apps/gcs`, 영역 crate `ops-vehicle`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 빈 지도를 우클릭하면 goto, land_here 메뉴가 나오고 확인 대화에서 고도(1~150 m)를 정한다. 대상은 초점 기체나 하나만 선택한 기체다(코드: `frontend/src/fleet/goto_target.ts`, `GotoConfirmDialog`). land_here는 GCS가 이동 후 착륙을 잇는 시퀀서다(코드: `backend/commands/land_here_sequencer.py`).
- 문제:
  - 현재 고도를 모르면 고도 칸에 30 m를 기본값으로 채운다(코드: `goto_target.ts:14,39`). 모르는 값을 아는 값처럼 보이게 한다(원칙: PRODUCT.md 3, `docs/core/contracts.md` 안전 절 "모르면 안 보낸다").
  - 기체 둘 이상을 선택하면 이동을 막기만 하고 이유만 보인다(코드: `goto_target.ts:20-24`). 이것은 맞는 동작이라 유지한다.
- 개선:
  - 고도를 모르면 칸을 비우고 운용자가 직접 넣어야 발행 버튼이 켜진다.
  - 고정 범위(1~150 m)를 없앤다(사용자 결정 2026-12-09. 고정 고도 상한은 코드에 두지 않는다). 설정한 기본 상한(기본 150 m, 관리자가 바꾼다)을 넘는 고도는 부록 C-9와 같은 승인 관문을 지난다. 운용자가 비행 승인 번호를 넣어야 발행되고, 번호는 감사에 남는다(계획 G4-22).
  - 확인 대화에 펜스 클램프 예상점을 미리 그린다. 판정은 서버의 클램프 함수를 미리보기 API로 부른다(같은 함수, 발행은 따로 다시 판정). 화면이 펜스 계산을 하지 않는다(이슈 #62의 불변식: 화면은 안전 판정과 좌표 계산을 갖지 않는다).
  - land_here 대화는 지금처럼 "착륙을 잇지 못하면 기체가 목표 상공에 GUIDED로 남는다"는 사실을 발행 전에 말한다(코드: `docs/core/contracts.md` land_here 항목).
  - 시퀀서는 폴링 대신 `watch::changed()`로 도착을 기다린다(구조: 실시간 코어).
- 안전: A-3, A-5, A-6, A-12, C-9

#### OPS-10 짐벌 지향과 조작
- 제품·위치: GCS > 운용 > 지도 "여기 보기" 메뉴·영상 카드 짐벌 패드, 영역 crate `ops-vehicle`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P1
- 현재: `GET /api/v1/vehicles/{vehicle_id}/gimbal-pointing`이 지향 능력, 막힌 이유(`blocker`), primary 조작단, 자동 지향 여부, 마지막 지향 요청(지형 고도 출처 포함)을 돌려준다. 화면은 5 s마다 묻는다. 지향은 `point_gimbal_at`, 해제는 `point_gimbal_clear`, 영상 위 끌기는 `gimbal`(각도만) 명령으로 OPS-06을 쓴다(코드: `backend/api/routers/vehicle_commands.py:223`, `frontend/src/fleet/use_gimbal_pointing.ts:36-43`, `frontend/src/video/GimbalPad.tsx`).
- 문제:
  - 상태가 최대 5 s 늦다. 화면이 실시간 채널 모드 변화로 폴링을 앞당기는 우회가 있다(코드: `use_gimbal_pointing.ts:93-96`).
  - 마지막 지향 요청이 메모리에만 있어 GCS를 다시 켜면 걸려 있는 지향을 모른다(코드: `vehicle_commands.py` `GimbalPointingResponse.request`의 주석).
  - 응답 스키마는 타입이 있다. 유지할 부분이다.
- 개선:
  - 지향 상태를 기체 actor가 가지고 바뀔 때 OPS-01 이벤트로 보낸다. REST는 첫 표시용으로 남긴다.
  - 재기동 뒤에는 요청을 `unknown`으로 표시한다. 기체가 보고하는 짐벌 manager 상태로 걸려 있는지 다시 확인되면 바꾼다. 없던 지향을 있다고 말하지 않는다.
  - 운용자 짐벌 조작이 자동 지향을 덮는 규칙(`stop_tracking`, source=operator_override)은 그대로 둔다.
- 안전: A-13, A-14

### 경보와 준비 상태

#### OPS-11 경보
- 제품·위치: GCS > 운용 > 경보 띠·알림 센터, 영역 crate `ops-vehicle`(기체 경보), 조립 `apps/simi-gcs`(GCS 자체 경보)
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `GET /api/v1/alerts`가 활성 경보 목록을 준다. 화면은 이 연산을 부르지 않고 WS 프레임의 `alerts`를 쓴다. 도우미 도구가 이 연산을 쓴다(코드: `backend/api/routers/health.py:135`, `backend/assistant/assistant_tool_registry.py:406`). 종류 21개: 저전압, GPS 상실, 기체 중대 메시지, 펜스 침범, 지정 착륙 실패, 패드 순서 상대 모름, FC 로그 받기로 시동 거부, MAVLink 서명 문제 9종, 탑재 장비·AI 능력 불일치, GCS 자체 경보 3종(코드: `backend/telemetry/vehicle_alerts.py:19-41`). 경보 발생·해제는 사건 기록에 남는다(코드: `flight_event_recorder.py:49-50`).
- 문제:
  - 경보에 심각도가 없다. 화면이 종류별 심각도와 표시 순서를 따로 하드코딩한다(코드: `frontend/src/telemetry/active_alerts.ts:21-45`).
  - 시각이 서버 단조 시각(`t_mono`)뿐이라 화면이 프레임마다 환산한다(코드: `vehicle_snapshot_adapter.ts` `updatedAtFromMono`, 이슈 #76).
  - 통신두절과 신원 충돌 경보는 화면이 만든다(코드: `active_alerts.ts`). 도우미가 `/alerts`로 읽으면 이 둘이 빠진다.
  - 저전압은 임계 하나로 켜고 끈다. 경계 근처에서 켜짐·꺼짐이 반복될 수 있다(코드: `vehicle_alerts.py:171`, 이슈 #116).
- 개선:
  - `Alert { sysid, kind, severity, detail_code, params, raised_at, raised_mono }`로 타입을 정한다. 심각도는 서버의 종류별 표 하나가 정하고 화면은 그대로 그린다(원칙: PRODUCT.md 1).
  - `link_loss`, `identity_conflict`, 원천 전환(OPS-03)을 서버 경보로 옮긴다. 도우미와 화면이 같은 목록을 본다.
  - 저전압·GPS 경보에 해제 여유를 둔다(켜는 기준과 끄는 기준을 나눔). 펜스 침범의 3 m 히스테리시스와 같은 방식이다(코드: `backend/spatial/geofence.py` `BREACH_CLEAR_MARGIN_M`).
  - 경보 문구는 코드와 인자로만 보내고 문장은 화면 i18n이 만든다. 지금 서버가 한국어 문장을 detail에 넣는다(코드: `vehicle_alerts.py:47`).
  - 3대 이상 같은 경보 묶기는 화면 규칙으로 유지한다(코드: `frontend/src/app/active_alert_bundles.ts:7`).
  - 지난 경보 보기는 사건 기록(rec 영역)으로 연결한다.

#### OPS-12 기체 준비 상태
- 제품·위치: GCS > 운용 > 인스펙터 준비 목록·기체 등록 결과, 조립 `apps/simi-gcs`
- 사용자: 운용자, 관리자
- 구분: 개선
- 우선순위: P0
- 현재: `GET /api/v1/vehicles/{sysid}/readiness`가 매 요청 계산하는 판정을 준다. 상태 다섯(unregistered, disconnected, error, degraded, ready)과 검사 목록(등록, 신원, 응답 인증, sysid 겹침, 링크, 하트비트, 링크 서명, 동반 컴퓨터, 영상, RTK, 설정 일치)이다(코드: `backend/api/vehicle_readiness.py:124-186`, `docs/core/contracts.md` "readiness는 판정이지 저장이 아니다"). 운용 화면은 플릿 전체판 `/api/v1/fleet/readiness`(flt 영역)를 3 s마다 쓰고, 이 기체별 연산은 등록 결과와 시뮬 페어링 화면만 쓴다(코드: `frontend/src/enrollment/EnrollmentResultStep.tsx:37`, `frontend/src/fleet/use_fleet_readiness.ts:12`).
- 문제:
  - 비행 전 점검표의 항목 중 배터리 잔량, GPS 위성 수·HDOP, EKF·나침반 상태, 온보드 펜스 켜짐, 페일세이프 설정이 판정에 없다(코드: `docs/references/preflight_safety_checklist.md` 1·2절과 `vehicle_readiness.py` 검사 목록 비교). 운용자가 점검표를 따로 봐야 한다.
  - 원인을 잘못 말한 사례가 있다. 영상이 나오는데 `video_unavailable`로 막았고(이슈 #452), 닿지 못한 것과 닿았지만 못 읽은 것을 구분하지 않았다(이슈 #562).
  - 응답 스키마가 비어 있다(코드: `openapi.json`).
- 개선:
  - 판정은 지금처럼 저장하지 않고 요청마다 계산한다. 응답을 타입으로 정한다(`Readiness { status, checks: [Check { id, outcome: pass | fail | unknown, reason_code, hint_code }] }`).
  - 비행 전 검사를 더한다. 배터리 잔량(신선한 값만), GPS 고정 종류·위성 수·HDOP, EKF 상태 플래그, 온보드 펜스 검증 여부(OPS-17의 저장된 마지막 검증 결과와 등록부 판 비교), 통신 두절·배터리 페일세이프 파라미터 설정 여부. 기준값은 사이트 프로필에서 읽는다. 값을 모르면 `unknown`이다. 통과로 치지 않는다(원칙: PRODUCT.md 3).
  - `unknown`과 `fail`의 원인을 `unreachable`, `unreadable`, `not_configured`로 나눠 할 일을 다르게 보여 준다.
  - 플릿 전체판과 기체별판이 같은 판정 함수를 쓰게 한다. 조립 코드 한 곳에 둔다(구조: 영역 사이의 공개 인터페이스, 조립).
  - 준비 상태는 시동을 막는 관문이 아니라 안내다. 시동 판정은 기체 actor와 FC가 한다. 이 구분을 화면 문구에 적는다.
- 안전: B (같은 시동 상태 판정 `ArmedGuard`를 읽기 전용으로 씀)

#### OPS-13 장치 진단
- 제품·위치: GCS > 운용 > 인스펙터 "장치 진단", AI 플릿 상태의 진단 내려받기, 영역 crate `fleet-agent`
- 사용자: 운용자, 관리자
- 구분: 유지
- 우선순위: P1
- 현재: `GET /api/v1/vehicles/{sysid}/diagnostics`가 페어링된 동반 에이전트의 `/health`와 `/capabilities`를 서명 요청으로 읽어 관측값과 선언값을 나눠 준다. 실패하면 원문 없이 `diagnostic_unavailable`만 싣는다. 페어링이 없으면 409 `device_not_paired`(코드: `backend/api/routers/vehicle_diagnostics.py`, `backend/fleet/adapters/http_vehicle_diagnostics.py`, 화면 `frontend/src/fleet/VehicleDiagnosticsPanel.tsx`).
- 문제:
  - 응답 스키마가 비어 있다(코드: `openapi.json`).
  - 화면 문구가 i18n 카탈로그가 아니라 `ko ? … : …` 인라인이다(코드: `VehicleDiagnosticsPanel.tsx`).
- 개선: 그대로. 응답 타입을 정하고 문구를 i18n 카탈로그로 옮기는 것만 한다. 서명 요청은 `simi-wire` 계약 벡터를 그대로 따른다(구조: 드론 wire 계약).

#### OPS-14 장치 신원 경보
- 제품·위치: GCS > 운용 > 인스펙터 설정 패널의 신원 경보, 영역 crate `fleet-agent`
- 사용자: 운용자(보기), 관리자(확인)
- 구분: 개선
- 우선순위: P0
- 현재: `GET /api/v1/vehicles/{sysid}/identity-alert`가 응답 서명 검증 실패 경보와 암호화 키 변경 경보를 준다. 관리자가 `POST .../identity-alert/acknowledge?code=`로 확인한다. 확인해도 키 교체나 인증 우회는 되지 않는다(코드: `backend/api/routers/vehicle_config.py:97-117`, 화면 `frontend/src/fleet/identity_alert_panel.tsx:45,54`, `vehicle_readiness.py` identity_authentication 검사).
- 문제:
  - POST인데 확인할 코드를 쿼리 문자열로 보낸다(코드: `identity_alert_panel.tsx:54`).
  - 신원 경보가 OPS-11 경보 목록에 없고 인스펙터를 열어야만 보인다. 신원이 안 믿기면 다른 모든 검사의 전제가 무너진다(코드: `docs/core/contracts.md` "readiness 상태 다섯").
  - 화면 문구가 인라인이다(코드: `identity_alert_panel.tsx`).
- 개선:
  - 확인 요청은 본문 `{ code }`로 받는다. 누가 언제 확인했는지는 감사에 남긴다(지금처럼 계정 id 기록).
  - 미확인 신원 경보를 OPS-11 경보(심각도 최고)로도 낸다. 확인은 경보를 지우지 않고 "확인됨"으로 바꾼다. 원인이 해결되면(재페어링) 사라진다.
  - 문구를 i18n 카탈로그로 옮긴다.

### 지오펜스

#### OPS-15 펜스 등록부
- 제품·위치: GCS > 계획 > 지오펜스(편집), GCS > 운용 > 지도(표시), 영역 crate `ops-vehicle`(판정), `simi-store`(저장)
- 사용자: 관리자(편집), 운용자(보기)
- 구분: 개선
- 우선순위: P0
- 현재: `GET /api/v1/fences`, `PUT /api/v1/fences/{name}`, `DELETE /api/v1/fences/{name}`. 펜스는 이름, 종류(keep_in, keep_out), 꼭짓점 3개 이상(위도 먼저), 적용 기체(생략이면 전 기체)다. 등록은 GCS 판정용이고 기체에는 따로 올려야 한다. 저장 장애는 503(코드: `backend/api/routers/fences.py`, `backend/spatial/geofence.py:58-85`, 화면 `frontend/src/plan/use_plan_fences.ts`, `frontend/src/fleet/use_fleet_fences.ts`).
- 문제:
  - 등록부를 고쳐도 이미 기체에 올린 펜스와 달라졌다는 것을 알 길이 없다. 확인하려면 기체에서 펜스 전체를 내려받아야 해서 화면이 일부러 60 s 캐시를 둔다(코드: `fences.py:54`의 주석, `frontend/src/plan/use_vehicle_fence_status.ts:7`).
  - 운용 지도는 펜스 목록을 15 s마다 다시 묻는다(코드: `use_fleet_fences.ts`).
  - 고도 펜스가 없다(이슈 #85). 이슈는 고도 기준면(지오이드·DEM)이 확보되기 전에는 넣으면 잘못된 안심을 준다고 적었다.
  - 응답 스키마가 비어 있다(코드: `openapi.json`).
- 개선:
  - 펜스마다 내용 해시 `revision`을 두고, 기체별로 적용될 펜스 집합의 해시를 계산한다. OPS-17이 기체에 올릴 때 이 해시를 함께 기록해, 내려받지 않고도 "등록부와 다름"을 바로 보여 준다.
  - 폴리곤은 GeoJSON 텍스트로 SQLite에 저장하고 넣을 때 자기 교차·면적 0을 검사한다(구조: 저장소). 검사 실패는 필드별 사유로 돌려준다(지금 `invalid_fence`의 `fields` 유지).
  - 펜스 변경은 OPS-01 이벤트로 보내고 폴링을 없앤다.
  - 고도 펜스는 P2로 둔다. 고도 기준면 처리(지형 영역 결정)가 끝난 뒤에 넣는다.
- 안전: A-6

#### OPS-16 GCS 침범 판정
- 제품·위치: GCS > 운용 > 경보·지도, 영역 crate `ops-vehicle`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P1
- 현재: `GET /api/v1/breaches`가 GCS가 텔레메트리 위치로 계산한 침범 목록을 준다. 해제 히스테리시스 3 m, 해제 사유(복귀, 펜스 삭제, 펜스 재정의)가 있다. 이미 밖에 있는 펜스로는 판정하지 않는다. 화면 호출자는 없고 침범은 `geofence_breach` 경보로만 보인다(코드: `backend/api/routers/fences.py:72`, `geofence.py:87-125`, `frontend/src/telemetry/active_alerts.ts:27`).
- 문제:
  - 침범 거리, 펜스, 판정 근거 위치의 품질을 화면이 받지 못한다. 경보 문장 하나에 묶인다(코드: `backend/app.py:358-366`).
  - GPS 고정이 나쁠 때의 침범이 GPS 상실 경보와 서로 모순되게 보일 수 있다(이슈 #88).
  - 침범 거리가 발생 순간 값으로 굳는다(이슈 #124).
- 개선:
  - 기체 actor의 reduce 4단계가 침범 상태를 스냅샷에 싣는다(`breaches: [{ fence, kind, distance_m, basis: fresh | stale, gps_fix }]`). 거리는 표본마다 갱신한다. 별도 REST는 도우미용 읽기로 남긴다.
  - 판정 근거 위치가 stale이거나 GPS 고정이 3D 미만이면 침범을 지우지 않고 근거 품질을 함께 표시한다. 판정을 끄면 위치를 모르는 상태가 펜스 없는 상태가 되므로 끄지 않는다(코드: `docs/core/contracts.md` 이동 명령 절).
  - 침범 시 자동 RTL은 넣지 않는다. 기체에 올린 펜스의 FENCE_ACTION이 사후 대응을 맡는다(코드: `contracts.md` "GCS가 자르는 것은 사전 개입", 이슈 #89).
- 안전: A-6

#### OPS-17 온보드 펜스 올리기·확인·지우기
- 제품·위치: GCS > 계획 > 펜스 올리기, GCS > 운용 > 지도 펜스 배지, 영역 crate `ops-vehicle`, `simi-mavlink`
- 사용자: 관리자(올리기·지우기), 운용자(확인)
- 구분: 개선
- 우선순위: P0
- 현재:
  - `PUT /api/v1/vehicles/{vehicle_id}/fences/upload`: 이 기체에 해당하는 등록 펜스를 MISSION_TYPE_FENCE로 올리고, FENCE_TYPE 폴리곤 비트를 OR로 켜고, 운용자가 고른 FENCE_ACTION(report, rtl, land, brake)을 쓰고, FENCE_ENABLE=1을 마지막에 쓴 뒤 다시 읽어 검증한다. ArduPilot 멀티콥터가 아니면 올리지 않는다.
  - `GET .../fences/status`: 기체에서 펜스 항목과 파라미터를 다시 읽어 등록부와 비교한다.
  - `DELETE /api/v1/vehicles/{vehicle_id}/fences`: FENCE_ENABLE=0을 먼저 쓰고 항목을 지운다.
  - 근거: `backend/api/routers/vehicle_fences.py`, 화면 `frontend/src/plan/use_plan_fence_upload.ts`, `PlanFenceUploadSection.tsx`, `frontend/src/fleet/VehicleMapView.tsx:205-216`.
- 문제:
  - 확인 한 번이 기체의 임무 거래를 잡고 펜스 전체를 내려받는다. 그래서 화면은 초점 기체 하나만, 60 s 캐시로 본다(코드: `use_vehicle_fence_status.ts:7`, `VehicleMapView.tsx:205-216`). 여러 대의 펜스 상태를 한눈에 볼 수 없다.
  - 시동 중인 기체에서도 지우기가 아무 확인 없이 펜스를 끈다(코드: `vehicle_fences.py:164-173`에 시동 검사 없음).
  - 응답 스키마가 비어 있다(코드: `openapi.json`).
- 개선:
  - 올리기·확인·지우기를 기체 actor의 펜스 거래 하나로 처리한다. 같은 기체의 임무 거래와 겹치면 `mission_busy`로 거절한다(지금 규칙, 부록 A-17 결정).
  - 올리기가 검증까지 끝나면 (등록부 펜스 해시, 검증 시각, FENCE_ACTION)을 기체별로 SQLite에 저장한다. 지도 배지와 준비 상태(OPS-12)는 이 기록과 OPS-15의 현재 해시를 비교해 보여 준다. 기체에서 다시 읽는 확인은 운용자가 누를 때만 한다.
  - 지우기는 기체가 시동 상태이거나 시동 상태를 모르면 펜스가 꺼진다는 경고와 함께 다시 확인을 받는다. 막지는 않는다. 비행 중 잘못 올린 펜스를 풀어야 할 수 있기 때문이다. 이 결정은 감사에 남긴다.
  - 올리기는 비행 컨트롤러가 뜻밖에 침범 동작을 하게 만들지 않는다. 기체가 시동 상태이거나 시동 상태를 모르면 먼저 신선한 위치를 본다. 올릴 keep-in 밖, keep-out 안, 또는 그 경계에서 3 m 안이면 `vehicle_would_breach`로 거부한다. 위치를 모르거나 stale이어도 같다(`position_unknown`). 재확인으로 풀리지 않는다. 위치가 괜찮으면 `confirm_required`로 기체 이름을 다시 받고, 올린 결정을 감사에 남긴다. 판정은 항목을 보내기 전과 파라미터를 쓰기 전마다 다시 한다(부록 B 결정 2026-12-09).
  - 쓰기 순서는 동작 파라미터, 항목, 켜기다. ArduPilot은 `FENCE_ACTION`, 항목, `FENCE_TYPE`, `FENCE_ENABLE=1`, PX4는 `GF_ACTION`, 항목이다. 첫 쓰기 뒤 실패는 `onboard: unknown`으로 답하고 결과와 함께 감사한다.
  - 결정(2026-12-09, 조정자). SITL에서 떠 있는 ArduCopter에 기체가 바깥에 있는 keep-in을 `land`로 올리자 기체가 바로 착륙했다. 그래서 올리기에도 `GuardSite::OnboardFenceUpload` 판정과 위치 검사를 둔다.
  - FENCE_ACTION 기본값 없음, ArduPilot 멀티콥터 외에는 올리지 않고 그 사실을 말함, 켜기까지 성공해야 성공이라고 답함은 그대로 둔다(코드: `docs/core/contracts.md` "펜스는 기체에 올린다").
- 안전: A-17, A-24, B(`OnboardFenceUpload`는 확인과 위치 거부, `OnboardFenceClear`는 확인만. 둘 다 `ArmedGuard` 판정을 씀)

### MAVLink 링크

#### OPS-18 MAVLink 링크 관리
- 제품·위치: GCS > 설정 > 네트워크 > 링크, GCS > 기체 연결 마법사, 영역 crate `ops-link`
- 사용자: 관리자(추가·제거), 운용자(보기)
- 구분: 개선
- 우선순위: P0
- 현재:
  - `GET /api/v1/links`: 링크 이름, 역할(primary, secondary, recovery), 전송 방식, 끝점, 단계, 연결 여부, 그 링크로 보이는 기체, 이 화면에서 만든 링크인지(`managed`).
  - `POST /api/v1/links`: serial(장치, baud), udp_listener, udp_client, tcp_client. `DELETE /api/v1/links/{name}`: 이 화면에서 만든 링크만 지운다.
  - `GET /api/v1/links/serial-ports`: PC의 시리얼 포트 목록.
  - 화면은 링크 목록 1 s, 시리얼 포트 2 s 폴링이다. 지우기 대화가 영향받는 sysid를 보여 준다.
  - 근거: `backend/api/routers/links.py`, `backend/fleet/link_management_service.py`, 화면 `frontend/src/fleet/GcsLinkManagementPanel.tsx`, `frontend/src/fleet/ConnectionSetupWizard.tsx`.
- 문제:
  - 화면에서 만든 링크와 비컨 발견 링크는 프로세스 메모리에만 있어 GCS를 다시 켜면 사라진다(코드: `docs/core/contracts.md` "실기체 링크는 세 길로 붙는다", `link_management_service.py` `_owned`). 재기동 뒤 돌던 시뮬 기체를 다시 붙이지 못한 사례도 있다(이슈 #545).
  - 신호 세기(RSSI)가 없고 손실률은 GCS 수신 방향만 잰다(코드: `contracts.md` "수신 손실률은 하향만이다", 이슈 #74). 점검표는 손실률 1 % 미만을 요구한다(코드: `preflight_safety_checklist.md` 1절).
  - 시동 중인 기체가 유일하게 쓰는 링크도 다른 링크와 같은 확인 대화로 지운다(코드: `link_management_service.py:36-47`에 기체 상태 검사 없음).
  - 링크 관리 서비스가 플릿 폴더에 있다(코드: `backend/fleet/link_management_service.py`). 링크는 운용 영역의 데이터다(구조: 영역과 소유 데이터).
- 개선:
  - 화면에서 만든 링크를 SQLite에 저장하고 기동 때 다시 연다. 출처(`fixed | manual | discovered | registry | sim`)를 링크마다 두고 지울 수 있는 출처를 표로 정한다. 시뮬 링크는 sim 호스트 포트가 열고 닫는다(구조: 영역 사이의 공개 인터페이스, sim-api).
  - 링크 상태를 OPS-01 연결의 이벤트로 보내고 1 s 폴링을 없앤다.
  - 링크 품질: 수신 손실률(지금 방식, 재연결 때 seq 연속성만 끊는 규칙 유지), 마지막 하트비트 경과, 무전기가 RADIO_STATUS를 보내면 RSSI·잡음·원격 RSSI. 보내지 않으면 "모름"으로 둔다.
  - 시동 중인 기체가 그 링크 말고 다른 경로가 없으면 지우기 대화에 그 사실을 맨 위에 적고 기체 이름을 다시 입력받는다. 막지는 않는다. 잘못된 링크가 경로를 잡고 있을 때 운용자가 풀 수 있어야 한다.
  - 경로 선택 우선순위(primary 10, secondary 50, recovery 90, 서명 −5)와 flap 방지 규칙은 그대로 둔다(구조: 실시간 코어).
  - 시리얼 포트 목록은 연결 마법사가 열려 있을 때만 묻는다.
- 안전: A-15, A-16, A-20, A-21, A-25

#### OPS-19 비컨 발견 목록 조회
- 제품·위치: 없음(화면 호출자 없음), 영역 crate `ops-link`
- 사용자: 관리자
- 구분: 폐기
- 우선순위: P2
- 현재: `GET /api/v1/links/discovered`가 비컨 리스너가 본 기체 목록을 준다. 화면은 이 연산을 부르지 않고 기체 발견을 `/api/v1/enrollment/candidates`로 본다(코드: `backend/api/routers/links.py:82-89`, `frontend/src/api/vehicle_enrollment_api.ts:103`).
- 문제: 같은 사실을 두 API가 다른 모양으로 낸다. 호출자 없는 연산은 계약만 늘린다.
- 개선: 연산을 없앤다. 비컨 발견 사실은 `ops-api`의 발견 이벤트로만 내보내고 플릿의 등록 후보 화면이 쓴다. 비컨 포트 송신 금지와 발견 링크 전환 규칙(15 s 침묵, 일치 비컨 3개)은 `ops-link`에 그대로 둔다.
- 안전: A-25

#### OPS-20 스트림 요청 주기
- 제품·위치: GCS > 설정 > 네트워크 > 스트림 주기, 영역 crate `ops-link`
- 사용자: 관리자(쓰기), 운용자(보기)
- 구분: 유지
- 우선순위: P1
- 현재: `GET /api/v1/links/stream-rates`, `PUT /api/v1/links/stream-rates`가 링크 종류별 요청 주기(무전기 기본 4 Hz, IP 기본 10 Hz, 1~50)를 읽고 쓴다. 설정 파일에 저장하고 바로 적용한다(코드: `backend/api/routers/links.py:91-107`, `backend/platform/bootstrap_config.py:50-52`, 화면 `frontend/src/setup/link_stream_rates_card.tsx`).
- 문제: 설정 파일이 고장 났으면 `invalid_config`로 막힌다(코드: `links.py:101-102`). 새 구조에서 설정은 SQLite로 간다(구조: 저장소).
- 개선: 그대로. 값은 SQLite 설정 표에 둔다. 링크 태스크가 30 s 스트림 요청 타이머에서 새 값을 쓴다(구조: 실시간 코어).

### 영상과 탐지

#### OPS-21 영상 스트림 목록
- 제품·위치: GCS > 운용 > 영상 카드, 영역 crate `ops-video`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: `GET /api/v1/video/streams`가 MediaMTX에 지금 송출 중인 `vehicle-{sysid}` 경로를 물어 서버 상태와 스트림별 WHEP 주소, 송출 여부, 코덱, 해상도, 받은 바이트를 준다. 영상 바이트는 GCS를 지나지 않는다. 화면은 5 s마다 묻고 받은 바이트 차이로 비트레이트를 계산한다(코드: `backend/api/routers/video.py`, `backend/video/media_server_streams.py`, 화면 `frontend/src/video/use_video_streams.ts`, `frontend/src/api/video_api.ts:56-60`).
- 문제:
  - 서버가 loopback 주소를 WHEP 주소로 내주면 화면이 브라우저 호스트 이름으로 바꿔 쓴다(코드: `video_api.ts:95-101`). 설치본에서 relay 경로가 LAN 주소로 잡혀 영상이 안 나온 사례가 있다(이슈 #480).
  - 송출 시작·중단이 최대 5 s 늦게 보인다(코드: `use_video_streams.ts` 폴링 주기).
  - 응답 스키마가 비어 있다(코드: `openapi.json`).
- 개선:
  - 서버가 브라우저가 실제로 갈 WHEP 주소를 정해서 준다. 광고 호스트 결정은 `ops-video` 한 곳에서 한다(코드: `backend/video/media_server_advertise_host.py`). 화면의 주소 고치기는 없앤다.
  - `ops-video`가 MediaMTX를 2 s마다 묻고 바뀐 것만 OPS-01 이벤트로 보낸다. 카드마다 폴링하지 않는다.
  - 영상 없음 사유(꺼짐, 서버 못 닿음, 스트림 없음, 송출 안 함)를 닫힌 enum으로 준다. 화면의 사유 목록과 맞춘다(코드: `use_video_streams.ts`).
  - WHEP 재생, 재생 지연 조절, 영상 카드 크기·위치는 화면 부품으로 그대로 옮긴다(코드: `frontend/src/video/whep_connection.ts`, `playout_delay.ts`).

#### OPS-22 영상 서버 인증 훅
- 제품·위치: GCS 내부(MediaMTX `authHTTPAddress`), 영역 crate `ops-video`
- 사용자: 없음(MediaMTX가 부름)
- 구분: 유지
- 우선순위: P0
- 현재: MediaMTX가 publish·read마다 `POST /api/v1/internal/media-server/auth`를 부른다. 루프백이나 등록된 주소만 받고 전달 헤더가 있으면 거절한다. 본문 16 KiB 상한. 읽기는 GCS 세션(승인된 계정, 비밀번호 변경 필요 아님)을 확인하고 세션이 끝나면 MediaMTX 세션을 끊는다. 송출은 허용 주소와 페어링된 동반 컴퓨터 주소로 판정한다(코드: `backend/api/routers/media_server_auth.py`, `backend/video/media_server_auth.py`).
- 문제: 없음. 경로 문자열이 MediaMTX 설정 두 곳과 묶여 있다(코드: `media_server_auth.py:24-26`의 주석).
- 개선: 그대로. 경로는 상수 하나로 두고 설치기가 만드는 MediaMTX 설정을 같은 상수에서 생성한다. 페어링 주소 조회는 플릿을 직접 부르지 않고 조립 코드가 넣어 주는 함수로 받는다(구조: 영역 사이의 공개 인터페이스).

#### OPS-23 기내 AI 탐지 스트림
- 제품·위치: GCS > 운용 > 영상 카드 탐지 상자·AI 칩, 영역 crate `fleet-agent`(허브), 조립 `apps/simi-gcs`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P1
- 현재: WS `/api/v1/ai/detections/stream?vehicle_id=`가 동반 에이전트의 탐지 메시지를 넘긴다. 인증·Origin·전송 기한은 OPS-01과 같다. 화면은 RTP 타임스탬프로 탐지와 프레임을 맞추고, 맞출 프레임이 없으면 그리지 않는다(코드: `backend/api/routers/ai_detections_stream.py`, 화면 `frontend/src/video/use_detection_stream.ts`, `frame_join.ts`, `docs/core/contracts.md` "탐지 박스는 영상에 굽지 않고").
- 문제:
  - 메시지 모양을 화면이 손으로 파싱한다(코드: `frontend/src/video/detection_message.ts:2`).
  - AI 칩이 이 WS와 `/api/v1/ai/vehicles` 두 원천을 화면에서 합친다(코드: `frontend/src/video/ai_chip_state.ts`).
- 개선:
  - 메시지를 생성 스키마로 만든다. 탐지 메시지 바이트 해석은 `simi-wire` 시험 벡터(`vectors-ai.json`)를 따른다(구조: 드론 wire 계약).
  - 경로를 `/api/ops/v1/vehicles/{sysid}/detections/stream`으로 옮겨 다른 기체별 스트림과 모양을 맞춘다.
  - 프레임 맞추기, 늦은 탐지 숨기기 규칙은 화면에 그대로 둔다. 영상 경로와 같은 곳에서만 판정할 수 있기 때문이다.

#### OPS-24 표적 정보 패널(픽셀 지정·추적)
- 제품·위치: 없음(개발용 미리보기 `/dev/target-intel`에서만 보임), 화면 `frontend/src/target_intel/`
- 사용자: 운용자
- 구분: 폐기
- 우선순위: P2
- 현재: 추적 잠금·해제 패널, 픽셀 지정 패널, 영상 위 표적 표시, 표적 레이어 패널이 화면 부품으로 있지만 실제 앱에 붙어 있지 않다. 개발 미리보기와 시험만 이것을 쓴다. `stop_tracking` verb를 보내는 실제 화면 호출자가 없다(코드: `frontend/src/target_intel/TargetPanel.tsx:4`, `target_intel_view_model.ts:3`, `frontend/src/target_intel/dev/`). 실제 앱에 붙은 것은 지도 지향 패널과 지도 표적 표시뿐이다(OPS-10에 포함).
- 문제: 백엔드와 이어지지 않은 화면이다. 만들지 않은 기능을 꺼진 기능처럼 보이게 했다가 고친 사례가 있다(이슈 #494).
- 개선: 새 화면으로 옮기지 않는다. 기내 추적(MAV_CMD_CAMERA_TRACK_POINT)과 추적 상태 보고가 드론 쪽에서 끝나면 그때 신규로 다시 정한다. 그 전에는 지도 지향(OPS-10)만 둔다.
- 안전: A-13

### 운용 화면

#### OPS-25 실시간 운용 지도
- 제품·위치: GCS > 운용 > 지도, 화면 `web/apps/gcs`, 공용 `web/packages/map`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: OpenLayers 지도에 기체 표시(0.5 s 스냅샷 사이 보간), 항적(최대 2000점), 임무 경로와 통과 표시, 펜스, 온보드 펜스 배지가 있다. 클릭 선택, Shift 다중 선택, 기체 우클릭으로 영상 열기, 빈 곳 우클릭으로 이동·착륙·여기 보기. Offline 기체의 임무 경로와 펜스는 숨긴다(코드: `frontend/src/fleet/VehicleMapView.tsx`, `frontend/src/map/marker_interpolation.ts:7`, `frontend/src/fleet/vehicle_trail_points.ts:19`; 캡처 `docs/assets/user_manual/80_fleet_live.jpg`).
- 문제:
  - 링크를 잃은 기체의 마지막 자리는 운용자에게 가장 급한 정보인데(코드: `docs/core/contracts.md` "링크를 잃어도 관측을 지우지 않는다"), 지도에서 마지막 관측 시각을 바로 읽을 표시가 정해져 있지 않다. Offline이면 임무 경로까지 숨긴다(코드: `VehicleMapView.tsx:188-196`).
  - 새 기체 색을 기체 수로 골라 이미 쓰는 색과 겹친 사례가 있다(이슈 #484).
  - 기본 보기 좌표의 주석이 실제 값과 다르다(코드: `VehicleMapView.tsx:67-72, 282`).
- 개선:
  - 끊긴 기체는 지우지 않고 회색 표시와 "마지막 수신 n초 전"을 기체 옆에 붙인다. 임무 경로는 흐리게 남긴다. 어디서 끊겼는지와 어디로 가던 중이었는지가 둘 다 필요하다(원칙: PRODUCT.md 3).
  - 지도 위 모든 기체 상태(색, 경보 표시, 신선도)는 OPS-03의 서버 판정만 쓴다.
  - 기체 색은 등록부에 저장된 색을 쓰고, 없으면 지금 쓰지 않는 색 중에서 고른다.
  - 기본 보기는 마지막으로 본 범위, 그다음 사이트 프로필 위치, 그다음 첫 기체 위치 순으로 정한다.
  - 지도·좌표 부품은 `web/packages/map`으로 옮겨 계획·검토 화면과 같이 쓴다(구조: 저장소 구조).
- 안전: A-6(펜스 표시), A-15(신원 충돌 기체 표시)

#### OPS-26 기체 목록과 인스펙터
- 제품·위치: GCS > 운용 > 사이드바 기체 목록·명령 콘솔, 인스펙터 카드, 화면 `web/apps/gcs`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P0
- 현재: 사이드바에 실물·시뮬로 나눈 기체 목록, 줄마다 선택·영상·설정·준비 배지가 있고 위에 명령 콘솔(비상, 이륙, 임무, 비행, 탑재 묶음)이 있다. 초점 기체의 인스펙터에 텔레메트리, 신선도, 배터리, 자세, 준비 목록, 설정, 진단, 신원 경보, 비행 설정, 채널, 로그, 임무 진행이 있다(코드: `frontend/src/fleet/FleetVehicleList.tsx`, `FleetCommandConsole.tsx`, `VehicleInspector.tsx`; 캡처 `docs/assets/user_manual/81_vehicle_detail_live.jpg`, `82_commands.jpg`).
- 문제:
  - 기체 목록은 WS 관측과 등록부 두 원천을 화면이 합친다. 두 목록이 같지 않다는 주석이 있다(코드: `frontend/src/api/vehicle_registry_api.ts:2-4`).
  - 인스펙터 한 카드(320 px)에 운용과 설정이 섞여 있다(코드: `VehicleInspector.tsx` 539줄). 비행 중 볼 것과 지상에서 할 것이 같은 자리에서 다툰다.
  - 사이드바 바닥에 값 없는 "—" 자리가 남아 있다(코드: `frontend/src/fleet/SidebarPanel.tsx:185`).
  - 명령 이름표를 일부러 번역하지 않는다(코드: `vehicle_command_intents.ts:74-75`). 영어판·한국어판이 같은 영문 대문자 이름표를 쓴다.
- 개선:
  - 목록 합치기는 GCS 조립 코드가 한다. `GET /api/ops/v1/vehicles`가 관측 기체와 등록부의 이름·색을 이미 합친 줄을 준다(등록부는 플릿의 공개 함수로 읽음). 등록됐지만 안 보이는 기체, 보이지만 등록 안 된 기체를 줄마다 표시한다.
  - 인스펙터를 비행 중 정보(상태, 경보, 로그, 임무 진행, 명령)와 지상 작업(설정, 진단, 신원, 채널)으로 나눈다. 시동 중에는 지상 작업 묶음을 접는다. 화면 배치는 IA 단계에서 확정한다(구조: 단계 0).
  - 명령 이름표는 운용 관례상 영문 약어(RTL, HOLD)를 유지하되 옆 설명은 i18n으로 번역한다.
  - 값 없는 자리는 지운다.

#### OPS-27 임무 진행 표시
- 제품·위치: GCS > 운용 > 인스펙터 임무 진행 카드·지도, 영역 crate `ops-mission`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P1
- 현재: WS 프레임의 업로드 임무 요약과 기체의 MISSION_CURRENT로 상태(없음, 시작 전, 진행, 정지, 완료), 현재 번호/전체, 경유점 칩(최대 10, 현재 주변 7)을 그린다. 경유점 도착마다 알림을 낸다. 재개는 mis 영역의 재개 API와 대화를 쓴다(코드: `frontend/src/fleet/MissionProgressCard.tsx`, `frontend/src/telemetry/mission_progress.ts`, `use_mission_progress_notices.ts`).
- 문제:
  - 운용자에게 보일 경유점 번호를 화면이 펌웨어별로 계산한다. ArduPilot은 seq 그대로, PX4는 seq+1, 모르면 알리지 않는다(코드: `use_mission_progress_notices.ts:4,32-34`). 펌웨어 차이가 화면에 새어 나왔다.
  - 진행률을 화면이 seq/total로 계산한다(코드: `mission_progress.ts`).
- 개선:
  - 기체 actor가 펌웨어 차이를 흡수한 `MissionProgress { state, current_item, total_items, reached_item, basis }`를 스냅샷에 싣는다. 번호는 계획 화면에서 운용자가 본 번호와 같은 기준이다. 펌웨어를 모르면 `unknown`으로 둔다.
  - 경유점 도착은 서버 이벤트로 보내 알림과 사건 기록이 같은 사실을 쓴다.

#### OPS-28 시뮬 기체 표시
- 제품·위치: GCS > 운용 > 지도·기체 목록, 영역 crate `ops-link`(링크 출처), 조립 `apps/simi-gcs`
- 사용자: 운용자
- 구분: 개선
- 우선순위: P1
- 현재: WS 프레임에 시뮬 인스턴스 목록이 같이 오고, 화면이 실물·시뮬로 목록을 나누고 섞어 선택하면 명령 확인 대화에 경고를 낸다. 시뮬 실패 알림도 같은 프레임에서 만든다(코드: `vehicle_stream.py:47`, `frontend/src/telemetry/use_vehicle_stream.ts`, `CommandConfirmDialog`).
- 문제:
  - 운용 스트림이 플릿의 시뮬 수명주기를 안다(코드: `vehicle_stream.py:47`). 새 구조에서 시뮬은 Studio에 있고 GCS에는 연결 요청 API 하나로만 붙는다(구조: 제품 사이의 흐름, 영역 사이의 공개 인터페이스).
  - 시뮬 상태 문구를 화면이 백엔드 한국어 문장과 정확히 비교해 해석한다(코드: `frontend/src/fleet/sim_instance_text.ts:16-26`).
- 개선:
  - 링크 출처가 `sim`인 기체는 스냅샷에 `origin: sim`과 붙인 Studio 이름만 싣는다. 지도·목록·명령 대화의 "시뮬" 표시는 이 값 하나로 그린다.
  - 시뮬 인스턴스의 기동·실패 상태는 Studio 화면이 가진다. GCS는 링크 출처와 연결 상태만 보여 준다. 화면의 문장 비교는 없앤다.
  - 실물·시뮬을 섞어 고른 명령 대화의 경고는 그대로 둔다.

### 영역 요약
- 기체 actor 하나가 상태, 신선도, 경보, 펜스 판정, 명령 가능 여부를 한 번의 reduce로 만든다. 화면에 흩어져 있던 판정 사본(신선도 기준, 통신두절, 명령 사전 조건, 경유점 번호)을 서버 한 곳으로 모은다.
- 화면 폴링 5곳(메시지 5 s, 짐벌 지향 5 s, 영상 5 s, 펜스 15 s, 링크 1 s)을 기체 스냅샷 WS 하나의 이벤트로 바꾼다. 모든 응답과 WS 메시지를 생성 타입으로 정하고, 기체 명령 결과는 거부 종류까지 닫힌 enum으로 나눈다.
- 모르는 값을 아는 값처럼 쓰지 않는다. 이동 고도 30 m 기본값, 재기동 뒤 지향 요청, 원천 전환, 준비 상태의 미확인 항목을 모두 `unknown`으로 드러낸다.
- 온보드 펜스와 링크를 SQLite에 기록해, 재기동 뒤에도 링크가 다시 열리고 기체마다 펜스가 등록부와 같은지 내려받지 않고 보인다.
- 비행 전 점검표의 배터리, GPS, EKF, 펜스, 페일세이프 항목을 준비 상태 판정에 넣어 현장에서 GCS 하나로 점검을 끝낸다. 부록 A의 명령 규칙은 하나도 느슨하게 하지 않는다. 강제 disarm은 넣지 않는다.
