# Universal World Package 형식 (`.simiworld`, 판 1)

월드 엔진이 재구성 한 번의 산출물을 담아 내보내는 파일이다. 모든 시뮬레이터 출력기와 현장 GCS가 이 파일만 읽는다. 정의와 검사 함수는 `world-api`다. Studio는 같은 crate로 쓰고 GCS는 같은 crate로 읽는다. 시험 파일은 `tests/fixtures/minimal.simiworld`이고 두 저장소가 같은 파일을 쓴다.

## 그릇

- 압축하지 않은 tar(ustar) 하나다. 압축이 없으니 압축 폭탄이 없다.
- 첫 멤버는 언제나 `manifest.json`이고 8 MiB(`MAX_MANIFEST_BYTES`)까지다. 읽는 쪽은 처음부터 끝까지 한 번 흘려 읽는다.
- 나머지 멤버는 포함된 산출물의 바이트다. 이름은 `blobs/sha256/<소문자 16진수 64자>`다. 같은 바이트를 가진 산출물 여럿은 멤버 하나를 같이 쓴다.
- 디렉터리 멤버 `blobs/`와 `blobs/sha256/`는 있어도 된다. 그 밖의 멤버, 링크, 같은 이름 두 번, manifest에 없는 blob은 패키지 전체를 거절한다.
- 멤버 머리는 512바이트 ustar 머리다. 멤버 종류는 보통 파일과 디렉터리만 된다. GNU 긴 이름(`L`, `K`), pax 머리(`x`, `g`), sparse(`S`)는 머리만 보고 거절한다. 읽는 쪽이 통째로 메모리에 올리는 멤버는 manifest 하나뿐이다.
- 이름은 ustar 이름 칸 100바이트와 앞붙이 칸에 들어간다. `blobs/sha256/<64자>`는 77자라 확장이 필요 없다. 크기는 8진수로 적고 8 GiB부터는 base-256으로 적는다.
- `world_api::write`는 멤버 머리에 시각, 소유자, 쓰는 기계의 권한을 넣지 않는다. 같은 입력은 언제나 같은 바이트다.

## 검사

`world_api::verify`가 한 번에 다 본다. 하나라도 틀리면 패키지 전체가 거절된다.

- `format`은 `simi-world`, `version`은 정수 1이다. 다른 판은 `version_unsupported`다.
- 산출물 `id`는 패키지 안에서 한 번만 나온다. `depends_on`과 `tiles`는 같은 패키지의 `id`만 가리킨다.
- 포함된 산출물(`storage.type = "embedded"`)의 `path`는 언제나 `blobs/sha256/<sha256>`이다. 그래서 경로 탈출이 없다.
- 포함된 산출물은 모두 archive에 있어야 하고, 멤버 크기가 `size`와 같고, 바이트의 sha256이 `sha256`과 같아야 한다.
- 외부 산출물(`storage.type = "external"`)은 해시와 크기만 실린다. 바이트는 없다.
- 라이선스 칸은 정보다. 어떤 값도 거절 사유가 아니다.

## 패키지 id

- `WorldPackageId`는 manifest의 정규 JSON(키 정렬, 공백 없음, `ensure_ascii=False`, 실수는 Python `repr`)의 sha256이다. `simi_wire::ContentHash`와 같다.
- 해시는 받은 글자를 엄격하게 파싱한 값 위에서 계산한다. 들여쓰기와 키 순서는 해시를 바꾸지 않는다. 읽는 쪽이 모르는 종류의 산출물도 해시에 들어간다.
- Python으로는 `hashlib.sha256(json.dumps(m, sort_keys=True, separators=(",", ":"), ensure_ascii=False, allow_nan=False).encode()).hexdigest()`다.
- 시험 파일의 id는 `64a210cbc339e266ba46b88734066da45d60b30b84ba384b062245cbe570eed5`다. `tests/package.rs`가 고정한다. Studio의 쓰기 코드는 같은 입력으로 같은 id를 내야 한다.

## manifest

