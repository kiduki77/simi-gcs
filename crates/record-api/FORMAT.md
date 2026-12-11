# 모델 검증 기록 형식 (`.simivalidation`, 판 1)

Studio가 모델 하나의 시뮬레이션 검증 결과에 서명해 내보내고 GCS가 들여오는 파일이다. 정의와 검사 함수는 `record-api`의 `model_validation` 모듈이다. Studio는 `sign`으로 쓰고 GCS는 `verify`로 읽는다. 시험 파일은 `tests/fixtures/model-validation-v1.json`이고, 그 파일이 풀리는 내용은 `tests/fixtures/model-validation-v1.expected.json`이다.

## 그릇

- 파일 하나가 JSON 객체 하나다. UTF-8이다. MIME 형식은 `application/json`이다.
- GCS는 파일이 4 MiB(`MAX_FILE_BYTES`)를 넘으면 파싱하기 전에 거절한다.
- 바깥 객체와 `signer` 객체는 모르는 키를 받지 않는다.

```json
{
  "format": "simi-model-validation",
  "version": 1,
  "payload": "<내용 JSON 바이트의 base64url, 패딩 없음>",
  "signer": { "certificate": "<Studio 인증서 DER의 base64url, 패딩 없음>" },
  "signature": "<64바이트 서명의 base64url, 패딩 없음>"
}
```

- `format`은 언제나 `simi-model-validation`이다. 대소문자까지 같아야 한다. 다른 값이면 이 형식이 아니다.
- `version`은 정수 1이다. 다른 판은 `validation_record_unsupported_version`으로 거절한다.
- base64는 URL용 알파벳이고 패딩이 없다. 패딩이 있거나 표준 알파벳(`+`, `/`)이면 거절한다.
- `signer.certificate`는 Studio가 GCS와 짝지을 때 쓴 인증서다. 풀어서 16 KiB(`MAX_CERTIFICATE_BYTES`)까지다.

## 서명

- 알고리즘은 Ed25519 하나다. 파일은 알고리즘을 적지 않는다.
- 서명하는 바이트는 `simi-model-validation-v1\0`(`DOMAIN`, 끝에 NUL 한 바이트) 뒤에 풀어낸 `payload` 바이트를 이은 것이다. 앞머리가 있어서 다른 Studio 산출물에 한 서명은 여기서 통하지 않는다.
- 검증 키는 `signer.certificate`의 공개 키다. 키가 Ed25519가 아닌 인증서는 서명이 맞지 않는다고 본다.
- 서명은 `payload` 바이트를 덮고 바깥 JSON은 덮지 않는다. 그래서 파일을 다시 들여쓰거나 줄 끝을 CRLF로 바꿔도 검증은 통한다.
- 서명자는 인증서 DER의 sha256(소문자 16진수)으로 부른다. G5-19 짝짓기가 저장하는 지문과 같다. 이 지문을 믿을지는 GCS가 정한다. 살아 있는 짝짓기가 이 지문을 고정하고 있을 때만 믿는다.
- 같은 기록은 `sha256(DOMAIN ‖ payload)`로 알아본다. 들여쓰기가 다른 사본도, 같은 내용에 다시 한 서명도 같은 기록이다.

## 내용 (`payload`)

```json
{
  "version": 1,
  "model": { "sha256": "<64 소문자 hex>", "size": 12884017 },
  "studio": { "instance_id": "studio-7f3c2a9e", "name": "Hangar 2 Studio", "software_version": "0.7.2" },
  "produced_at_ms": 1765411200000,
  "fidelity": [ { "axis": "sensor", "level": "rendered" } ],
  "records": [
    {
      "id": "run-0001/0",
      "metric": "precision",
      "value": 0.912,
      "unit": null,
      "criteria": { "id": "det-precision-min", "version": 2 },
      "status": "pass",
      "conditions": [ { "name": "weather", "value": "clear" } ],
      "limitations": []
    }
  ]
}
```

- 모든 객체가 모르는 키를 받지 않는다. 모든 키가 있어야 한다. 값이 없으면 `null`을 적는다.
- `version`은 바깥 `version`과 같아야 한다.
- `model.sha256`과 `model.size`는 검증한 모델 파일의 sha256과 바이트 수다. GCS는 들여올 모델과 둘 다 같을 때만 받는다.
- `studio.name`은 Studio가 스스로 붙인 이름이다. 화면은 이 이름을 따로 보이고, 서명자는 짝짓기 이름으로 보인다.
- `produced_at_ms`는 Studio 시계의 Unix 밀리초다. 보이기만 하고 아무것도 정하지 않는다.
- `value`는 64비트 실수다.
- `status`는 `pass`, `fail`, `no_reference_data`, `inconclusive` 가운데 하나다.

## 상한

글자 수는 바이트가 아니라 문자로 센다.

- `records`는 1개부터 10 000개(`MAX_RECORDS`)까지다.
- `fidelity`, 기록 하나의 `conditions`, 기록 하나의 `limitations`는 각각 32개까지다.
- id, 이름, 축, 수준, 조건의 이름과 값은 1자부터 128자까지다.
- `unit`은 32자까지이고 빈 문자열도 된다.
- `limitations`의 항목 하나는 1자부터 1000자까지다.

