# Python fixture

Rust로 옮긴 계산을 옛 Python 백엔드의 출력과 맞춰 본다. 덤프 스크립트가 옛 함수를 직접 불러 입력과 출력을 JSON으로 쓰고, Rust 시험은 이 JSON을 읽어 허용오차 안에서 비교한다. 옛 함수를 흉내 낸 재구현은 쓰지 않는다. 판정자는 옛 코드 그 자체다.

## 묶음

| 파일 | 옛 함수 | 사례 | 읽는 PR |
| --- | --- | --- | --- |
| `geo/tm_pairs.json` | `backend.spatial.query.to_metric`, `from_metric` | 4326↔5179 점 2000쌍 | G2-16 |
| `geo/fence_clamp.json` | `backend.spatial.geofence.GeofenceMonitor.clamp_destination` | goto 펜스 클램프 300건 | G2-16 |
| `wire/float_repr.json` | `json.dumps`(드론 정규 JSON 규칙) | 실수 2000개 | G1-01 |
| `wire/jcs.json` | `backend.platform.storage.canonical_json.canonical_bytes` | 문서 27건, 실수 2000개 | G1-01 |
| `wire/drone_release.json` | 드론 `build_release_bundle.write_bundle`, `sign_manifest`, `dxsky_setup.release.read_signed_manifest`, `TrustedReleaseKeys.verify`, `dxsky_common.model_signature.check_signature` | 드론 SW 번들 4건, 모델 서명 4건 | G1-02 |
| `mavlink/modes.json` | `backend.telemetry.mavlink_telemetry_decoder.decode`, `backend.contracts.mavlink_flight_modes.mode_category`, `backend.commands.dispatch._encode` | HEARTBEAT 모드 해석 1398건, set_mode 108건 | G2-05 |
| `mavlink/commands.json` | `backend.commands.dispatch._encode`, `_encode_point_gimbal_at` | 명령 인코딩 111건 | G2-05 |
| `mavlink/params.json` | `backend.contracts.mavlink_parameter_codec.encode_parameter_value`, `decode_parameter_value` | 파라미터 wire 값 272건 | G2-05 |
| `accounts/scrypt.json` | `backend.accounts.password_hashing.hash_password`, `verify_password` | 비밀번호 해시 10건 | G2-03 |
| `models/registration_checks.json` | `backend.model_registry.model_registry_service.ModelRegistryService._prepare_package`, `_start_import`, `_prepare_import`, `backend.model_registry.registration_checks.fail_rejected` | `.dxmodel` 등록 93건, `.onnx` 초안 12건, `.onnx` 확인 7건 | G5-21 |
| `models/onnx_checker.json` | `backend.model_registry.onnx_inspection.inspect_onnx` | ONNX 체커 규칙별 모델 323건, 잘못된 중첩 칸 177건, 모르는 칸 74건 | G5-21 |

## 돌리기

덤프는 옛 저장소가 있는 개발 PC에서만 돈다. CI에는 옛 저장소가 없으므로 CI는 덤프를 돌리지 않고, 만든 JSON을 커밋한다.

```sh
uv venv parity/fixtures/.venv --python 3.12
uv pip sync -p parity/fixtures/.venv parity/fixtures/requirements.txt
parity/fixtures/.venv/Scripts/python parity/fixtures/dump/geo.py
parity/fixtures/.venv/Scripts/python -m pytest parity/fixtures/tests
```

- 옛 저장소 경로는 환경 변수 `OLD_GCS`로 준다. 없으면 `C:/workspace/01_company/gcs/old/dx-sky_gcs`다.
- 옛 저장소는 읽기만 한다. `common.py`가 바이트코드 쓰기를 끄고 import하므로 옛 저장소에 `__pycache__`도 남지 않는다.
- 옛 저장소에 커밋하지 않은 변경이 있으면 덤프가 멈춘다. 머리에 적는 커밋이 실제 코드와 달라지기 때문이다.
- `requirements.txt`의 판은 옛 저장소 `uv.lock`에서 그대로 옮겼다. 옛 백엔드와 같은 PROJ·GEOS로 계산해야 fixture가 옛 동작을 대표한다. 덤프에 새 패키지가 필요하면 `uv.lock`의 판으로 더한다.
- `--out 디렉터리`를 주면 그 아래에 쓴다. 주지 않으면 `parity/fixtures/<영역>/`에 쓴다.