```json
{
  "format": "simi-world",
  "version": 1,
  "world": { "world_id": "fixture-site", "version": 1 },
  "profile": { "type": "gcs" },
  "frame": { "origin": { "lat": 37.498, "lon": 127.002, "h_ellipsoid_m": 73.25 }, "axes": "enu", "unit": "metre" },
  "extent": [ { "lat": 37.496, "lon": 127.0 }, ... ],
  "artifacts": [ Artifact, ... ],
  "licenses": [ LicenseInfo, ... ]
}
```

- `profile`은 `full`, `gcs`, `engine`이다. `engine`은 `{ "type": "engine", "kind": "gazebo" }`처럼 출력기 종류를 싣는다.
- `frame`은 모든 층이 쓰는 하나의 지역 ENU 틀이다. 원점은 WGS84 위경도와 타원체고, 단위는 m, 축척은 1이다.
- `extent`는 WGS84 점 셋 이상의 고리다. 첫 점을 끝에 되풀이해도 된다. GCS는 UTM-K 영역 안의 단순 다각형(꼭짓점 1000개까지)만 받는다. 아니면 `world_package_invalid`에 `reason` `extent_invalid`로 거절한다.
- 모든 객체는 모르는 칸을 거절한다. 칸을 더하려면 판을 올린다.

## 산출물 (`Artifact`)

```json
{
  "id": "dtm",
  "kind": { "type": "dtm" },
  "schema": 1,
  "sha256": "<64 hex>",
  "size": 1234,
  "storage": { "type": "embedded", "path": "blobs/sha256/<64 hex>" },
  "crs": { "horizontal": { "epsg": 4326 }, "vertical": "egm2008", "to_frame": null },
  "produced_by": { "step": "export_gcs", "engine": { "id": "...", "version": "...", "image_digest": null, "license": LicenseInfo }, "params_sha256": null, "mode": "standard" },
  "depends_on": [],
  "tiles": null
}
```

- `kind.type`은 `capture_set`, `capture_records`, `camera_calibration`, `sfm_model`, `alignment`, `dtm`, `dsm`, `ortho`, `sensor_mesh`, `collision_mesh`, `gaussian`, `surface_class`, `roughness`, `semantic`, `obstacles`, `edits`, `buildings`, `roads`, `tile_index`, `accuracy_report`, `fidelity_report`, `benchmark_report`, `scenario`, `provenance`이다. `gaussian`은 `engine` 칸을 더 싣는다.
- 모르는 `kind.type`은 거절하지 않는다. `ArtifactKind::Unknown`으로 읽고 읽는 쪽이 건너뛴다. 그래서 새 종류는 판을 올리지 않고 더할 수 있다.
- `schema`는 그 종류 내용물의 판이다.
- `crs`는 자리가 없는 산출물(보고서, 출처)에서 빠진다. 이것만 계획 문서의 모양과 다르다.
- `vertical`은 `ellipsoid`, `egm2008`, `kn_geoid18`이다. `to_frame`은 층 좌표에서 `frame`으로 가는 닮음 변환 `{ scale, rotation_xyzw, translation_m }`이다.
- `produced_by`, `depends_on`, `tiles`는 빼도 된다.

## 라이선스 (`LicenseInfo`)

`{ "code", "weights"?, "source_url", "checked_at", "note"? }`다. `code`는 SPDX 이름이 있으면 그것이다. 항우연 납품 전 검토가 이 목록을 읽는다. 읽는 쪽은 아무것도 거절하지 않는다.

## 종류별 내용물 (GCS가 읽는 것, `schema` 1)

