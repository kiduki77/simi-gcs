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
