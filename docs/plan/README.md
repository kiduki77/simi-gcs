# Simi 구현 계획

- 이 폴더는 Simi를 실제로 만드는 순서와 단위를 적는다. 무엇을 만드는지는 [`../spec/README.md`](../spec/README.md), 왜 그런 모양인지는 [`../architecture.md`](../architecture.md)와 [`../design/sim-to-real.md`](../design/sim-to-real.md)가 정한다. 이 폴더는 그 둘을 PR 단위 작업으로 바꾼다.
- 제품별 계획:
  - [`simi-gcs.md`](simi-gcs.md): 단계 G0–G8
  - [`simi-studio.md`](simi-studio.md): 단계 S0–S8
  - `simi-drone`: GCS와 Studio가 끝난 뒤 따로 쓴다. 그때까지 드론 쪽에 필요한 일은 각 계획의 부록 C에 모은다.

## 순서

1. **simi-gcs를 끝까지 만든다.** 설치기와 업그레이드(G8)까지 포함한다.
2. **simi-studio를 만든다.** 순서는 sim-to-real 설계의 만드는 순서를 따른다.
3. **simi-drone을 만든다.** GCS와 Studio가 드론 SW의 검증대가 된다.

이 순서인 이유:

- Studio는 GCS에 기대고 GCS는 Studio에 기대지 않는다. 시뮬 기체는 GCS에 붙어서 날고, 재현 비행에 쓰는 비행 기록은 GCS가 만든다. GCS가 먼저 있어야 Studio의 sim-to-real 고리가 돈다.
- 공용 crate(`simi-wire`, `simi-mavlink`, `simi-geo`, `simi-store`, `*-api`)가 가장 많이 바뀌는 때가 GCS 단계다. Studio는 안정된 공용 crate 위에서 시작하므로 저장소를 나눠도 비용이 작다.
- 드론 wire 계약은 바이트 단위로 고정이라 지금 `dx-sky_drone`이 그대로 동작한다. GCS와 Studio는 지금 드론 SW로 만들고 시험한다. 드론을 다시 만들 때는 같은 계약 벡터, 같은 SITL 시나리오, 같은 재현 비행 비교를 통과해야 한다.

순서에서 생기는 일:

- Simi는 새 제품이다. 기존 Python GCS를 쓰는 사람이 없으므로 데이터 이관도 교체 기간도 없다(사용자, 2026-12-07). 기존 저장소는 행동의 참고와 Python fixture·시험 벡터의 원천으로만 쓴다.
- 드론 wire 계약은 GCS를 기존 드론 SW로 시험하는 동안 바이트 그대로 지킨다. `simi-drone`을 만들 때 계약을 GCS와 함께 바꿀 수 있고, 두 판을 함께 받는 기간은 두지 않는다.
- 아키텍처 문서는 단계 2~7의 시뮬 기체를 `simi-dev`로 띄운다고 적었다. 순서가 바뀌어 `simi-dev`는 Studio 저장소에서 S0에 생긴다. GCS 단계의 시뮬 기체는 `parity/`의 SITL 하네스가 `dx-sky_drone` compose로 띄운다. G0-01이 아키텍처 문서를 이렇게 고친다.

## 시뮬에서 드론을 어떻게 돌리는가

- 시뮬 기체는 실기체와 같은 SW를 돌린다. 비행 제어기는 같은 펌웨어 판의 SITL 빌드와 같은 파라미터, 동반 컴퓨터는 드론 저장소의 같은 커밋으로 만든 동반 컨테이너 이미지다. 바뀌는 것은 센서, 모터, 카메라 입력뿐이다(Gazebo가 대신한다).
- 그래서 시뮬에서 통과한 시나리오는 실기체에서 같은 코드 경로를 지난다. 드론 SW를 고치면 같은 커밋의 이미지로 시뮬을 다시 돌려 확인한다.
- 실물 비행 제어기를 시뮬에 물리는 HITL은 이 계획에 없다. 필요해지면 Studio의 엔진 포트에 추가한다.

## 단계 이름

