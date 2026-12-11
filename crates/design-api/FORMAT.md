# 기체 설계 형식 (`.simidesign`, 판 1)

Studio가 기체 사양 버전마다 만들고 GCS가 들여와 실기체에 연결하는 파일이다. 정의와 검사 함수는 `design-api`의 `VehicleDesign`, `DesignFile`, `read_design`, `verify`다. Studio는 `DesignFile::new`와 `to_bytes`로 쓰고 GCS는 `read_design`으로 읽는다. 형식을 바꾸려면 이 crate를 고치는 simi-gcs PR이 먼저다. 시험 파일은 `tests/fixtures/quad_x.simidesign`이고 Studio도 같은 파일로 자기 쓰기와 읽기를 시험한다.

## 그릇

- 파일 하나가 JSON 객체 하나다. UTF-8이고 BOM은 없다.
- 크기는 4 MiB(`MAX_DESIGN_BYTES`)까지다. 부품 사본이 가장 크다. 바이너리 카탈로그에서 가장 큰 부품(추력 시험표가 있는 모터)이 값 1 048개, 50 KB 안팎이라 부품 64줄을 모두 그런 부품으로 채워도 안에 든다.
- JSON 값은 20만 개(`MAX_DESIGN_VALUES`)까지다. 스칼라, 배열, 객체를 깊이와 상관없이 하나씩 센다. 가장 큰 부품 64개가 6만 7천 개이고 나머지는 수백 개다.
- 엄격한 JSON만 받는다(`simi-wire`의 `strict_text`). 한 객체 안 같은 키 두 번, 64비트를 넘는 정수, 정수 `-0`, BOM, 뒤에 붙은 글자를 거절한다.

## 최상위

```json
{
  "format": "simi-vehicle-design",
  "version": 1,
  "design": VehicleDesign,
  "digest": "<64 hex>"
}
```

- `format`은 언제나 `simi-vehicle-design`이다.
- `version`은 정수 1이다. 다른 판은 `unsupported_version`이다. 이 GCS가 모르는 판이라는 뜻이고 화면은 GCS를 올리라고 안내한다.
- `digest`는 `digest`를 뺀 객체의 정규 JSON(`simi-wire`의 `canonical_json`) sha256이다. 이 값이 설계의 내용 ID다. Studio 계획의 `VehicleDesignId`와 GCS의 `VehicleDesignRef.content_hash`가 이 값이다.

## 정규형

- 파일은 자기 설계를 다시 쓴 정규형과 같은 내용이어야 한다. 다르면 `not_canonical`로 거절한다. 그래서 한 설계에 digest가 둘일 수 없다.
- 실수 칸에는 실수를 쓴다. `2`가 아니라 `2.0`이다. 정수 칸(`revision`, `quantity`)에는 정수를 쓴다.
- 실수 0은 `0.0`으로 쓴다. `-0.0`은 어디에도 쓰지 않는다. 대칭 프레임의 관성곱(`-Σ m·a·b`)처럼 계산이 `-0.0`을 내기 쉬워서 `DesignFile::new`는 열린 객체까지 모든 `-0.0`을 `0.0`으로 바꾼 뒤 digest를 낸다. `read_design`은 `-0.0`이 하나라도 있으면 `not_canonical`로 거절한다.
- `null`을 빼지 않는다. 모르는 값은 키를 두고 `null`을 적는다.
- 공백과 키 순서는 digest에 들어가지 않는다. `to_bytes`는 키를 정렬하고 공백 없이 쓴다.
- 정규 JSON은 키를 유니코드 코드 포인트 순(UTF-8 바이트 순과 같다)으로 정렬한다. UTF-16 단위 순이 아니다. 둘은 BMP 밖 글자에서 갈린다. 그래서 JS 쓰기는 열린 객체 키를 기본 `sort()`로 정렬하면 안 된다.
- 한 리비전의 파일은 한 번 만들어 저장하고 다시 내보낼 때 그 바이트를 그대로 쓴다. 다시 만들지 않는다. 다시 만들면 `code.git_sha`가 바뀌어 digest가 달라지고 GCS는 같은 리비전의 다른 파일로 보고 409를 준다.
- 열린 객체(`values`, 부품 사본의 `items`)는 적힌 그대로 해시에 들어간다. 그 안에서는 `1`과 `1.0`이 다른 값이다.

