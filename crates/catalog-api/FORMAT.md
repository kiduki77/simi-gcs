# 카탈로그 스냅샷 형식 (`.simicatalog`, 판 1)

Studio가 부품 카탈로그를 내보내고 GCS가 들여오는 파일이다. 정의와 검사 함수는 `catalog-api`의 `CatalogSnapshot`이다. Studio는 같은 타입으로 쓰고 GCS는 같은 타입으로 읽는다. 시험 파일은 `tests/fixtures/minimal.simicatalog`다.

## 그릇

- 파일 하나가 JSON 객체 하나다. UTF-8이고 BOM은 없다. 사진은 base64로 객체 안에 넣는다.
- zip을 쓰지 않는다. 압축이 없으니 압축 폭탄이 없고, 이름이 없으니 경로 탈출과 같은 이름 두 번이 없다. 막을 것이 크기 상한, 엄격한 JSON, 해시 셋으로 줄어든다. 해시를 검사하는 코드(`simi-wire`의 `strict_text`, `ContentHash`)도 이미 있는 것을 그대로 쓴다.
- 대신 base64로 사진이 3분의 1 커진다. 옛 저장소 사진 168장이 3.4 MB라 파일은 5 MB 안팎이다. 이 크기에서는 해가 없다.
- GCS는 파일 전체가 64 MiB(`MAX_SNAPSHOT_BYTES`)를 넘으면 읽지 않고 거절한다. 사진 한 장은 풀어서 10 MiB(`MAX_PHOTO_BYTES`)까지다. Studio 부품 사진 상한과 같다. 부품은 10 000개(`MAX_PARTS`)까지다.
- JSON 값은 200만 개(`MAX_SNAPSHOT_VALUES`)까지다. 스칼라, 배열, 객체를 깊이와 상관없이 하나씩 센다. 파싱한 값 하나는 글자보다 수십 바이트를 더 차지하므로, 상한이 없으면 `0,`만 64 MiB 늘어놓은 파일이 메모리를 기가바이트 단위로 쓴다. 상한을 넘는 값을 만나면 그 자리에서 읽기를 멈춘다.
- 200만은 바이너리 카탈로그에서 잰 값이다. 부품 하나가 평균 145개 값이다. 모터의 추력 시험표가 가장 커서 1 048개다. 평균으로 부품 10 000개면 145만 개라 상한 안에 든다. 상한에 닿은 64 MiB 파일을 읽을 때 메모리는 재어 보니 410 MiB 안팎이었다(키 200만 개짜리 객체, 가장 무거운 모양).

## 최상위

```json
{
  "format": "simi-catalog-snapshot",
  "version": 1,
  "parts": [ PartEntry, ... ],
  "photos": [ { "sha256": "<64 hex>", "base64": "<패딩 있는 표준 base64>" }, ... ],
  "digest": "<64 hex>"
}
```

- `format`은 언제나 `simi-catalog-snapshot`이다. 다른 값이면 스냅샷이 아니다.
- `version`은 정수 1이다. 다른 판은 `snapshot_version_unsupported`로 거절한다. 이 GCS가 모르는 판이라는 뜻이고, 화면은 GCS를 올리라고 안내한다.
- `digest`는 `digest`를 뺀 객체의 내용 해시다. 정규 JSON(키 정렬, 공백 없음, `ensure_ascii=False`, 실수는 Python `repr`)의 sha256이고 소문자 16진수다. `simi_wire::ContentHash`와 같다. Python에서는 `hashlib.sha256(json.dumps(obj, sort_keys=True, separators=(",", ":"), ensure_ascii=False, allow_nan=False).encode()).hexdigest()`다.
- 해시는 파싱한 값 위에서 계산한다. 그래서 들여쓰기, 키 순서, 공백이 달라도 해시는 같다. `CatalogSnapshot::to_bytes`는 정규 JSON 그대로 쓰므로 같은 스냅샷은 언제나 같은 바이트다.

## 숫자

- 정수는 정수로, 실수는 실수로 남는다. 파일에 `1`로 적힌 값은 `1`로, `1.0`으로 적힌 값은 `1.0`으로 해시에 들어간다. 그래서 `1`과 `1.0`은 해시가 다르다. Python의 `int`와 `float`도 이렇게 나뉜다.
- Studio는 값을 쓸 때 정수와 실수를 바꾸면 안 된다. 바꾸면 내용이 같아도 새 리비전이 생긴다.
- 실수는 Python `repr`로 쓴다. `0.00001`은 `1e-05`다. 64비트를 넘는 정수와 정수 `-0`은 거절한다.
- 부품 하나의 정규 바이트와 해시를 `tests/snapshot.rs`의 `an_entry_has_fixed_canonical_bytes`가 고정한다. Studio는 같은 부품으로 자기 쓰기 코드를 시험한다.

