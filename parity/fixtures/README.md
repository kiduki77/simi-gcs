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
| `mavlink/mission_codec.json` | `backend.comms.mission_protocol.mavlink_mission_codec.ArduPilotMissionCodec`, `PX4MissionCodec`, `backend.missions.mission_serialization.fence_mission_item_serializer.fence_polygons_to_items` | 임무 코덱 170건, 펜스 항목 32건 | G2-10 |
| `mission/plan_expand.json` | 옛 화면 `plan_upload.ts`의 `buildOrderedMission`, `uploadBlockReason`, 옛 백엔드 `validate_ordered_mission`, `steps_to_mission_items` | 레인별 계획 펼침 244건 | G4-01 |
| `mission/plan_validate.json` | 옛 화면 `mission_command_validation.ts`의 `planCommandIssues`, `plan_segments.ts`의 `commandIndexOfNumber`, 옛 백엔드 `check_fence_safety` | 계획 검사 201건 | G4-01 |
| `mission/qgc_plan.json` | 옛 화면 `qgc_plan_export.ts`의 `exportQgcPlan` | 레인별 QGC `.plan` 내보내기 124건 | G4-02 |
| `survey/area.json` | `MissionService.plan`(면적 측량), `survey_photo_coverage.photo_coverage` | 면적 측량 400건 | G4-03 |
| `survey/split.json` | `MissionService.plan_shares`, `survey_photo_coverage.photo_coverage` | 분담 측량 100건 | G4-03 |
| `survey/separation.json` | 옛 화면 `plan_separation.ts`의 `buildLegPaths`, `MissionService.leg_separation` | 구간 이격 120건 | G4-03 |
| `survey/oblique_footprint.json` | `survey_profiles.altitude_for_gsd`, `oblique_camera_footprint.oblique_footprint` | 목표 GSD의 연직 고도와 사선 발자국 300건(짐벌 −80°~−20°) | G4-08 |
| `world_capture/profiles_*.json` | `survey_profiles.altitude_for_gsd`, `build_survey_plan_inputs` | 합성 현장 셋(평지, 북쪽으로 내려가는 경사지, 건물 하나), 현장마다 카메라 4종의 연직·사선(−45°) 고도, 측선 간격, 촬영 간격 | G4-33 |
| `survey/fleet_run.json` | `fleet_survey_planner.plan_fleet_survey`(옛 `POST /fleet-survey/runs`의 요청 조립 그대로, `workers=1`) | 기체 여러 대 자동 측량 47건(거절 23건 포함) | G4-04 |
| `corridor/corridor.json` | `MissionService.plan`(회랑 측량, `corridor_survey_planner.plan_corridor_survey`), `survey_photo_coverage.photo_coverage` | 회랑 측량 881건(적대적 퍼즈 561건 포함) | G4-25 |
| `accounts/scrypt.json` | `backend.accounts.password_hashing.hash_password`, `verify_password` | 비밀번호 해시 10건 | G2-03 |
| `telemetry/merge.json` | `backend.telemetry.decode`, `TelemetryStore`, `mavlink_only_part`, `collect_samples_to_events`, `derive_status` | 텔레메트리 디코드·병합·원천 우선·상태 47건 | G2-11 |
| `telemetry/readiness.json` | `backend.telemetry.vehicle_alerts.AlertEvaluator._on_telemetry`, `mavlink_telemetry_decoder._sensor_health_of`, `vehicle_setup_wizard.SAFETY_PARAMETER_RULES` | 경보 발생 583건, 센서 상태 164건, 페일세이프 파라미터 표 4건 | G2-19 |
| `terrain/elevations.json`와 `terrain/*.tif` | `backend.missions.terrain.terrain_dataset.sample_terrain_points_each_sync`, `flown_track_terrain._grid_shape` | 합성 GeoTIFF 3장(GLO-30 배치 COG, LZW 줄, int16 타일)에서 읽은 점 600건, 모든 표고점 3127건, 격자 모양 100건 | G4-05 |
| `fleet/fleet_readiness.json` | `backend.api.vehicle_readiness.ReadinessProbe.fleet_readiness`, `backend.fleet.vehicle_teams.VehicleTeamService.list_teams` | 플릿 준비 상태와 팀 구성원 83건 | G5-06 |
| `fleet/ai_status.json` | `backend.fleet.ai_fleet_status.fleet_ai_status_rules.derive_fleet_ai_status`, `GROUP_OF`, `ai_metric_samples.drop_pct_10m`, `drop_pct_from_points` | 기체 AI 상태 판정 373건(옛 규칙 표와 경계 73건 포함), 편대 요약 30건, 10분 드롭률 120건 | G5-28 |
| `assistant/speech_mel.json` | `backend.assistant.whisper_ct2_model.log_mel`, `token_text` | log-mel 5건(80·128 mel, 신호 구간 전부와 패딩 끝 프레임), 토큰 글 16건(특수 토큰, 잘린 UTF-8 포함) | G7-05 |
| `fleet/setup_wizard/preview.json` | `VehicleSetupWizardService.preview`, `VehicleSetupWizardService.baselines` | 설정 마법사 미리보기와 기준 설정 차이 19건 | G5-18 |
| `records/terrain_clearance.json` | `backend.missions.terrain.flown_track_terrain.profile_flown_track_sync`, `flown_track_bbox` | 난 항적의 지형 여유 단면과 상자 160건 | G6-05 |
| `records/inefficiency.json` | `backend.flight_records.sortie_efficiency_analysis.analyze_sortie_efficiency` | 비효율 구간 120건 | G6-05 |
| `records/judgment_geometry.json` | `local_metric_frame.LocalMetricFrame`, `camera_ground_projection.camera_axes`·`footprint_offsets`·`pixel_ray`, `principal_axis_grid.grid_along`·`PrincipalAxisGrid.mask`·`window_mask`, `judgment_extent.plan_lines`·`judgment_extent`, `merged_plan_lines.merge_plan_lines`, `sortie_capture_check_analysis._bound`·`_count`·`group_refusal` | 좌표 틀 40건, 카메라 투영 200건, 격자 120건, 계획 줄 160건, 판정 범위 160건, 묶음 거절 60건 | G6-09a |
| `records/judgment_ledger.json` | `sortie_capture_vocabulary`의 닫힌 낱말과 표, `capture_thresholds.RULES`·`scale_grade`, `capture_metric_judges`의 `observation_layer`·`overlap_layer`·`line_layer`·`photo_layer`·`flagged_layer`·`painted_layer`·`site_rule`, `ground_cell_judges.gsd_layer`, `capture_verdict_ledger.VerdictLedger`(`raise_layer`·`mark_ran`·`close`·`keep_worse`·`areas`) | 낱말과 임계값 표 각 1건, 셀 층 240건, 장부 146건(다른 격자에서 나쁜 쪽 남기기 포함) | G6-09b |
| `records/judgment_ground_photos.json` | `ground_surface`(`ground_heights`·`GroundHeights.sample`·`arm_reference`·`read_terrain`·`terrain_bbox`), `ground_photo_projection`(`place_on_ground`·`footprint_grounds`·`judge_on_ground`·`site_relief_ratio`), `photo_usability`(`judge_photos`·`read_photos`·`photo_limits`·`rule_photos`·`flag_photos`·`rtk_block`·`exclude_rtk_unfixed`·`shutter_chains`·`widened_nadir_footprint`), `capture_overlap`(`measure_overlap`·`line_measures`) | 지형 60건, 소티 장면 80건 | G6-09b2 |
| `records/judgment_assembly.json` | `backend.flight_records.sortie_capture_check_analysis.analyze_sortie_capture`(옛 골든 시나리오와 묶음 판정 시험의 블록), `capture_photo_pairing.pair_photos` | 옛 골든 시나리오 22건, 묶음 판정 4건, 사진 짝 60건 | G6-09b3 |
| `backup/sealed.json` | `backend.platform.storage.backup_bundle._derive`, `_EncryptingWriter`, `write_sealed_tar`(머리), `read_header`, `_DecryptingReader` | 봉인 파일 8건(평문 0바이트~8 MiB+1, scrypt n 2^10·2^17, 한글 암호) | G8-02 |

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