## 설계 (`VehicleDesign`)

길이는 m, 질량은 kg, 각도는 rad다. 위치는 프레임 기하 중심에서 앞(`forward_m`), 오른쪽(`right_m`), 아래(`down_m`)다. 모르는 값은 `null`이고 기본값으로 채우지 않는다.

| 필드 | 뜻 |
| --- | --- |
| `id` | Studio 사양 id. `a-z`, `0-9`, `-`, `_`로 1~100자이고 첫 글자는 영문 소문자나 숫자다. 사양의 모든 리비전이 같은 id다 |
| `revision` | 사양 리비전. 1부터 센다. 리비전은 바뀌지 않는다. 사양을 고치면 새 리비전, 새 파일이다 |
| `name` | 화면 이름. 비지 않은 100자 이하, 제어 문자 없음 |
| `airframe` | `{ "class": "multicopter", "layout": "quad_x" \| "hexa_x" \| "octo_x" }`. PX4 기준 airframe 4001, 6001, 8001이다 |
| `summary` | 이륙 질량 `takeoff_mass_kg`(0 초과 1000 이하), 무게중심 `center_of_mass`, 무게중심 기준 관성 `inertia_kg_m2`(`xx yy zz xy xz yz`, 앞·오른쪽·아래 축, 곱관성은 `-Σ m·a·b`), 이륙 질량 호버 배터리 전류 `hover_current_a`, 완충 호버 시간 `hover_flight_time_s` |
| `parts` | 부품표. 줄마다 `{ part: PartRef, entry: PartEntry, quantity }`. 64줄까지 |
| `rotors` | 펌웨어 모터 번호 순서. `airframe`의 모터 수와 같아야 한다 |
| `battery` | 배터리 부품 `PartRef` 또는 `null` |
| `stations` | 탑재 자리. 16개까지 |
| `params` | 파라미터 기준값. `{ "px4": { 이름: 값 }, "ardupilot": { 이름: 값 } }` |
| `values` | Studio 사양 값. 이름별 `{ value, basis }` |
| `environment_baseline` | `summary`를 계산한 공기. `air_density_kg_m3`, `temperature_k` |
| `code` | 계산한 코드. `crate_version`(64자 이하), `git_sha`(소문자 hex 40자) |
| `catalog` | 부품을 가져온 카탈로그의 digest(소문자 hex 64자) 또는 `null` |

### 부품표

- `part`는 `PartRef { id, revision }`이다. `revision`은 쓴 쪽(Studio) 카탈로그의 리비전이다. GCS 카탈로그는 들여온 순서로 리비전을 따로 매기므로 이 번호가 GCS 리비전과 같다고 보지 않는다.
- `entry`는 그때 부품 값의 사본이다. 모양은 카탈로그 스냅샷의 `PartEntry`와 같고 `catalog-api/FORMAT.md`의 부품 규칙을 따른다. 사진은 싣지 않는다. `photo_sha256`은 적힌 대로 두지만 이 파일 안의 무엇도 가리키지 않는다.
- 설계의 뜻은 사본이다. 카탈로그에서 그 부품이 바뀌거나 사라져도 설계는 같은 기체다.
- `entry.id`는 `part.id`와 같아야 한다. 한 `PartRef`는 한 줄에만 나온다. `quantity`는 1 이상이다.

### 로터

- 줄마다 `position`, 위에서 본 회전 방향 `spin`(`clockwise` 또는 `counter_clockwise`), 모터 `motor`, 프로펠러 `propeller`, 추력 상수 `thrust_constant_n_s2_per_rad2`(추력 = 상수 x 회전수²), 모멘트 상수 `moment_constant_m`, 최대 회전수 `max_rotor_speed_rad_s`, 시정수 `time_constant_up_s`·`time_constant_down_s`, 호버 동작점 `hover { thrust_n, current_a }`다.
- 숫자는 모르면 `null`이고 알면 0보다 크다.

### 탑재 자리