## 파일 형식

파일 하나는 JSON 객체 하나다. 머리 네 칸이 이 순서로 먼저 오고 그다음이 `cases`다.

| 칸 | 뜻 |
| --- | --- |
| `source` | 출력을 낸 옛 함수 목록. `모듈.함수` 꼴이고 함수 객체에서 뽑는다 |
| `commit` | 덤프한 옛 저장소의 `git rev-parse HEAD` |
| `tolerance` | 비교 허용오차. 칸 이름은 묶음마다 다르다 |
| `generated_by` | 덤프 스크립트 경로, 난수 seed, 계산에 영향을 주는 패키지 판(PROJ, GEOS 등) |
| `cases` | 사례 목록. 한 줄에 사례 하나 |

- 같은 입력이면 다시 돌려도 바이트가 같다. `dump_is_deterministic` 시험이 덤프를 두 번 돌려 확인한다.
- 키는 정렬하고 구분자에 공백을 넣지 않는다. 실수는 Python의 최단 왕복 표기(`repr`)로 쓴다. 날짜·시각처럼 돌릴 때마다 바뀌는 값은 넣지 않는다.
- 입력 좌표는 쓰기 전에 반올림한다(도 단위 소수 9자리, 미터 단위 소수 3자리). JSON에 적힌 값이 옛 함수에 들어간 값 그대로다.
- 좌표는 `{"lat": .., "lon": ..}`처럼 이름 붙은 칸으로 쓴다. 축 순서를 배열 위치로 정하지 않는다.

## 허용오차 약속

- 기본값은 좌표 1 mm, 고도 1 cm, 판정 섹션 값 1e-6 상대 오차다(`docs/plan/simi-gcs.md` 시험 체계).
- 도 단위 좌표의 1 mm는 `1e-8`도로 적는다. 위도 1.1 mm, 북위 38도의 경도 0.9 mm에 해당한다.
- 판정 결과(통과, 클램프, 거절)와 펜스 이름처럼 이산값은 `"exact"`로 적고 그대로 같아야 한다.
- 사례는 판정선에서 허용오차보다 충분히 떨어뜨려 만든다. `geo.py`는 여유선과 1 m 이동 한계에서 1 cm 이상 떨어뜨린다. 허용오차 안의 오차로 판정이 뒤집히는 사례는 비교할 수 없기 때문이다.
- 사람이 읽는 문구(`detail`)는 참고로만 싣는다. 비교 대상이 아니다.

## geo 묶음

### `tm_pairs.json`

- 앞 1000건은 `fn: "to_metric"`이다. `lon`, `lat`이 입력이고 `x`, `y`가 출력이다.
- 뒤 1000건은 `fn: "from_metric"`이다. `x`, `y`가 입력이고 `lon`, `lat`이 출력이다.
- 범위는 독도와 백령도를 포함한 한국 전역이다. UTM-K 원점(127.5, 38.0)과 서울, 제주, 독도, 백령도, 마라도를 고정점으로 앞에 둔다.

### `fence_clamp.json`

- 사례 칸은 `vehicle_id`, `fences`(이름, `keep_in`·`keep_out`, 꼭짓점, 적용 기체), `fences_loaded`, `from`(기체 위치, 없으면 `null`), `to`(goto 목표), `result`다.
- `result.outcome`은 `unchanged`, `clamped`, `geofence_blocked`, `geofence_unknown` 중 하나다. 옛 `CommandDispatcher._gate_goto`가 클램프 결과를 오류 코드로 바꾸는 규칙과 같다.
- `result.point`는 클램프된 목표이고 거절이면 `null`이다. `result.fence`는 막은 펜스 이름이다.
- `fences_loaded: false`는 저장소를 붙였지만 아직 펜스를 불러오지 못한 상태다. 옛 코드는 이때만 `geofence_unknown`을 낸다. 펜스가 하나도 없으면 옛 코드는 목표를 그대로 통과시킨다(`no_fence`).