### `mission_codec.json`

- `fn`이 `encode`, `decode`인 사례는 `firmware`(`ardupilot`, `px4`)와 `verified`, 항목 목록 `input`, 결과 `result`다. 항목 칸은 MISSION_ITEM_INT와 같다(`seq`, `frame`, `command`, `current`, `autocontinue`, `params`, `x`, `y`, `z`, `mission_type`). `x`, `y`는 도×1e7 정수이고 실수는 float32로 반올림한 값이다.
- `result`는 `items`(옛 코덱 출력) 아니면 `error`(옛 오류 코드)다. Rust는 출력 항목의 비트가 같고 `seq`가 0부터 이어져야 한다.
- `verified: false`는 옛 `PX4MissionCodec(verified=False)`다. Rust는 지원 판 표에 없는 PX4 판(1.15)으로 코덱을 고르고 `codec_unverified`를 내야 한다. `verified: true`인 PX4는 표에 있는 판(1.18)이다.
- ArduPilot 인코딩 사례는 범위 안 DO_JUMP 34건과 범위 밖일 수 있는 DO_JUMP 15건이다. 목표의 10%는 `.5`를 붙여 반올림 규칙(짝수 쪽)을 고정한다.
- ArduPilot 디코딩 사례는 온전한 목록 21건과 깨뜨린 목록 29건이다. 깨는 방법은 seq 빈틈, 중복, 순서 바꿈, 1부터 시작, 홈 명령, 홈 좌표 기준, 범위 밖 DO_JUMP다.
- `fn: "fence"`는 펜스 다각형 목록(`inclusion`, 꼭짓점 `x`, `y`)을 옛 직렬화기에 넣은 결과다. 옛 코드가 `ValueError`로 거절하면 `fence_invalid_polygon`이다.