- `{ id, label, position, part }`. `id`는 `a-z`, `0-9`, `-`, `_`로 1~32자이고 설계 안에서 한 번만 나온다. 장착 기록이 이 id로 자리를 가리킨다.
- `part`는 그 자리에 설계가 다는 탑재 장비다. 카메라, 짐벌, 짐벌 카메라, 기타 탑재 부품 줄이거나 `null`이다.

### 참조 규칙

- `rotors[].motor`는 모터 줄, `rotors[].propeller`는 프로펠러 줄, `battery`는 배터리 줄, `stations[].part`는 탑재 부품 줄이어야 한다. 없는 줄은 `part_missing`, 종류가 다르면 `part_kind`다.

### 파라미터 기준값

- 이름은 MAVLink 파라미터 id다. `A-Z`, `0-9`, `_`로 1~16자다. 값은 실수다. MAVLink가 파라미터를 실수로 나르므로 정수 파라미터도 `1.0`처럼 쓴다.
- 실기체에 뜻이 있는 값만 둔다. 시뮬 전용 값(`SIM_*`)은 넣지 않는다. GCS 설계 대비 비교(G5-18)가 현재 FC 값과 견준다.

### 사양 값

- `values`는 열린 객체다. 이름(64자 이하)별 `{ value, basis }`이고 `basis`는 `estimated`, `datasheet`, `log_calibrated`, `test_verified` 중 하나다. 다른 키가 더 있어도 된다. GCS는 읽지 않는다.

## 모르는 필드

- `values`와 부품 사본의 `items`를 빼면 모든 객체에서 모르는 필드를 거절한다. 읽는 쪽이 모르는 필드를 버리면 그 필드의 뜻이 조용히 사라지기 때문이다.
- 형식의 뜻을 바꾸는 필드는 `version`을 올린다. 판을 올린 파일은 GCS를 먼저 올려야 들어간다.

## 검사 순서

`read_design`이 이 순서로 보고 하나라도 어긋나면 거절한다.

1. 크기(`too_large`).
2. 엄격한 JSON(`unreadable`, `too_many_values`).
3. `format`(`not_a_design`)과 `version`(`unsupported_version`).
4. `digest`(`digest_mismatch`). digest가 맞기 전에는 내용을 믿지 않는다.
5. 모양. 필드 이름과 타입, id 규칙(`unreadable`).
6. 정규형(`not_canonical`). 실수 `-0.0`이 있거나 다시 쓴 설계가 같은 digest를 내지 않는 경우다.
7. 설계 규칙. `revision`, `name`, `summary`, 부품표(`too_many_parts`, `part_ref`, `part_quantity`, `part_invalid`, `part_duplicate`), `rotor_count`, 로터 값(`rotor`), 참조(`part_missing`, `part_kind`), 탑재 자리(`too_many_stations`, `station_duplicate`, `station_label`), `value`, `environment`, `code`, `catalog`.

`verify(bytes, reference)`는 `read_design`에 더해 파일이 `reference`가 가리키는 설계(id, 리비전, digest 모두)인지 본다. 아니면 `reference_mismatch`다. GCS는 저장한 사본을 읽을 때마다 이것으로 다시 확인한다.

## GCS 들여오기와 연결

- `POST /api/fleet/v1/designs`. 요청 본문이 파일 그대로다. 관리자만 부른다. 본문은 받는 동안 세고 4 MiB를 넘으면 413 `design_too_large { max_bytes }`다.
- 검사를 통과한 파일만 저장한다. 파일 바이트를 digest 기준으로 그대로 두고, 같은 트랜잭션에서 감사 기록(`fleet.design.import`. digest, 설계 id, 리비전, 바이트 수)을 남긴다. 거절한 파일은 저장하지도 감사하지도 않는다.
- 이미 있는 파일을 다시 들여오면 아무것도 쓰지 않고 `created: false`다.
- 같은 설계 id와 리비전에 다른 파일이 오면 409 `design_revision_conflict { design, revision }`이다. 리비전은 바뀌지 않으므로 고친 설계는 새 리비전으로 온다.
- 저장한 파일은 고치지도 지우지도 않는다. 그래서 기체가 가리키는 설계는 연결한 때의 바이트 그대로다.
- `PUT /api/fleet/v1/vehicles/{sysid}/design`(`{ "content_hash": "<64 hex>" | null }`)이 등록된 기체에 들여온 설계를 연결하거나 푼다. 감사 기록은 `fleet.registry.design`이다. 등록되지 않은 기체는 404 `vehicle_not_registered`, 없는 설계는 404 `design_not_found`, digest 모양이 틀리면 422 `invalid_content_hash`다.
- 기체 목록의 `design`이 `VehicleDesignRef { id, revision, content_hash }`다. `GET /api/fleet/v1/vehicles/{sysid}/design`은 연결한 설계의 이름, 기체 분류, 이륙 질량, 탑재 자리를 준다. 장착 위치 고르기는 이 탑재 자리를 쓴다. 설계가 없으면 `design`이 `null`이고 고를 자리가 없다.
- 그 밖의 오류는 422 `design_version_unsupported { version, supported }`, 422 `design_invalid { problem, at? }`다. `problem`은 위 검사 순서의 이름이고 `at`은 어긋난 곳(부품 `id@revision`, 자리 id, 값 이름, 로터 번호)이다.