## 부품 (`PartEntry`)

```json
{
  "id": "sony__ilx-lr1-sel35f28z",
  "kind": "camera",
  "vendor": "Sony",
  "model_name": "ILX-LR1 + Sonnar T* FE 35mm F2.8 ZA",
  "source_urls": ["https://..."],
  "note": null,
  "items": { "sensor_width_m": { "value": 0.0357, "basis": "datasheet" } },
  "photo_sha256": "<64 hex>"
}
```

- `id`는 `PartId`다. `a-z`, `0-9`, `-`, `_`로 1~100자이고 첫 글자는 영문 소문자나 숫자다. 한 파일에 한 번만 나온다.
- `kind`는 `PartKind`의 snake case 이름이다. GCS가 모르는 종류가 있으면 파일 전체를 거절한다.
- `vendor`와 `model_name`은 비지 않은 100자 이하다. `source_urls`는 공백 없는 `http(s)://` 주소 하나 이상이다. `note`는 300자 이하이거나 `null`이다. `note`와 `photo_sha256`은 빼도 `null`과 같다.
- `items`는 항목 이름별 `{ value, basis, evidence? }`다. 카메라는 `CameraSpec`의 항목을, 짐벌은 짐벌 항목을 모두 가져야 한다. 그 밖의 이름은 적힌 대로 둔다.
- `photo_sha256`은 같은 파일 `photos`의 사진 하나를 가리킨다. 부품 하나에 사진은 하나다.
- 한 부품은 지금 내용 하나만 싣는다. Studio의 이전 판은 싣지 않는다. 설계 파일이 부품 값의 사본을 갖고 다니므로 GCS가 Studio의 판 번호를 따라 할 까닭이 없다.

## 사진

- `sha256`은 base64를 푼 바이트의 sha256이다.
- base64는 RFC 4648 표준 글자에 패딩이 있고 줄바꿈이 없다. 다시 인코딩했을 때 같은 글자가 아니면 거절한다. 다른 글자, 공백, 빠지거나 남는 패딩, 마지막 바이트 뒤에 0이 아닌 비트가 그렇다.
- 종류는 이름이 아니라 내용으로 정한다. webp, png, jpeg만 받는다.
- 같은 사진은 한 번만 싣고, 어느 부품도 가리키지 않는 사진은 싣지 않는다. 여러 부품이 사진 하나를 함께 가리킬 수 있다.

## 모르는 필드

- 모든 객체에서 모르는 필드를 거절한다. 최상위, 부품, 사진 모두 그렇다. `items`만 열려 있다.
- G5-01의 엄격한 필드 검사를 풀지 않은 까닭이다. 읽는 쪽이 모르는 필드를 버리면 그 필드의 뜻이 조용히 사라진다. 예를 들어 Studio가 `archived`를 더했는데 GCS가 버리면 보관한 부품이 고를 수 있는 부품으로 보인다.
- 새 값은 두 길로 늘린다. 종류별 값은 `items`에 이름을 더하고, 형식의 뜻이 바뀌는 필드는 `version`을 올린다. 판을 올린 파일은 GCS를 먼저 올려야 들어간다.

## 검사 순서

`CatalogSnapshot::read`가 이 순서로 보고, 하나라도 어긋나면 아무것도 들이지 않는다.

1. 크기. 64 MiB를 넘으면 읽지 않는다.
2. 엄격한 JSON(`strict_text`). 한 객체 안 같은 키 두 번, 64비트를 넘는 정수, 정수 `-0`, BOM, 뒤에 붙은 글자, 깊이 128 이상의 중첩, 200만 개를 넘는 값을 거절한다. 중첩은 127단까지 받는다.
3. `format`과 `version`.
4. `digest`. 해시가 맞기 전에는 내용을 믿지 않는다.
5. 모양. 필드 이름과 타입, `PartId`, `PartKind`.
6. 사진. 크기, base64, sha256, 종류, 중복.
7. 부품. 중복, 이름·주소·메모, 종류별 사양, 사진 참조. 마지막으로 쓰이지 않은 사진.