## mission 묶음

계획 펼침과 검사는 옛 화면(TypeScript)에 있었다. 덤프는 옛 화면 코드를 고치지 않고 Node 24로 그 자리에서 돌린다. `old_frontend.mjs`가 계획을 받아 옛 함수를 부르고, `old_frontend_hooks.mjs`가 `@/` 경로와 `.ts` 확장자를 풀고 `zustand`와 번역 모듈을 빈 모듈로 바꾼다. 옛 `node_modules`는 필요 없다. 옛 화면이 만든 단계는 다시 옛 백엔드의 검사, 직렬화기, 펜스 검사에 넣는다.

- 사례마다 옛 계획 `old_plan`과 새 v1 계획 `plan`이 함께 있다. `plan`은 덤프가 옛 계획을 옮긴 것이다. 옛 화면이 채우던 기본값(선회 반경 50 m, 머무름 0 s 등)을 그대로 적는다.
- 점프 목표는 옛 계획에서 표시 번호였고 새 계획에서는 단계 id다. 덤프는 옛 `commandIndexOfNumber`로 번호를 id로 바꾼다. 없는 번호는 없는 id(`missing-N`)가 된다.
- `old_frontend.mjs`는 단계마다 그 단계를 낸 명령 id(`origins`)를 돌려준다. Rust 시험은 이것으로 옛 단계 번호를 새 단계 위치로 옮긴다.
- 덤프 PC에 Node 24 이상이 있어야 한다. 타입 지우기로 `.ts`를 바로 읽는다.

### `plan_expand.json`

- 사례 하나는 계획 하나와 레인 하나다. `block`은 옛 `uploadBlockReason`의 키다. `rejected`는 옛 펼침이 거절한 키다. 둘 다 없으면 `steps`, `origins`, `survey`와 펌웨어별 `wire`가 있다.
- `wire.ardupilot`과 `wire.px4`는 옛 백엔드 검사와 직렬화기의 결과다. `items`(홈 없는 논리 항목), 아니면 `issues`(옛 검사 오류를 `code`, `step`, `command`로 푼 것), 아니면 `error`다. 항목 칸은 `frame`, `command`, `current`, `autocontinue`, `params`, `x`, `y`, `z`이고 NaN은 `null`이다.
- 절반은 두 펌웨어가 모두 지원하는 명령만 써서 두 펌웨어 모두 직렬화기까지 간다. 나머지는 펌웨어 지원 거절을 덮는다.
- Rust는 옛 업로드가 받은 계획을 받아야 하고 항목의 비트가 같아야 한다. 옛 업로드가 거절한 계획은 거절해야 하고, 옛 펌웨어 거절은 같은 단계의 `firmware_unsupported`여야 한다.

### `plan_validate.json`

- `issues`는 옛 `planCommandIssues`의 결과(`commandId`, `key`, `params`)다. `fences`는 사례에 쓴 펜스(허용 구역 `work-area`, 금지 구역 `no-fly-N`)다.
- `lanes`는 레인별로 옛 펼침이 거절한 키(`rejected`), 아니면 `origins`, `step_kinds`, `fence_issues`다. `fence_issues`는 옛 `check_fence_safety` 오류를 `code`, `step`, `fence`로 푼 것이다.
- Rust는 옛 키에 맞는 코드를 같은 단계에 내야 한다. 펜스는 모든 레인이 펼쳐진 사례에서만 비교한다.
- 새 검사가 더 보는 것이 있다. 측량 경로가 계획되지 않았거나 지금 영역과 맞지 않으면 `survey_not_planned`, 사진 간격이 0이면 `survey_photo_distance`다. 옛 화면은 이를 업로드 때만 막았다. 시험은 이 코드가 옛 계획에서도 그 상태인 측량에만 붙는지 본다.
- 덤프는 측량 고도를 범위 밖으로 바꾸지 않는다. 옛 화면은 측량 고도를 검사하지 않았고 새 검사는 1~500 m로 본다.

### `qgc_plan.json`