## 판정

- 모든 기록이 `pass`면 파일은 `pass`다.
- `fail`이 하나라도 있으면 `fail`이다.
- 나머지는 `inconclusive`다.

## 검사 순서

`verify`는 크기, 바깥 JSON, `format`, `version`, base64, 인증서 크기, 인증서, 서명, 내용과 상한 순서로 본다. 서명을 내용보다 먼저 보므로, 서명이 맞지 않는 파일은 내용이 틀려도 서명 오류로 거절된다.

| 오류 | 뜻 |
|---|---|
| `TooLarge` | 파일이 4 MiB를 넘는다 |
| `Invalid { reason }` | 모양이 틀렸다. `reason`은 `not_json`, `unknown_field`, `missing_field`, `bad_base64`, `bad_signature_length`, `certificate_too_large`, `empty_records`, `too_many_records`, `bad_model_sha256`, `text_too_long`, `version_mismatch` 가운데 하나다 |
| `NotThisFormat` | `format`이 다른 단어다 |
| `UnsupportedVersion { version }` | `version`이 1이 아니다 |
| `InvalidCertificate` | 인증서가 DER로 읽히지 않는다 |
| `SignatureInvalid` | 서명이 인증서 키로 맞지 않는다 |

# 소티 보관 묶음 형식 (`.simisortie`, 판 1)

GCS가 보관한 소티를 묶어 서명해 내보내는 파일이다. 다른 GCS가 들여오고 Simi Studio가 읽는다. 정의와 함수는 `record-api`의 `archive` 모듈이다. GCS는 `write`로 쓰고 `open`과 `VerifiedArchive::extract`로 읽는다. 시험 파일은 `tests/fixtures/minimal.simisortie`이고, 그 파일이 풀리는 내용은 `tests/fixtures/minimal.expected.json`이다. 이 파일은 `write`가 시험의 입력으로 만든 것이다. 판을 올리는 단위는 이 파일을 `minimal-v1.simisortie`로 남긴다.

## 그릇

- ZIP 파일 하나다. ZIP64를 쓸 수 있다. 이름은 UTF-8이고 구분자는 `/`다.
- 항목은 이름 순서로 놓인다. `manifest.json`, `signature.json`, 그 뒤에 소티 항목이 온다.
- 모든 항목의 시각은 1980-01-01 00:00:00이다. 같은 입력은 같은 바이트가 된다.
- JSON과 JSONL 항목은 Deflate로, 나머지는 Stored로 담는다.
- JSON 항목은 `serde_json`이 쓰는 짧은 꼴이고 끝에 줄바꿈이 없다. JSONL 줄은 `\n`으로 끝난다.
- 모든 JSON 객체는 모르는 키를 받지 않는다. 모든 키가 있어야 한다. 값이 없으면 `null`을 적는다.
- 상한은 항목 100 000개, 소티 200개, `manifest.json`과 `sortie.json` 각각 16 MiB, 항목 크기의 합 512 GiB다.

## `manifest.json`

```json
{
  "format": "simi-sortie-archive",
  "version": 1,
  "export_id": "<32 소문자 hex>",
  "created_at_ms": 1765200000000,
  "exporter": { "gcs_id": "gcs-…", "software_version": "…" },
  "media": { "photos": true, "video": false },
  "sorties": [ { "device_id": "dx-0123456789ABCDEF", "sortie_id": "3-20261208T101500Z", "generation": 2 } ],
  "entries": [ { "name": "sorties/…/sortie.json", "sha256": "<64 소문자 hex>", "bytes": 1023 } ]
}
```

- `entries`는 `manifest.json`과 `signature.json`을 뺀 모든 항목을 이름 순서로 한 번씩 적는다. `sha256`과 `bytes`는 풀어낸 바이트의 값이다.
- `device_id`는 기체 장치의 한 가지 표기다. 첫 `-`까지 소문자이고 그 뒤는 대문자다.
- `sortie_id`는 기체가 붙인 이름이다. 옛 꼴 `<sysid>-<yyyymmdd>T<hhmmss>Z`이거나 소문자 UUID다.
- 한 묶음에 같은 `(device_id, sortie_id)`는 한 번만 온다.

## `signature.json`

```json
{
  "format": "simi-sortie-archive-signature",
  "version": 1,
  "signer": { "certificate": "<GCS 인증서 DER의 base64url, 패딩 없음>" },
  "signature": "<64바이트 서명의 base64url, 패딩 없음>"
}
```

- 알고리즘은 Ed25519 하나다. 서명하는 바이트는 `simi-sortie-archive-v1\0`(`DOMAIN`) 뒤에 `manifest.json`의 바이트를 이은 것이다. GCS 키로는 `GcsIdentity::sign_record(RecordDomain::SortieArchiveV1, ..)`가 이 서명을 만든다.
- 서명자는 인증서 DER의 sha256(소문자 16진수)으로 부른다. 믿을지는 읽는 쪽이 정한다.
- 서명이 `manifest.json`을 덮고 매니페스트가 모든 항목의 sha256을 적으므로, 서명은 묶음의 모든 바이트를 덮는다.