- `dtm`, `dsm`. 한 밴드 GeoTIFF다. 수평은 EPSG:4326, 수직은 EGM2008 정표고다. 빈 곳은 GDAL nodata 태그 값으로 적는다. 실수 래스터는 태그 값을 `nan`으로 둘 수 있다. 태그가 없으면 GCS는 `terrain_nodata_missing`으로 거절한다. 다른 수직 기준은 `terrain_datum_unsupported`로 거절한다.
- GCS는 `extent` 고리 밖의 지형 기둥을 읽지 않는다. 래스터 사각형의 모서리를 채운 값이 높이로 읽히지 않는다. -500 m 아래나 9000 m 위의 값도 빈 곳으로 본다. 그런 곳은 다음 층이 답하고 마지막은 GLO-30이다.
- nodata는 밴드 자기 형식으로 비교한다. GDAL과 같다. 실수 밴드의 `0.1`은 f32로 바꾼 값과 같은 기둥이 빈 곳이다. 정수 밴드는 그 정수와 같은 기둥만 빈 곳이다.
- 안전 판단(지형 여유)에 쓰는 구간 천장은 어떤 원천보다 낮지 않다. DTM은 맨땅이라 GLO-30 DSM보다 낮게 잡지 않는다.
  - 층은 새 패키지부터 읽는다. 구간 전체를 덮는 패키지 DSM을 만나면 멈춘다. 그 DSM과 그보다 먼저 읽은, 구간 일부를 덮는 층들의 가장 높은 기둥이 천장이다. GLO-30은 읽지 않는다.
  - 그런 DSM이 없으면 GLO-30 천장과, 구간 일부라도 덮는 모든 층(DSM, DTM)의 덮인 기둥 중 가장 높은 값이 천장이다. GLO-30을 모르면 천장도 모른다.
  - 제자리 구간도 같은 규칙이다. 층마다 가장 높은 기둥 대신 그 점의 높이를 쓴다. 그래서 새 DTM 아래 옛 DSM의 건물도 천장을 올린다.
  - 그래서 그려지는 높이는 천장보다 높을 수 없다.
- 점 높이는 천장처럼 가장 높은 원천으로 올리지 않는다. 지형 여유 판단은 천장이 맡는다. 어느 층의 값을 쓰는지는 쓰임에 따라 다르다.
  - 홈 지면은 그 점을 덮는 층 중 가장 낮은 값이다. 패키지에 DTM이 있으면 보통 DTM이다. 홈은 모든 비행 고도의 기준이다. 홈 지면을 지붕이나 나무 꼭대기에 잡으면 모든 비행 고도가 그만큼 낮아진다. 낮게 잡히면 비행 고도가 높아질 뿐이다.
  - 그래서 지붕처럼 지면보다 높은 곳에서 이륙하면 기체는 모든 홈 기준 고도를 계획보다 그 높이만큼 높은 해발 고도로 난다. 공역 상한이나 고도 상한처럼 해발 고도로 정한 한도는 계획한 해발 고도로 판단한다. 운용자는 이륙점의 지면 위 높이를 홈의 `above_ground_m`으로 넣어 이 차이를 고친다.
  - `/elevations`, 지형 격자, 그려지는 점, 지면 기준 고도 목표는 그 점을 덮는 가장 새 층의 값이다. 한 패키지 안에서는 DSM이 먼저다. 나무 위의 지면 기준 목표는 나무 위가 되어 안전한 쪽이다. 그 목표로 가는 구간은 여전히 천장이 판단한다.