- 옛 화면이 QGroundControl `.plan`을 직접 만들었다. 덤프는 `qgc_plan_export.ts`를 `old_frontend.mjs`로 그 자리에서 돌린다. 계획은 `mission_plan.py`의 생성기로 만들고 seed는 7101이다.
- 사례 하나는 계획 하나와 레인 하나다. `plan`, `old_plan`, `fences`가 있고 옛 화면이 쓴 파일(`file`) 아니면 거절 키(`rejected`)가 있다. `file`은 옛 화면이 쓴 글을 QGC처럼 다시 읽은 JSON이다. NaN은 `null`이다.
- Rust는 기체가 받는 값을 쓴다. 위치는 기체의 1e-7도 격자 안에서, 파라미터와 고도는 32비트 실수로 같아야 한다. 나머지 칸은 그대로 같아야 한다.
- 옛 화면은 내보낼 때 계획 검사를 돌리지 않았다. 그래서 끝나지 않는 점프(자기 자신, 끝 뒤로)도 파일로 썼다. Simi는 검사를 통과한 계획만 내보낸다. 시험은 이런 사례를 따로 센다.
- 시험은 내보낸 파일을 다시 들여와 또 내보낸 항목이 처음과 같은지 본다. 측량 촬영 명령(206, 2500, 2501)이 든 파일은 계획 항목이 될 수 없어 `qgc_command_unsupported`로 거절되어야 한다.

## accounts 묶음

### `scrypt.json`

- 옛 `hash_password`가 만든 해시다. 사례 칸은 `algorithm`, `password`, `salt`, `hash`이고 `salt`와 `hash`는 16진 문자열이다. 이산값이라 허용오차가 없다.
- `algorithm`은 옛 `ALGORITHM_ID`(`scrypt$n=16384,r=8,p=1,dklen=32`)다. 옛 스키마가 행마다 이 값을 두었으므로 사례마다 싣는다.
- 옛 함수는 salt를 `secrets.token_hex`로 뽑는다. 덤프는 그 이름만 seed 2203의 난수로 바꾼다. 해시 계산은 옛 코드 그대로다.
- 옛 `backend.accounts` 패키지 `__init__`은 계정 서비스와 저장소를 import한다. 덤프는 `password_hashing.py` 파일 하나만 불러 표준 라이브러리 말고는 필요 없게 한다.
- 새 제품은 옛 해시를 옮기지 않는다(이관 없음). 이 묶음은 알고리즘과 파라미터를 고정하는 데만 쓴다.

## backup 묶음

### `sealed.json`

- 옛 백업 봉인(`.dxsbak`, `.dxsmodels`)이 만든 바이트다. 사례 칸은 `log_n`, `r`, `p`, `password`, `salt`, `nonce_prefix`, `created_at_us`, `created_at`, `plaintext`, `head`, `sealed_len`, `sealed_sha256`이다. 봉인 뒤 레코드가 64바이트 이하인 사례는 `sealed`에 바이트 전부를 싣는다. 이산값이라 허용오차가 없다.
- 옛 `write_sealed_tar`는 salt와 nonce 접두를 `secrets.token_bytes`로 뽑고 tar를 스스로 만든다. 덤프는 둘을 seed 2208의 난수로 뽑고, 사례의 평문을 옛 `_derive`와 `_EncryptingWriter`로 봉인한다. 머리는 `write_sealed_tar`의 머리 코드 그대로 만든다.
- 머리는 두 번 확인한다. 같은 난수를 받은 옛 `write_sealed_tar`가 같은 머리를 써야 하고, 옛 `read_header`가 그 머리를 읽어야 한다. 옛 `_DecryptingReader`는 봉인한 바이트를 평문으로 되돌려야 한다.
- 평문의 i번째 바이트는 `(i * 31 + seed) mod 251`이다. `plaintext`는 길이(`len`)와 `seed`다.
- 평문 길이는 0, 1, 4 MiB − 1, 4 MiB, 4 MiB + 1, 8 MiB + 1, 1000바이트다. 정확히 4 MiB는 마지막 레코드 하나가 된다. 옛 쓰기는 4 MiB를 넘게 모았을 때만 조각을 내보내기 때문이다.
- `created_at`은 옛 `utc_iso`의 글자다. 마이크로초가 0이면 소수부가 없다.
- 덤프는 `backup_bundle.py` 파일 하나만 불러 옛 `backend.platform.storage` 패키지의 데이터베이스 계층을 import하지 않는다. `cryptography`만 있으면 된다.

## telemetry 묶음

### `merge.json`

