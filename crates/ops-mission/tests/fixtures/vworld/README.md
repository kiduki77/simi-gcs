# V-World GetFeature 고정 응답

V-World 2D 데이터 API 2.0 `GetFeature` 응답 모양을 따른 시험 응답이다. 실제 V-World에서 받은 녹화가 아니다. 응답 틀(`response.status`, `record.total`, `result.featureCollection`)은 옛 GCS `backend/spatial/vworld_features.py`가 읽던 칸과 같다. 속성 이름 `fixture_name`은 시험용이고 V-World 속성 이름이 아니다.

`getfeature_not_found.json`과 `getfeature_invalid_range.json`의 상태와 코드는 2026-12-09 실제 키 시험에서 본 답과 같다. 있는 층에 지물이 없는 상자는 `NOT_FOUND`에 `total` 0이다. 없는 층 ID와 너무 큰 상자는 `ERROR` `INVALID_RANGE`다.