- 긴 구간은 층의 최댓값 피라미드로 읽는다. GCS가 들일 때 지형 층마다 한 번 만들어 패키지 폴더에 `<sha256>.pyramid`로 둔다. 이 파일은 UWP 형식이 아니라 GCS 내부 캐시다.
  - 파일 끝에는 그 앞 전부의 SHA-256이 붙는다. 머리의 열쇠는 규칙 판, 래스터 파일의 sha256(들일 때 확인한 manifest 값), 래스터 파일의 지금 길이와 수정 시각, 래스터 모양과 georef, extent로 만든다. 파일이 없거나, 체크섬이 틀리거나, 열쇠가 다르면 지형을 읽어 들일 때 다시 만든다.
  - 그래서 손상된 피라미드, 다른 래스터나 다른 extent로 만든 피라미드, 들인 뒤 길이나 수정 시각이 바뀐 래스터의 피라미드는 믿지 않는다.
  - 막지 않는 것도 있다. 불러올 때 래스터 바이트를 다시 해시하지 않는다. 길이와 수정 시각을 그대로 두고 내용만 바꾼 래스터는 옛 피라미드로 읽힌다. 래스터 sha256은 들일 때 한 번 확인한다. 불러올 때마다 해시하면 시작이 래스터 1 GiB마다 수 초 늦어진다. 패키지 폴더는 GCS만 쓰는 곳이고, 그 폴더의 래스터를 바꿀 수 있으면 점 높이도 바꿀 수 있다.
  - 쓸 때는 `<sha256>.pyramid-part`에 쓰고 디스크에 동기화한 뒤 이름을 바꾼다. 중간에 끊겨 남은 `.pyramid-part`는 GCS가 시작할 때 지운다.
  - 0단 블록은 기둥 32×32개다. 위 단마다 블록 폭이 두 배다. 블록은 자기 기둥과 둘레 한 기둥까지 중 덮인 기둥의 가장 높은 값과, 덮였다는 표시 하나를 적는다. 덮였다는 것은 그 기둥이 모두 래스터 안, extent 안이고, 빈 곳이 아니고, -500 m에서 9000 m 사이라는 뜻이다. extent 경계가 지나는 블록과 래스터 밖으로 나가는 블록은 덮이지 않은 것이다. extent 경계가 지나는 블록은 extent 밖 기둥도 가장 높은 값에 넣는다. 위 단 블록은 아래 네 블록의 가장 높은 값을 갖고, 넷이 모두 덮였을 때만 덮인 것이다.
  - 덮이지 않은 블록은 그 안을 한 단 고운 블록으로 다시 걷고, 기둥까지 내려간다. 그래서 extent 경계나 빈 곳 가까이 지나는 구간도 실제로 지나는 기둥이 모두 덮였으면 덮인 구간이다. 래스터 밖 블록 자리는 가장 가까운 블록의 가장 높은 값을 쓰고 덮이지 않은 것으로 본다.
  - 한 층이 한 구간에서 걷는 칸과 블록(안을 다시 걷는 것 포함)이 10,000개 넘으면 그 수 안에 드는 더 거친 방법으로 걷는다. 층은 차례로 읽는다. 구간 전체를 덮는 DSM 뒤의 층은 읽지 않고 셈에도 넣지 않는다. 한 경로 전체의 칸과 블록은 100,000개 안이다. 넘으면 가장 많이 걷는 구간부터 한 단씩 거칠게 읽고, 마지막에는 덮이지 않은 블록 안을 다시 걷지 않는다. 층 때문에 `path_too_long`으로 거절하는 일은 없다.
  - 걷기 전에 방법마다 칸과 블록을 세는 계획도 한도 안이다. 안을 다시 걷는 방법은 블록을 걸어야 셀 수 있다. 그 셈은 10,000이나 앞 방법의 수를 넘는 순간 멈추고, 앞 방법보다 싸지 않은 방법이 나오면 더 거친 방법은 세지 않는다. 한 경로의 계획이 세는 칸과 블록은 모두 합쳐 1,000,000개 안이다. 다 쓰면 남은 구간은 기둥 걷기와 안을 다시 걷지 않는 블록 걷기 중에서만 고른다. 이 둘은 걷지 않고 셀 수 있다. 기둥 걷기는 정확하고, 안을 다시 걷지 않는 블록 걷기는 천장을 올리고 덮임을 줄이는 안전한 쪽이다. 높이가 하나도 없는 블록은 안을 다시 걷지 않는다. 더 곱게 걸어도 높이도 덮임도 나오지 않기 때문이다.
  - 블록의 최댓값은 그 안 어느 기둥보다 낮지 않다. 그래서 거칠게 읽으면 천장이 블록 하나 거리 안의 지형만큼 올라갈 뿐 낮아지지 않는다. 안을 다시 걷지 않은 덮이지 않은 블록을 지나는 구간은 일부만 덮인 구간이 되어 옛 층과 GLO-30도 답한다. 빈 곳을 건너뛰지 않는다.
- 업로드는 한 번에 하나다. 진행 중이면 409 `world_import_busy`다. 디스크 여유가 업로드 크기의 두 배에 1 GiB를 더한 것보다 작으면 507 `insufficient_disk_space`다. 60초 동안 아무것도 오지 않거나 4시간을 넘기면 408 `upload_timeout`이다.
- `roads`, `buildings`, `obstacles`. EPSG:4326 GeoJSON FeatureCollection이다. GCS는 들일 때 해시만 확인하고, 내용은 도로 피함(G4-04) 같은 쓰는 단위가 읽는다.
- 다른 `schema`의 지형은 GCS가 읽지 않고 무시 목록에 올린다.