- 사례 하나는 짧은 단계 목록이다. 덤프는 옛 앱이 연결한 그대로 단계를 옛 코드에 넣는다. `expected`는 마지막 단계 뒤 옛 `TelemetryStore`가 가진 상태와 거기에 `derive_status`를 부른 값이다. 옛 저장소에 상태가 없던 기체는 `null`이다.
- `kind: "mavlink"` 단계는 pymavlink가 만든 MAVLink 2 바이트(`bytes`, 16진)다. 옛 디코더는 이 바이트를 다시 해석한 메시지를 받는다. Rust 시험은 같은 바이트를 `mavlink` crate로 읽어 기체 actor에 넣는다.
- `kind: "companion"` 단계는 동반 컴퓨터 표본이다. `v`는 드론이 보낸 값, `decoded`는 옛 `collect_samples_to_events`가 그 값으로 만든 필드다. 새 병합의 입력은 `decoded`다. `mode`만은 드론이 보낸 정규화 이름 그대로 두어 모드 이름 해석도 비교에 든다.
- `served`의 기체는 동반 스트림이 맡은 기체다. 옛 코드처럼 그 기체의 MAVLink 출력은 `mavlink_only_part`를 먼저 지난다.
- 단계 사이는 0.05 s다. 사례 하나가 3 s 안에 끝나므로 새 코드의 신선도 판정이 옛 결과를 바꾸지 않는다.
- 위치는 도 단위 `1e-9`, 길이·속도·전압은 `1e-6`, 모드·시동·상태·GPS 값은 그대로 같아야 한다.
- 옛 동작과 다른 점이 둘 있다. 덤프는 이 차이가 나지 않는 사례만 싣고, 새 동작은 `crates/ops-vehicle/tests/fleet.rs`가 고정한다.
  - 옛 코드는 동반 스트림이 맡은 기체의 MAVLink 값을 처음부터 끝까지 버린다. 새 기체 actor는 동반 표본을 받은 뒤부터 동반 컴퓨터를 앞세우고, 3 s 조용하면 MAVLink로 돌아간다. 그래서 `served` 사례는 동반 표본으로 시작한다.
  - 옛 `derive_status`는 신선도를 보지 않는다. 새 판정은 3 s 넘은 시동·모드·고도를 모름으로 보고, 10 s 동안 아무것도 듣지 못하면 `Offline`이다.
- 옛 `tests/telemetry/test_telemetry.py` 125건 가운데 이 묶음은 디코드, 부분 병합, 다기체, 상태 판정을 덮는다. 나머지는 그 값을 쓰는 PR이 덮는다. 짐벌은 G2-15, STATUSTEXT 조각과 메시지 로그는 G2-12, 센서 상태·프리암 사유와 신원 충돌 경보는 G2-19, 링크 품질(RADIO_STATUS)은 G2-09, 임무 진행은 G4-16이다. 시각 기준점(SYSTEM_TIME)은 아직 맡은 PR이 없다.

### `readiness.json`

- `kind: "alert"`는 기체 상태 하나를 옛 `AlertEvaluator`에 기본 임계로 넣은 결과다. 경보가 하나도 없는 상태에서 시작한다. `raised`는 그 결과 선 경보(`low_battery`, `gps_loss`)다. Rust 시험은 같은 값을 신선하게 관측한 기체로 `AlertBook`을 한 번 판정한다.
- 옛 경보에는 해제 여유가 없었다. 그래서 이 묶음은 경보가 서는 쪽만 고정한다. 저전압은 20% 미만에 서고 25% 이상에서 풀린다. GPS 상실은 3D 미만에 서고 3D가 5 s 이어지면 풀린다. 이 해제 쪽은 `crates/ops-vehicle/tests/alerts.rs`가 고정한다.
- `kind: "sensors"`는 SYS_STATUS의 present, enabled, health 비트마스크를 옛 `_sensor_health_of`에 넣은 결과다. 센서 8개마다 `ok`, `fail`, `absent`, `disabled` 중 하나다. 사례는 센서마다 세 비트의 8가지 조합과 seed 1912의 난수 마스크 100개다.
- `kind: "failsafe_rule"`은 옛 설정 마법사 표의 통신 두절·저전압 페일세이프 줄이다. Rust 시험은 파라미터 이름이 같은지, 끔(`disabled`, `no_action`, `warning_only`) 값만 실패로 판정하는지 본다.
- 준비 상태의 통과 기준(배터리 90%, 위성 12개, HDOP 1.2)은 옛 코드에 없고 옛 `docs/references/preflight_safety_checklist.md`의 값이다.

## fleet 묶음

### `fleet_readiness.json`

