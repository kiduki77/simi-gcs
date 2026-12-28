# 오류 의미 표

옛 서버가 구분하던 오류 상황을 표로 뽑아 둔다. 새 API는 오류 코드 이름을 바꿔도 되지만, 이 표의 상황을 하나도 빠뜨리면 안 된다. 각 영역 오류 enum은 `situations()`로 자기가 덮는 `situation_id`를 내고, `simi-gcs error-situations`가 바이너리에 등록된 enum의 주장을 모두 찍는다. Studio 기능, `폐기` 기능, 명세가 없앤 연산의 상황은 처분 목록(`apps/simi-gcs/tests/error_semantics/dispositions.rs`)에 명세 기능 ID와 함께 적는다. `apps/simi-gcs/tests/error_semantics.rs::error_semantics_covered`는 표의 모든 줄이 주장되거나 처분되었는지, 처분이 인용한 명세 줄이 맞는지 본다.

## 파일

| 파일 | 내용 |
| --- | --- |
| `extract.py` | 옛 코드를 `ast`로 읽어 표를 만든다. 옛 코드를 import하지 않는다. |
| `names.tsv` | `signature`에서 `situation_id`로 가는 사람이 고칠 수 있는 이름표. |
| `table.tsv` | `situation_id`, `old_code`, `old_status`, `area`, `source`. 추출 결과다. 손으로 고치지 않는다. |
| `test_table.py` | `test_table_is_current`. 옛 저장소가 있어야 돈다. |
| `test_extract.py` | 추출기 동작과 체크인된 두 표의 모양 시험. `test_every_code_passed_on_to_http_comes_from_a_recognized_source`만 옛 저장소가 있어야 돈다. |

## 무엇을 뽑는가

| 종류(`kind`) | 옛 코드 | 상태 |
| --- | --- | --- |
| `status_map` | `COMMAND_ERR_STATUS`, `SIM_ERR_STATUS`, `MISSION_ERR_STATUS`, 라우터마다 있는 `_STATUS` 표의 항목 | 표에 적힌 값 |
| `api_error` | `api_error(상태, "코드")` 호출 | 호출에 적힌 값 |
| `http_exception` | `HTTPException(status_code=…, detail=…)` | 호출에 적힌 값 |
| `json_response` | `JSONResponse(error_body("코드"), status_code=…)` | 호출에 적힌 값 |
| `domain_error` | 코드를 가진 거절. `extract.py`의 `CODED_TYPES`(`Error`와 그 하위 클래스, `ResumeBlocked`, `TransferRefusal`, `GroupRefused` 등)를 만드는 호출과, `REFUSING_FUNCTIONS`(`path_blocker`, `judgment_inputs` 등)가 돌려주거나 `ValueError`로 던지는 코드 | 거절이 상태를 가지면 그 값, 아니면 `dyn` |
| `forwarded` | 매개변수로 받은 코드를 위 종류에 그대로 넘기는 도우미(`_error(409, "restore_busy")` 같은)의 호출 | 도우미가 상태도 받으면 그 값, 아니면 `dyn` |