## 소티 항목

소티 하나의 항목은 `sorties/<device_id>/<sortie_id>/g<generation>/` 아래에 있다.

- `sortie.json`은 소티의 사실과 파일 목록이다. 아래를 본다.
- `files/<path>`는 기체 파일 하나다. 기체가 적은 경로 그대로다.
- `gcs_events.jsonl`은 그 소티의 sysid가 무장부터 해제까지 GCS가 기록한 사건이다. 줄마다 `{at_wall, kind, origin, params}`다.
- `cameras.json`은 `{basis: "mounted_at_export", cameras: [{station, component, part_id, revision, spec}]}`다. 장착 이력이 아니라 내보낼 때 달린 카메라다. `spec`은 카탈로그 판의 JSON 그대로다.
- `flown_plan.json`은 `{firmware, uploaded_at_ms, source, items}`다. `items`는 올린 `MISSION_ITEM_INT`의 필드이고 실수는 f64다.

```json
{
  "device_id": "dx-0123456789ABCDEF", "sortie_id": "3-20261208T101500Z", "generation": 2,
  "origin": "real", "source_sysid": 3,
  "armed_at_ms": 1765188900000, "disarmed_at_ms": 1765189500000, "end_reason": "disarm",
  "holding_at_source": "all",
  "files": [ { "path": "events.jsonl", "role": "events", "sha256": "…", "bytes": 79 } ],
  "omitted": [ { "path": "video/0001.mp4", "role": "video", "sha256": "…", "bytes": 1024 } ],
  "context": { "gcs_events": {"status": "included"}, "cameras": {"status": "included"}, "flown_plan": {"status": "none"} }
}
```

- `files`는 `files/` 아래 담긴 파일이고 `omitted`는 내보낸 GCS가 알지만 담지 않은 파일이다. 둘 다 경로 순서다. 두 목록을 합쳐 Windows에서 같은 파일이 되는 경로가 둘 있으면 안 되고, 파일 아래에 파일이 있어도 안 된다.
- `role`이 `capture`인 파일은 사진이고 `video`는 영상이다. 내보낼 때 고르는 매체는 이 둘이다. 다른 역할의 파일은 언제나 담는다.
- `source_sysid`는 내보낸 GCS의 색인 sysid이고 모르면 `null`이다. 들여온 GCS의 색인 sysid도 이 값이다.
- 들여온 GCS의 `holding`은 `omitted`가 비고 `holding_at_source`가 `all`일 때만 `all`이다.
- `context`의 상태는 `included`(항목이 있다), `none`(넣을 것이 없다), `unavailable`(내보낸 GCS가 알 수 없었다) 가운데 하나다. `included`인 것만 항목이 있다.
- 들여온 소티를 다시 내보내면 `files`와 `omitted`는 지금 색인과 고른 매체로 새로 짠다. 출처 필드(`origin`, `source_sysid`, 무장과 해제 시각, `end_reason`, `holding_at_source`)와 세 맥락 파일은 처음 들여온 그대로다.

## 검사 순서

`open`은 ZIP 디렉터리, 상한, 서명, `format`과 `version`, 항목 이름과 종류, 각 `sortie.json` 순서로 본다. `sortie.json`은 해시를 맞춘 뒤에 파싱한다. 다른 항목의 바이트는 `extract`가 풀면서 해시를 맞춘다. `extract`는 서명된 크기에서 한 바이트를 더 읽으면 멈춘다.

- 묶음 안의 이름은 경로로 쓰지 않는다. 각 항목 이름은 매니페스트의 소티와 `sortie.json`의 경로로 계산한 이름과 같아야 한다.
- 디렉터리, 심볼릭 링크, 암호화된 항목, Stored와 Deflate가 아닌 압축은 거절한다.
- 압축률 상한은 없다. 서명된 크기와 들여오는 쪽의 디스크 검사가 풀린 크기를 막는다. 그래서 쓰는 쪽은 언제나 자기가 쓴 파일을 읽는다.

| 오류 | 뜻 |
|---|---|
| `Invalid { reason }` | 모양이 틀렸다. `reason`은 `size_mismatch`, `too_large`, `not_zip`, `manifest`, `signature`, `entry_name`, `entry_kind`, `duplicate_entry`, `unlisted_entry`, `missing_entry`, `sortie_key`, `sortie_json`, `file_path`, `listing` 가운데 하나다 |
| `NotThisFormat` | `format`이 다른 단어다 |
| `UnsupportedVersion { version, max }` | 이 판이 읽지 않는 `version`이다 |
| `SignatureInvalid` | 서명이 인증서 키로 맞지 않는다 |
| `EntryCorrupt { name }` | 항목의 바이트가 서명된 sha256과 다르다 |
| `Output { kind }` | `extract`가 출력에 쓰지 못했다 |

뒤의 판을 읽는 쪽은 판 1도 계속 읽는다.