| 제품 | 단계 | 내용 |
| --- | --- | --- |
| GCS | G0 | 기반 도구. workspace, CI, crate 그래프 검사, SITL 하네스와 관찰자, fixture·오류 의미 표, web monorepo, IA |
| GCS | G1 | 드론 계약. `simi-wire`, `simi-identity` |
| GCS | G2 | 실시간 운용. 저장소, 계정·로그인, 링크, 기체 actor, 명령 안전, 펜스, 운용 화면 |
| GCS | G3 | 첫 실행, 설정, 계정 관리 |
| GCS | G4 | 임무 계획, 지형, 업로드 |
| GCS | G5 | 카탈로그(읽기), 플릿(등록·페어링·설정·RTK), 배포(AI·OTA), 설정 마법사 |
| GCS | G6 | 비행 기록, 소티 회수, 판정, 검토, 영상 |
| GCS | G7 | 도우미, 음성 |
| GCS | G8 | 설치기, Simi 판 사이 업그레이드, 백업·복원 |
| Studio | S0 | Studio 골격. 저장소·공용 crate 연결, `simi-studio`·`simi-dev`, 카탈로그 편집, 기체 설계(`vehicle-model`) |
| Studio | S1 | 엔진 포트, Gazebo, `simi-aero`, 링크 에뮬레이터, 두 PC 짝짓기, 자원 스케줄러 |
| Studio | S2 | 월드 캡처 임무 연계, 재구성, 편집·Blender 왕복, 정확도 보고서, Gazebo 월드 출력 |
| Studio | S3 | 바람 A1/A2, 환경, 시나리오 |
| Studio | S4 | 비행 기록 들여오기, 기준 진실, 검증 기록, 재현 비행, 실행 보기 |
| Studio | S5 | 보정, SysID, S2·C2, 물리 재현 |
| Studio | S6 | Isaac Sim, W3, 엔진 비교 |
| Studio | S7 | 자산 라이브러리, AI 검증, 벤치마크 |
| Studio | S8 | 합성 데이터 |

## 계획 문서의 형식

두 계획은 같은 틀을 쓴다. `python parity/check_plan_coverage.py`가 덮기를 검사한다.

- 단계마다 `## G2. 실시간 운용`처럼 절을 두고 그 안에 목표, 끝 조건, 만드는 crate·화면, 위험, PR 목록을 둔다.
- PR은 `#### G2-07 기체 actor reduce`처럼 제목을 단다. ID는 `<단계>-<두 자리>`다. PR마다 다음 칸을 둔다.
  - **기능.** 덮는 기능 ID.
  - **의존.** 먼저 합쳐져야 하는 PR.
  - **만든다.** crate, 모듈, 핵심 타입과 함수, API 연산, 화면. 데이터 모양을 먼저 적는다.
  - **검증.** 아래 검증 수준 중 무엇을 쓰는지와 시험 이름.
  - **끝.** 확인할 수 있는 결과 한두 줄.
- 부록 A는 기능 덮기 표다. `| ID | 기능 | 단계 | PR |` 네 칸이고 스펙 색인의 기능을 한 줄씩 적는다. 폐기 기능은 PR 칸에 `폐기`를 쓰거나, 없애는 일을 하는 PR을 적는다.
- 부록 B는 기능 없이 기반만 만드는 PR 목록이다.
- 부록 C는 드론 쪽 요구다. 드론 SW가 바뀌어야 끝나는 일과, 그 전까지 GCS·Studio가 어떻게 하는지 적는다.

## 검증 수준

- 모든 PR. CI에서 `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test`, crate 그래프 검사, 웹은 `tsc`, lint, 단위 시험. Windows와 Ubuntu 둘 다.
- 계산 PR. 기존 Python 출력으로 뜬 fixture와 허용오차 비교.
- 운용 PR(G2부터). SITL 시나리오 e2e. 기체가 실제로 움직였는지는 독립 MAVLink 관찰자가 본다. skip은 실패로 센다.
- 안전·계약 PR(부록 A·B·C 불변식, 드론 wire 계약, 인증·서명). 위에 더해 독립 검토 에이전트 하나가 diff를 읽는다.
- 화면 PR. 빌드와 단위 시험. 사람이 직접 써 보는 확인은 단계 끝 시연에서 한다.
- 단계 끝. 끝 조건 검사 전부 통과, 그리고 사용자에게 화면 시연(스크린샷과 짧은 영상).

## 작업 방식

- PR 하나는 확인할 수 있는 변경 하나다. 코드는 하위 에이전트가 자기 브랜치에서 쓰고, 조정자가 diff를 읽고 검사를 돌린 뒤 합친다.
- 같은 파일을 두 에이전트가 동시에 쓰지 않는다. PR의 **만든다** 칸이 파일 경계다.
- 판단 기록은 `.audit/`에 남긴다. 보고는 단계 끝과 사용자 결정이 필요할 때 한다.