- 한 줄은 코드에서 한 자리다. 같은 `(코드, 상태)`가 여러 자리에 있으면 줄도 여러 개다.
- `old_status`가 `dyn`이면 상태를 코드가 실행 중에 고른다(`COMMAND_ERR_STATUS.get(코드, 502)` 같은 조회). 같은 코드의 확정 상태는 `status_map` 줄에 있다.
- 코드 자리에는 문자열, 상수, `a if c else b`의 두 갈래, `x.code or "b"`의 기본값, 코드 표 조회(`_PUSH_ERRORS.get(code, CONFIG_REJECTED)`), 같은 함수 안에서 지역 이름에 넣은 값을 읽는다.
- 코드나 상태가 변수라서 읽지 못하는 호출(`api_error(503, result.error.code)`처럼 도메인 거절의 코드를 그대로 넘기는 곳)은 표에 넣지 않는다. `--report`가 목록을 보여 준다.
- 그런 호출로 HTTP에 나가는 코드는 `domain_error` 줄이 덮는다. 영역 코드가 만들어지는 자리마다 한 줄이다. 어느 라우터가 넘기는지는 따라가지 않으므로 상태는 대개 `dyn`이다. 같은 영역의 다른 자리가 상태와 함께 이름 붙인 코드는 거기서 덮이므로 `dyn` 줄을 만들지 않는다. 다른 영역의 자리는 덮지 않는다. 안에서만 쓰이고 HTTP에 나가지 않는 코드가 섞여 있을 수 있다. 영역 enum이 그런 상황을 덮을 때는 그 상황을 내는 변형이 없어도 된다.
- 시험용 가짜 모듈(`fake_*.py`)은 읽지 않는다. HTTP에 답하지 않기 때문이다.
- `area`는 새 도메인이다. 옛 파일 경로에서 `extract.py`의 `AREA_BY_PREFIX`(가장 긴 접두어가 이긴다)와 `AREA_BY_MAP`(`errors.py`처럼 한 파일에 여러 도메인의 표가 있을 때)로 정한다. 새 경로가 매핑에 없으면 추출이 실패한다.

## 이름은 어떻게 안정되는가

- `signature`는 `kind|파일|함수 또는 표 이름|코드|상태|n`이다. 줄 번호를 넣지 않는다. `n`은 같은 앞부분이 한 함수에 여러 번 나올 때의 순번이다.
- `names.tsv`에 없는 새 상황이 있으면 추출이 실패한다. 이름을 자동으로 지어 주지 않는다.
- `--update-names`가 `파일_함수_코드` 모양의 제안을 `names.tsv`에 덧붙인다. 제안은 첫 이름일 뿐이다. 사람이 읽고 `situation_id` 칸을 고쳐도 된다. 새 enum이 가리키는 것은 이 이름이므로, 한번 쓰이기 시작한 이름은 바꾸지 않는다.
- 옛 코드에서 사라진 상황의 이름은 `--update-names`가 지운다.

## 다시 만드는 법

```
# 옛 저장소 위치. 기본값은 C:\workspace\01_company\gcs\old\dx-sky_gcs
export OLD_GCS=/path/to/dx-sky_gcs

python parity/error_semantics/extract.py --update-names   # 새 상황이 생겼을 때만
python parity/error_semantics/extract.py --write          # table.tsv를 다시 쓴다
python parity/error_semantics/extract.py                  # 차이가 없으면 종료 코드 0
python parity/error_semantics/extract.py --report         # 영역별 개수, 많이 나오는 코드 10개, 읽지 못한 자리
```

옛 저장소는 읽기 전용이다. 이 도구는 거기에 아무것도 쓰지 않는다.

## 시험

```
python -m pytest parity/error_semantics                          # 로컬. 옛 저장소 필요
python -m pytest parity -m "not needs_old_repo"                  # CI와 같다
```

- `test_table_is_current`와 `test_every_code_passed_on_to_http_comes_from_a_recognized_source`는 `needs_old_repo` 표식이 붙어 있다. CI에는 옛 저장소가 없어서 `-m "not needs_old_repo"`로 뺀다.
- 건너뛰기(skip)는 쓰지 않는다. 옛 저장소가 없으면 두 시험은 "옛 저장소가 없다"는 메시지로 실패한다.
- 표가 옛 코드와 다르면 실패 메시지에 `-`(표에만 있음), `+`(추출에만 있음) 줄이 나온다. `--write`로 고친 뒤 diff를 읽고 커밋한다.
- `test_every_code_passed_on_to_http_comes_from_a_recognized_source`는 코드를 변수로 넘기는 자리마다 그 코드가 어디서 왔는지 따라간다. 출처가 추출기가 모르는 거절 종류면 실패한다. 새 거절 종류는 `CODED_TYPES`나 `REFUSING_FUNCTIONS`에 넣는다. 시험이 따라가지 못하는 자리는 옛 코드를 읽고 `TRACED_BY_HAND`에 출처를 적는다.
