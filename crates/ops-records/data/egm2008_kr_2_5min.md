# EGM2008 한국 지오이드 격자 (`egm2008_kr_2_5min.bin`)

촬영 기록(`capture_join`)이 AMSL 고도를 WGS84 타원체고로 바꿀 때 쓰는 지오이드고 N 격자다. 타원체고는 AMSL에 N을 더한 값이다.

## 모양

- 범위는 북위 32°부터 40°, 동경 123°부터 132°다. 격자 밖이면 N이 없다.
- 간격은 2.5′(1/24°)이다. 남쪽부터 북쪽으로 193줄, 줄마다 서쪽부터 동쪽으로 217칸이다.
- 칸 하나는 N을 센티미터로 적은 little-endian i16이다. 파일은 머리 없이 83 762바이트다.
- 칸 사이 값은 둘레 네 칸의 쌍선형 보간이다.

## 출처와 조건

- 원천은 미국 NGA(National Geospatial-Intelligence Agency)의 EGM2008 2.5′ 지오이드고 격자다.
- 값은 PROJ가 배포하는 같은 격자 `us_nga_egm08_25.tif`(cdn.proj.org)에서 격자점마다 그대로 읽었다. 보간하지 않았다.
- EGM2008은 미국 정부 산출물로 공개 배포(public domain)다. PROJ CDN도 이 파일을 public domain으로 적는다. 재배포에 제한이 없다.
- 이 폴더의 `cut_geoid.py`가 이 파일을 만든다. pyproj 3.7 이상과 네트워크가 있으면 `python cut_geoid.py`로 같은 바이트를 다시 만든다.

## 오차

- EGM2008의 한국 지역 지오이드고 오차는 수 cm에서 수십 cm 수준이다. 촬영 기록은 `sigma_v_m`에 0.3 m(신뢰도 표 `geoid_sigma_v_m`)를 더해 이 오차를 싣는다.
- 기체가 내는 AMSL이 EGM2008 기준이라는 가정은 저장소의 다른 곳(`ops-mission` 지형, `world-api` 매니페스트)과 같다.