| `category` | 건수 | 만드는 상황 |
| --- | --- | --- |
| `inside` | 40 | 위치와 목표 모두 허용 구역 안쪽 깊이 |
| `outside` | 50 | 허용 구역 밖이나 금지 구역 안으로 가는 목표 |
| `near_edge` | 40 | 목표가 여유선 5 m 근처. 여유 띠 안, 경계 바로 밖, 여유선 바로 안쪽 |
| `sub_1m` | 30 | 여유선에 붙은 위치에서 바깥으로. 1 m 미만은 거절, 1 m 조금 넘으면 클램프 |
| `no_fence` | 20 | 펜스 없음. 위치가 있는 경우와 없는 경우 |
| `already_outside` | 40 | 위치가 이미 펜스 판정선 밖. 그 펜스는 무시된다 |
| `no_position` | 30 | 기체 위치 없음. 목표만으로 판정. 금지 구역 둥근 모서리 포함 |
| `vehicle_filter` | 15 | 적용 기체 목록에 있는 기체와 없는 기체 |
| `fences_unknown` | 10 | 펜스를 불러오지 못한 상태 |
| `multi_shape` | 25 | 허용 구역 안 금지 구역, ㄱ자 오목 펜스, 육각형을 가로지르는 금지 구역 |

## wire 묶음

- 드론과 바이트까지 같아야 하는 정규화 두 가지를 잰다. 허용오차는 없다(`"exact"`).
- 실수 칸 `bits`는 IEEE 754 binary64 비트를 16진 16자리로 쓴다. 십진 문자열을 다시 읽는 과정이 시험에 끼지 않게 하려는 것이다.

### `float_repr.json`

- 드론 `dxsky_common/canonical_json.py`의 규칙은 표준 라이브러리 `json.dumps` 그 자체다. 그래서 이 덤프는 옛 저장소 없이 돈다. `commit`은 `null`이다.
- `repr`은 실수 하나를 그 규칙으로 쓴 문자열이다. `1e+16`, `1e-05`, `-0.0`, `5e-324`처럼 Python `repr` 표기를 따른다.
- 사례는 경계값 목록, 10의 거듭제곱과 그 양옆 값 중 600개, 그다음 seed 8785의 난수 값이다. 난수는 임의 비트, 비정규수, 소수 자릿수를 자른 값, 위경도, 큰 정수 실수, 넓은 지수 범위를 섞는다.
- CI의 `vectors-sync` 작업이 덤프를 다시 돌려 커밋한 파일과 바이트를 비교한다.

### `jcs.json`

- 옛 GCS가 임무 문서 해시(`gcs-canonical-json/v1`)에 쓴 RFC 8785 정규화다. `rfc8785` 패키지 0.1.4로 계산한다.
- 옛 `canonical_json.py`의 패키지 `__init__`은 데이터베이스 층을 import한다. 덤프는 그 파일 하나만 불러 `rfc8785` 말고는 필요 없게 한다.
- 문서 사례는 `document`와 `jcs`, `sha256`이다. 옛 코드가 거절한 문서는 `jcs` 대신 `error`에 예외 이름을 쓴다(`IntegerDomainError`).
- 문서는 옛 `tests/storage/test_canonical_json.py`의 벡터, UTF-16 키 순서·이스케이프·정수 범위 사례, 옛 `tests/flight_records/fixtures/`의 실제 임무 payload 3건이다.
- 실수 사례는 `float_repr.py`와 같은 2000개를 `bits`와 `jcs`로 쓴다.

### `drone_release.json`