- 사례 하나는 등록한 sysid(`registered`), GCS가 듣는 기체와 그 상태(`heard`), 팀(`teams`)이다. 팀 구성원에는 등록하지 않은 sysid도 있다. 옛 DB에서 지운 기체의 행이 그랬다.
- 들리는 기체의 상태는 넷이다. `ready`는 링크와 하트비트가 살아 있고 에이전트가 답하고 설정이 `in_sync`다. `unknown`은 설정이 `pending`이라 판정할 수 없다. `failed`는 설정이 `drifted`다. `offline`은 링크가 끊기고 마지막 표본이 낡았다. 등록했지만 들리지 않는 기체는 텔레메트리 상태가 없다.
- 덤프는 이 사실을 가짜 컨테이너에 담아 옛 `fleet_readiness`를 부른다. `vehicles`는 그 결과다. sysid 순이고 기체마다 옛 상태와 실패한 검사 id(`failed`), 판정하지 못한 검사 id(`unknown`)가 있다. `team_members`는 옛 `list_teams`가 팀마다 낸 sysid다.
- Rust 시험은 각 기체의 새 준비 상태를 옛 답이 아니라 사례의 상태로 만든다. 옛 상태는 이렇게 옮겨 비교한다. `ready`는 준비됨, `disconnected`는 모름, `error`는 준비 안 됨, `degraded`는 실패한 검사가 있으면 준비 안 됨이고 없으면 모름이다.
- 팀 하나의 상태는 옛 코드에 없다. 새 규칙(구성원이 있고 모두 준비됨일 때만 준비됨)은 `crates/fleet-registry/src/readiness.rs`의 시험이 고정한다.
- 이 덤프는 `backend.fleet` 꾸러미를 import하므로 `sqlalchemy`, `httpx`와 그 의존이 필요하다.

## 새 묶음 더하기

1. 옛 백엔드에서 비교할 함수를 찾는다. 재구현하지 않고 그 함수를 부른다.
2. `parity/fixtures/dump/<영역>.py`를 만든다. `common.use_old_backend()`를 먼저 부르고 그 뒤에 `backend`를 import한다. 입력은 고정 seed의 `random.Random`으로 만든다.
3. `common.write_fixture(경로, 머리, 사례)`로 쓴다. 머리는 `source`, `commit`, `tolerance`, `generated_by` 네 칸이고 `source`는 `common.source_of(함수)`로 채운다.
4. `--out` 인자를 받게 하고 `tests/test_dump.py`의 `DUMPS`에 스크립트와 파일 이름을 더한다.
5. 이 README의 묶음 표와 묶음 절을 채운다.
6. 덤프를 돌려 만든 JSON을 커밋한다. 덤프에 쓴 옛 커밋은 파일 머리에 남는다.

## survey 묶음

- 면적 측량과 분담 측량은 옛 화면과 측량 창이 보낸 요청을 그대로 옛 `MissionService.plan`과 `plan_shares`에 넣는다. 요청 꼴은 셋이다. 간격을 손으로 준 요청(옛 계획 화면), 카메라와 고도를 준 요청, 카메라와 목표 GSD를 준 요청(`survey_profile`)이다.
- `input`은 같은 요청을 Simi `POST /missions/survey/area` 본문으로 쓴 것이다. 분담 사례는 여기에 `split`(`count`, `shape`)이 붙는다.
- `result.outcome`은 `planned` 또는 `rejected`다. 거절이면 옛 오류 코드(`code`)와 문구(`detail`)를 싣는다. 문구는 참고로만 싣는다.
- 촬영점은 옛 `photo_coverage`가 계획 경로 위에 사진을 놓는 자리다. 첫 waypoint에서 한 간격 뒤에 첫 장, 그다음 간격마다 한 장이고 선회 구간도 센다. 덤프는 사진 발자국을 경로보다 크게 주어 사진마다 생기는 발자국 사각형의 가운데를 읽는다.
- 장수(`photo_count`)는 전부 비교한다. 파일을 줄이려고 촬영점은 `photo_stride`마다 하나씩 120개 안쪽만 싣는다.
- 분담 조각의 꼭짓점 순서와 시작점은 GEOS가 정한다. 시험은 일직선 위 꼭짓점을 빼고 반시계, 가장 남쪽 꼭짓점부터로 맞춰 비교한다.
- 구간 이격 사례는 옛 화면 모양의 계획(레인 1~4개, 측량은 옛 계획기가 만든 waypoint)을 Node로 옛 `buildLegPaths`에 넣고, 나온 구간을 옛 `leg_separation`으로 잰다. `plan`은 같은 계획의 Simi `MissionPlan` v1이다.
- 허용오차는 좌표 1 mm(`1e-8`도), 거리 1 mm, 장수·판정·코드는 그대로다. 옛 `invalid_input`은 값, 구역, 격자 수를 모두 뜻했으므로 시험은 `value_out_of_range`, `survey_area_invalid`, `share_grid_invalid` 중 하나면 맞다고 본다.
- 옛 계획기는 UTM-K 사용 범위 밖 구역도 그대로 계획했다. Simi는 펜스와 같은 `simi_geo::ValidPolygon`으로 구역을 읽으므로 범위 밖을 `survey_area_invalid`로 거절한다. 이 차이는 fixture가 아니라 `crates/ops-mission/tests/survey.rs`가 시험한다.
- 자동 측량(`fleet_run.json`)은 옛 `plan_fleet_survey`를 옛 라우트의 `engine_request`처럼 조립한 요청으로 `workers=1`로 돌린다. 구역은 볼록, L자, U자이고 기체는 1~4대다. 경계 시간 분리, 탐색, 피함 구역, 사선 촬영, 지형, 3D 모델, 확장 사각형, 입력 거절 사례가 섞여 있다.
- `request`는 같은 요청의 Simi `POST /missions/survey/runs` 본문이다. 지형 사례는 합성 지형 창(`terrain`, 북쪽 줄부터)을 싣고, 옛 엔진과 Rust가 같은 높이를 읽는다.
- `expect`는 옛 라우트의 `plan_json`을 Simi 이름으로 쓴 것이다. 지형을 보지 않은 계획은 `terrain`이 `null`이다. Simi는 이것을 `not_checked`로 낸다.
- 허용오차는 좌표 `1e-8`도, 옛 코드가 반올림한 값은 그 반올림 한 단위, 개수와 판정과 코드는 그대로다.