# 파라미터 제안 형식 (`simi-param-proposal`, 판 1)

한 기체 설계와 한 펌웨어에 맞춘 파라미터 값 제안이다. 정의와 검사 함수는 `design-api`의 `ParamProposal`, `ProposalItem`, `read_proposal`이다. Studio가 쓰고 GCS가 읽는다(Studio S0-17). 형식을 바꾸려면 이 crate를 고치는 simi-gcs PR이 먼저다.

## 그릇과 최상위

```json
{
  "format": "simi-param-proposal",
  "version": 1,
  "design": { "id": "...", "revision": 3, "content_hash": "<64 hex>" },
  "firmware": "ardupilot",
  "items": [{ "name": "WPNAV_SPEED", "value": 800.0, "reason": "...", "source": "..." }]
}
```

- 파일 하나가 JSON 객체 하나다. UTF-8이고 256 KiB(`MAX_PROPOSAL_BYTES`)까지다.
- 엄격한 JSON만 받는다(`simi-wire`의 `strict_text`). 한 객체 안 같은 키 두 번은 거절한다.
- `format`은 언제나 `simi-param-proposal`이고 `version`은 정수 1이다.
- `design`은 제안을 만든 설계의 `VehicleDesignRef`다. GCS는 기체에 연결한 설계와 id, 리비전, digest가 모두 같을 때만 쓴다.
- `firmware`는 `px4` 또는 `ardupilot`이다. 기체 목록의 펌웨어와 같아야 쓴다.
- 모든 객체에서 모르는 필드를 거절한다.

## 항목

- `items`는 1~256개(`MAX_PROPOSAL_ITEMS`)다. GCS 파라미터 묶음 쓰기 한 번의 최대 줄 수와 같다.
- `name`은 MAVLink 파라미터 id다. `A-Z`, `0-9`, `_`로 1~16자이고 한 파일에 한 번만 나온다.
- `value`는 유한한 실수다. 정수 파라미터도 `1.0`처럼 쓴다.
- `reason`은 그 값을 고른 까닭으로 1~500자, `source`는 값을 낸 곳으로 1~100자다. GCS는 둘을 화면에 그대로 보인다.

## GCS 미리보기와 적용

- `POST /api/fleet/v1/vehicles/{sysid}/param-proposal/preview`가 제안 줄마다 현재 FC 값, 상태(`same`, `differs`, `missing_on_vehicle`), 안전 파라미터 여부, 고를 수 있는지를 보인다. 안전 파라미터와 기체에 없는 파라미터는 고를 수 없고 `blocked_by`가 까닭을 적는다.
- `POST .../param-proposal/apply`는 관리자만 부른다. 고른 줄만 G5-16 파라미터 쓰기 경로로 쓴다. 미리보기의 `plan_digest`가 같아야 하고, 줄마다 보내기 바로 전에 시동 차단(`ParamWrite`)을 지난다.
- 오류는 422 `proposal_invalid { problem }`, 409 `proposal_design_mismatch`, 409 `proposal_firmware_mismatch`, 422 `proposal_row_not_selectable`, 422 `proposal_row_unknown`이다. 연결한 설계를 읽지 못하면 503 `design_unavailable`이다.