- 판정자는 옛 GCS가 아니라 드론 저장소다. 덤프는 환경 변수 `DRONE`(없으면 `C:/workspace/01_company/gcs/old/dx-sky_drone`)의 저장소를 import한다. 그 저장소의 HEAD가 `parity/pins.toml`의 `drone_commit`과 다르면 멈춘다.
- `kind: "drone_release"`는 드론 SW 번들 하나다. 드론의 `write_bundle`이 `.tar.xz`를 만들고 `sign_manifest`가 서명한다. `verdict`는 드론 설치기의 판정이다. `verified`이면 서명한 `key_id`와 `manifest_utf8`을 싣고, 아니면 드론의 오류 단어(`bad_signature`, `untrusted_key`, `bad_bundle`)를 싣는다.
- `kind: "model_signature"`는 AI 모델 `signature.json` 하나다. `state`는 드론 `check_signature`의 판정(`verified`, `invalid`, `unknown_key`)이다. 서명 대상은 `vectors-ai.json`의 release digest다.
- 서명 키는 seed `0a`×32와 `0b`×32에서 만든다. Ed25519 서명은 결정적이고 번들 시각은 0으로 고정한다. 같은 Python에서 다시 돌리면 바이트가 같다.

## mavlink 묶음

- 세 파일 모두 이산값이라 허용오차가 없다. 실수는 float32로 반올림한 뒤 비트가 같아야 한다. JSON에 NaN이 없으므로 `null` 실수는 wire의 NaN이다.
- 덤프는 pymavlink 2.4.50 판에 기댄다. ArduPilot 모드 이름은 그 판의 `mode_string_v10` 표에서 나온다.

### `modes.json`

- `kind: "heartbeat"`는 HEARTBEAT 하나를 옛 디코더에 넣은 결과다. 칸은 `autopilot`, `type`, `base_mode`, `custom_mode`, `mode`, `category`다.
- ArduPilot은 pymavlink가 모드 표를 주는 MAV_TYPE 12개(멀티콥터 8, 고정익 1, VTOL 3)에 `custom_mode` 0~32를 넣는다. PX4는 MAV_TYPE 3개에 main·sub 0~9 조합과 하위 16비트를 채운 값 하나를 넣는다. `base_mode`는 사용자 정의 모드 표시가 있는 것과 없는 것 둘이다.
- 옛 `mode`가 `UNKNOWN`이거나 `Mode(`로 시작하면 표에 없는 모드다. Rust는 `Mode::Unknown`을 낸다.
- `kind: "set_mode"`는 쿼드콥터 상태에서 옛 `set_mode` 명령 인코딩이다. 요청 이름은 세 모드 표의 이름, 별칭, 틀린 이름 셋(`WARP`, 소문자 `guided`, 빈 문자열)이다. 실패는 `{"error": "unknown_mode"}`다.

### `commands.json`

- `kind: "command"`는 동사 하나를 옛 `_encode`에 넣은 결과다. 기체 상태는 쿼드콥터 하나이고 펌웨어(ArduPilot, PX4)와 home 해발 고도(있음, 없음)만 바꾼다. 위치는 `here`, 기수는 `heading_deg`다.
- `result`는 `long`(명령 번호와 param 7개), `int`(명령 번호, frame, param 4개, `x`, `y`, `z`), `error`(옛 오류 코드) 중 하나다. 오류는 펌웨어 때문에 생기는 `home_unknown`, `unsupported_firmware`만 싣는다. 입력 범위 검사는 ops 명령 타입이 맡는다.
- `kind: "point_gimbal_at"`는 `_encode_point_gimbal_at`에 고도·오차를 주고 뺀 세 건이다.

### `params.json`

- `kind: "encode"`는 값 하나를 관례(`cast`, `bytewise`)와 타입별로 옛 인코더에 넣은 결과다. `wire_bits`는 float32 비트이고 거절이면 `null`이다. `decoded`는 그 wire를 다시 해석한 값이다.
- 옛 인코더는 float64를 돌려주고 보낼 때 float32로 반올림된다. 덤프는 float32로 반올림한 wire를 해석한다. 그래서 `cast`의 큰 정수는 왕복하지 않는다.
- `kind: "decode"`는 wire 비트 하나의 해석이다. `cast`의 `.5` 사례가 반올림 규칙(짝수 쪽)을 고정한다.

## accounts 묶음

### `scrypt.json`