## records 묶음

- `terrain_clearance.json`은 합성 항적(표본 0~300개, 좌표 빠짐, 고도 빠짐, 비행 중 3 m 아래로 내려간 표본)을 옛 `profile_flown_track_sync`와 `flown_track_bbox`에 넣는다.
- 지형 읽기는 덤프가 바꿔 끼운다. 사례는 좌표가 있는 표본마다 지면 높이(`ground_m`, 구멍이면 `null`)를 싣고, 옛 함수는 그 값을 읽는다. 이 묶음은 여유 계산, 떠 있는 구간, 덮이지 않은 구간, 상자를 고정한다. 래스터 읽기는 G4-05의 `terrain/elevations.json`이 고정한다.
- 출력 `profile`은 성공이면 단면이고 실패면 옛 오류 코드(`track_no_position`, `terrain_arm_elevation_unknown`)다. `profile_bbox`와 `grid_bbox`는 여백 없는 상자와 3D 격자용 상자다.
- `inefficiency.json`은 합성 비행(제자리 비행, 갔다 되돌아오기, 오르내림, 귀환)과 옛 모양 계획 단계(`steps`)를 옛 `analyze_sortie_efficiency`에 넣는다. 계획 없음, 문서 없음, 빈 단계, `do_jump`가 든 계획도 있다.
- 시각은 2026-12-08T00:00:00Z부터 센 밀리초다. 옛 코드가 항적 사이를 이어 시각을 만들므로 출력 시각은 소수가 있다.
- 허용오차는 거리 1e-6 m 또는 상대 1e-6, 시각 2 µs, 종류와 판정과 개수는 그대로다.
- `judgment_geometry.json`은 촬영 판정의 기하를 고정한다. 좌표 틀, 카메라 지면 투영, 주축 격자와 GDAL 화소 중심 래스터화, 계획 줄과 이웃 줄, 판정 범위(시도한 구간, 이음매, 안 난 줄), 사진 범위 경계의 셀 겹침 수, 여러 소티 묶음의 거절 이유다.
- 격자 사례는 옛 코드가 본 다각형 좌표를 그대로 싣는다. Rust는 같은 좌표로 주축 각도와 격자를 다시 내고, 셀은 옛 격자 위에서 비교한다. 칸은 행마다 `[행, 시작 열, 끝 열]`이고 겹침 수는 값을 덧붙인다.
- 판정 범위는 옛 `judgment_extent`를 그대로 돌리되 다각형 합집합과 차집합만 1e-9 m 정밀 격자에서 한다(`_snapped_overlay`). GEOS의 부동소수 겹침 연산은 거의 맞닿은 띠를 통째로 잃는다(160건 중 4건, 띠 넓이 합보다 수천 m² 작다). 그런 사례는 부동소수 결과 넓이를 `floating_overlay_area_m2`에 증거로 남긴다.
- 허용오차는 길이 1e-6 m, 넓이와 값 상대 1e-6, 각도 1e-12 rad이고 셀과 개수와 거절 이유는 그대로다.
- `--seed`로 다른 사례를 만들어 로컬에서 넓게 돌려 볼 수 있다. 커밋하는 fixture는 기본 seed다.
- `judgment_ground_photos.json`은 판정의 지면 위 사진을 고정한다. 지형 사례는 작은 합성 표고 격자(구멍 포함)로 nodata 채우기, 쌍선형 표본, arm 기준 표고, 지형 능력, 받을 지형 범위를 본다.
- 소티 장면은 합성 계획 줄(계획 묶음 1~2개) 위를 소티 1~3대가 난다. 셔터마다 자세, 짐벌, GNSS, 셔터 번호가 있고 고도 이탈, 기울기, 자세 모름, 지상 셔터, 줄 쏠림, 소티 쏠림이 섞인다. 옛 `_geometry` 순서대로 사진 판정, 지면 위 놓기, 줄 사진 읽기와 규정, RTK 막기와 빼기, 셀 투영, 겹침을 돌린다. 사진 지표 단계는 Simi에 입력이 없어 건너뛴다.
- 셀 정수 배열(관측 수, 겹침 상태와 값, 사진별 본 셀)은 SHA-256 지문과 합, 표본 셀로 싣는다. 셀 실수 배열(지면 높이, σ, GSD)은 표본 셀과 NaN 수, 합으로 싣는다. 시각은 Unix 마이크로초다.
- 옛 엔진은 셀 높이를 `float32` 배열로 두고 파이썬 실수와 섞은 계산도 `float32`로 했다. Rust도 그 계산을 `f32`로 해야 화각 가장자리 셀이 같다(`f64`로 하면 49건이 어긋난다). 파이썬 `math.hypot`과 `math.dist`는 정확히 반올림하므로 Rust도 플랫폼 `hypot` 대신 같은 값을 낸다.
- 허용오차는 값 상대 1e-6, 셀과 낱말과 개수는 그대로다.
- `judgment_assembly.json`은 판정 하나를 통째로 고정한다. 사례는 옛 골든 시나리오(`tests/flight_records/test_sortie_judgment_golden.py`) 22건과 옛 묶음 판정 시험의 블록 4건이다. 골든에서 빠른 3D 재구성을 읽는 `synthetic_reconstruction_unregistered`는 Simi에 그 입력이 없어 뺀다. `synthetic_pending_and_failed`의 계산 중·실패 줄은 판정이 아니라 서비스 답이라 G6-09c가 맡는다.
- 사진 지표를 읽는 골든 3건(`synthetic_onboard_metrics_blur`, `sitl_fleet_seam`, `sitl_fleet_seam_flat_ground`)은 사진 지표를 빼고 돌려 `_without_metrics`를 붙인다. 묶음 블록도 사진 지표 없이 돈다.
- 사례마다 입력, 재점검 계획기 포트가 옛 엔진에 준 답(경로 시간 `route`, 편대 계획 `fleet`), Simi 모양으로 고친 옛 답을 싣는다. 시험의 포트는 같은 순서로 같은 답을 돌려주고 받은 요청이 옛 엔진의 요청과 같은지 본다.
- 옛 답을 Simi 모양으로 고치는 규칙(`_simi_body`)이다. Simi가 아직 만들지 않는 입력이 정하는 칸(`video_issue_total`, `video_sample_interval_s`, `detection_frame_total`, `detection_event_total`, `video_issues`, `detections`, `map.detections`)과 `reinspection_key_prefix`는 뺀다. 점검 `photo_quality`·`reconstruction`·`video`·`detections`와 능력 `exposure_time`·`image_metrics`·`thumbnails`(묶음 구성원의 능력 포함)는 `state: "unavailable"`과 그 입력(`photo_metrics`, `quick_reconstruction`, `video_samples`, `detections`)으로 답한다. 번짐(`blur`)의 판정 불가 줄은 이유와 필요한 능력 대신 `state: "unavailable"`, `input: "blur"`로 답하고 `blocked_capabilities`는 남은 줄로 다시 낸다. 시각은 Unix 밀리초(`flight_started_at_ms`, `at_ms`, `started_at_ms`)다.
- 입력 시각은 Unix 마이크로초이고 래스터 높이는 행 우선 `[값, 개수]` 묶음이다. 재점검 비행의 원래 소티는 옛 임무 열쇠에서 읽어 `reinspects`로 싣는다.
- 허용오차는 값 상대 1e-6, 경위도 1.5e-7°다. 고리는 시작점과 방향과 한 직선 위 꼭짓점을 따지지 않는다. 다각형(`polygon`, `polygons`, `judged_area`)은 GEOS와 `i_overlay`가 같은 땅을 다른 고리와 조각으로 자르므로 영역으로 견준다. 두 영역의 대칭 차 넓이가 둘레 × 1.5e-7° 안이어야 한다. 키 집합, 정수, 낱말은 그대로다.
- 사진 짝 사례(`pairing_*`)는 무작위 셔터와 사진 파일을 옛 `pair_photos`에 넣는다. 기체 연결(없는 번호, 겹친 번호 포함), 셔터 가까운 촬영 시각, 다른 근거 없이 개수만 같은 경우가 섞인다. 짝, 못 이은 사진, 사진 없는 셔터, 근거가 그대로 같아야 한다.