## GCS 들여오기

- `POST /api/catalog/v1/snapshots`. 요청 본문이 파일 그대로다. 관리자만 부른다.
- 들여오기는 한 번에 하나만 돈다. 파일, 파싱한 값, 사진을 한꺼번에 메모리에 들기 때문이다. 다른 들여오기가 도는 동안 온 요청은 본문을 읽지 않고 409 `snapshot_import_busy`로 거절한다.
- 본문은 받는 동안 센다. Content-Length가 없어도 64 MiB를 넘는 순간 읽기를 멈추고 413으로 거절한다.
- 검사를 통과한 파일만 저장소에 닿는다. 부품 전부를 한 트랜잭션으로 쓰고, 그 트랜잭션 안에서 감사 기록 하나를 남긴다. 그래서 감사 기록은 들여오기가 커밋했을 때만 있다. 감사 기록을 쓰지 못하면 부품도 남지 않는다. 감사 기록은 누가, 파일 digest, 파일 크기, 부품·사진 수, 더한·고친·그대로인 수를 담는다.
- 거절한 들여오기는 감사 기록을 남기지 않는다. 저장소를 바꾸지 않았고, 남기면 관리자 한 명이 거절당할 파일을 되풀이해 보내 감사 표를 채울 수 있다. 대신 서버 로그에 경고 한 줄을 남긴다. 413, 409(`part_kind_changed`, `snapshot_import_busy`), 422 모두 그렇다.
- 로그 줄에는 요청한 사람, 오류 코드, 오류 envelope의 `params`만 적는다. `params`는 문제 코드, 부품 id, 사진 sha256, 숫자뿐이고 200자에서 자른다. 파일의 글자는 로그에 닿지 않는다.
- 부품마다 최신 리비전과 내용(사진 포함)을 비교한다. 처음 보는 `id`는 리비전 1이다. 최신 리비전과 같으면 아무것도 쓰지 않는다. 다르면 다음 리비전이다. 이전 리비전은 바꾸지도 지우지도 않으므로 장착 기록의 `PartRef { id, revision }`은 처음 가리킨 값과 사진을 그대로 가리킨다.
- 이미 있는 부품의 `kind`를 바꾸는 파일은 409 `part_kind_changed`로 전체를 거절한다.
- 리비전마다 출처를 적는다. 바이너리에 실려 온 것(`shipped`)과 관리자가 들여온 것(`imported`)이다.
- 관리자가 들여온 것이 바이너리에 실려 온 것보다 앞선다. 바이너리에 실린 카탈로그는 기동 때마다 다시 넣는데, 두 규칙을 따른다.
  1. 어느 리비전이든 같은 내용이 있으면 쓰지 않는다. 그래서 재시작이 실려 온 값을 들여온 리비전 위에 되돌려 놓지 않는다.
  2. 새 내용이라도 부품의 최신 리비전이 들여온 것이면 쓰지 않는다. 새 바이너리가 관리자가 고친 값을 덮지 않는다. 대신 서버 로그에 `shipped update available for <id>`를 info로 남기고, 부품 목록과 부품 읽기의 `shipped_update_available`이 참이 된다.
- `shipped_update_available`은 이 바이너리가 실은 내용이 그 부품의 어느 리비전에도 없다는 뜻이다. 관리자가 그 내용을 들여오거나, 바이너리가 이미 있는 내용으로 돌아가면 거짓이 된다.
- 들여온 내용이 최신 리비전과 같으면 아무것도 쓰지 않으므로 출처도 바뀌지 않는다. 바이너리 내용과 같은 파일을 들여와도 그 부품은 계속 바이너리를 따른다.
- `GET /parts/{id}/photo?revision=<n>`은 그 리비전의 사진을 보낸다. `revision`이 없으면 최신 리비전이다. 그래서 `PartRef`는 만들 때의 값뿐 아니라 사진도 그대로 가리킨다.
- 응답은 `SnapshotImport { digest, added, revised, unchanged }`다. `added`와 `revised`는 새로 생긴 `PartRef` 목록이다.
- 오류는 413 `snapshot_too_large { max_bytes }`, 422 `snapshot_version_unsupported { version, supported }`, 422 `snapshot_invalid { problem, part?, field?, photo? }`, 409 `part_kind_changed { part }`, 409 `snapshot_import_busy`다. `problem`은 `SnapshotError::code`의 이름이다. 값이 200만 개를 넘으면 `too_many_values`다.