- 옛 `hash_password`가 만든 해시다. 사례 칸은 `algorithm`, `password`, `salt`, `hash`이고 `salt`와 `hash`는 16진 문자열이다. 이산값이라 허용오차가 없다.
- `algorithm`은 옛 `ALGORITHM_ID`(`scrypt$n=16384,r=8,p=1,dklen=32`)다. 옛 스키마가 행마다 이 값을 두었으므로 사례마다 싣는다.
- 옛 함수는 salt를 `secrets.token_hex`로 뽑는다. 덤프는 그 이름만 seed 2203의 난수로 바꾼다. 해시 계산은 옛 코드 그대로다.
- 옛 `backend.accounts` 패키지 `__init__`은 계정 서비스와 저장소를 import한다. 덤프는 `password_hashing.py` 파일 하나만 불러 표준 라이브러리 말고는 필요 없게 한다.
- 새 제품은 옛 해시를 옮기지 않는다(이관 없음). 이 묶음은 알고리즘과 파라미터를 고정하는 데만 쓴다.

## models 묶음

### `registration_checks.json`

- 모델을 올렸을 때 옛 GCS가 채우는 등록 검사 칸이다. 이산값이라 `board`는 `"exact"`다.
- 덤프는 옛 `ModelRegistryService`를 생성자 없이 만들고 저장소 없이 동기 단계(`_prepare_package`, `_start_import`, `_prepare_import`)를 부른다. 비동기 래퍼가 그 앞뒤에서 하는 칸 조작(`onnx_upload_cells`, 확인 전 `reset`과 `file_format`)과 `PackageRejected` 처리(`fail_rejected`)도 같은 순서로 한다.
- 옛 `backend.model_registry` 패키지 `__init__`은 Postgres 어댑터를, `backend.platform.storage`의 `__init__`은 데이터베이스 층을 import한다. 덤프는 두 패키지를 빈 모듈로 등록해 그 아래 파일만 불러온다.
- 바꾼 것은 GCS 시험 추론 하나다. `gcs_test_inference.run_test_inference`가 ONNX Runtime 대신 고정 통과 결과를 낸다. Rust는 시험 추론을 하지 않으므로 `test_inference` 칸은 모든 판에서 뺀다. 칸의 `ms`도 뺀다.
- `flow`는 `dxmodel`, `onnx_draft`, `onnx_confirm` 중 하나다. `input_b64`는 올린 바이트(`.dxmodel` zip 또는 `.onnx`)다. `onnx_confirm`은 초안 단계를 먼저 돌리고 `confirmation`으로 확인한 판을 싣는다.
- `rejected`는 영구 거절의 `stage`, `reason`이고 받았으면 `null`이다. `inspection`과 `manifest_check`는 검사기까지 갔을 때만 있다. `release_digest`는 `dxmodel`, `onnx_confirm`에서 받았을 때만 있다. `onnx_draft`는 `suggested_adapter`, `manifest_draft`, `labels`도 싣는다.
- ONNX 모델은 덤프가 `onnx.helper`로 만든다. 출력이 상수인 작은 그래프이고 외부 데이터 사례 말고는 모두 `onnx.checker`를 통과한다. 빈 파일 사례(`draft_empty`)만 체커가 거절한다(`onnx_invalid`, ir_version 없음).
- 서명 키는 seed `0c`×32(신뢰 키)와 `0d`×32(모르는 키)에서 만든다. zip 항목 시각은 1980-01-01로 고정한다.
- `.dxmodel` 사례는 옛 GCS가 내는 거절 이유마다 하나 이상 있다. `package`, `manifest`, `labels`, `onnx`, `signature` 단계의 이유다. 시험 추론을 바꿔 두었으므로 `test`, `inference` 단계 이유는 없다. `bundle_too_large`도 없다. `release_too_large` 검사를 지난 묶음은 32 MiB를 넘지 않는다.
- 머리가 틀린 zip은 `zipfile`로 쓴 뒤 `patch_zip`이 항목의 central directory나 local header 칸을 고쳐 만든다. 실제 데이터 없이 선언 크기만 키운 사례(`too_large`, `entry_too_large`, `release_too_large`)도 이렇게 만든다.
- 옛 GCS는 받았지만 Rust가 일부러 거절하는 zip이 다섯 건 있다. bzip2 항목, LZMA 항목, Unicode Path 칸(0x7075)으로 이름을 바꾸는 항목, local header의 CRC가 다른 항목, DOS reparse point 항목이다. `crates/fleet-models/tests/registration_checks.rs`의 `STRICTER`가 이 다섯 건과 Rust의 거절 이유를 적고, 이 사례는 거절만 비교한다.
- 옛 서비스가 `PackageRejected` 말고 다른 예외로 멈추면 그 사례에 `python_error`(예외 이름)를 싣는다. 지금 사례 중에는 없다.

### `onnx_checker.json`

- ONNX 모델 하나를 옛 `inspect_onnx`에 넣은 판정이다. 옛 함수는 `onnx.load`, 외부 데이터 거절, `onnx.checker.check_model` 순서로 본다. 이산값이라 `verdict`는 `"exact"`다.
- 사례 하나가 체커 규칙 하나를 건드린다. 통과 사례와 거절 사례는 그 규칙이 읽는 칸 하나만 다르다. `id`의 앞 낱말이 규칙 묶음이다(`wire`, `depth`, `model`, `graph`, `initializer`, `external`, `tensor`, `sparse`, `order`, `ssa`, `node`, `verify`, `attribute`, `subgraph`).
- `malformed_` 사례는 ONNX 스키마의 중첩 메시지 칸과 packed 목록 칸마다 하나씩이다. `onnx` 패키지의 descriptor에서 칸을 뽑아 그 칸에 깨진 바이트를 넣는다. 주 그래프, 학습 그래프, 함수 세 길로 넣는다. `onnx.load`는 체커가 보지 않는 칸도 파싱하기 때문이다. `unknown_` 사례는 메시지마다 스키마에 없는 칸을 wire 종류별로 넣는다.
- 모델은 덤프가 protobuf wire 바이트로 직접 쓴다. 잘린 칸이나 두 번 나온 메시지처럼 `onnx.helper`로 만들 수 없는 인코딩도 사례이기 때문이다.
- 칸은 `id`, `input_b64`(`.onnx` 바이트), `rejected`(`stage`, `reason`. 받았으면 `null`), `inspection`(받았을 때 옛 `OnnxInspection.to_json()`)이다.
- 체커는 외부 데이터 위치를 작업 디렉터리 기준으로 찾는다. 덤프는 빈 임시 디렉터리에서 돌아 그런 파일이 없다.
- Rust가 일부러 더 엄하게 거절하는 사례는 `crates/model-api/tests/onnx_checker.rs`의 `STRICTER` 표에 이유와 함께 있다. 그 밖의 사례는 판정이 같아야 한다.

### `crates/model-api/data/onnx_op_schemas.tsv`

- fixture가 아니라 Rust 체커가 읽는 연산자 표다. `dump/onnx_op_schemas.py`가 `onnx.defs.get_all_schemas_with_history()`에서 뽑는다. 옛 저장소 없이 돈다.
- 표의 내용은 ONNX 프로젝트의 것이다(Apache-2.0, `onnx` 1.23.2). 파일 머리에 출처와 라이선스를 적는다.
- `requirements.txt`의 `onnx` 판을 올리면 이 표와 `onnx_checker.json`을 함께 다시 만든다.

## 새 묶음 더하기

1. 옛 백엔드에서 비교할 함수를 찾는다. 재구현하지 않고 그 함수를 부른다.
2. `parity/fixtures/dump/<영역>.py`를 만든다. `common.use_old_backend()`를 먼저 부르고 그 뒤에 `backend`를 import한다. 입력은 고정 seed의 `random.Random`으로 만든다.
3. `common.write_fixture(경로, 머리, 사례)`로 쓴다. 머리는 `source`, `commit`, `tolerance`, `generated_by` 네 칸이고 `source`는 `common.source_of(함수)`로 채운다.
4. `--out` 인자를 받게 하고 `tests/test_dump.py`의 `DUMPS`에 스크립트와 파일 이름을 더한다.
5. 이 README의 묶음 표와 묶음 절을 채운다.
6. 덤프를 돌려 만든 JSON을 커밋한다. 덤프에 쓴 옛 커밋은 파일 머리에 남는다.
