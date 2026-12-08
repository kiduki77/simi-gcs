# CI 작업 규칙

- 관심사 하나에 workflow 파일 하나를 둔다. 지금은 `rust.yml`, `graph.yml`, `parity.yml`, `vectors.yml`, `web.yml`, `sitl-e2e.yml`이다. 동시에 진행하는 PR이 같은 파일을 고치지 않게 하려는 것이다.
- 비공개 저장소라 GitHub Actions 시간이 한정되어 있다. 그래서 운영체제마다 도는 때가 다르다.
  - Ubuntu 작업은 모든 PR과 `main` push에서 돈다.
  - Windows 작업도 모든 PR, `main` push, 매일 밤(03:00 KST), 수동 실행(`workflow_dispatch`)에서 돈다. 저장소가 공개라 Actions 시간 제한이 없다.
- `rust.yml`의 단계는 checkout, `rust-toolchain.toml`에 고정한 toolchain 설치, `Swatinem/rust-cache` 캐시, `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`다. `deny` 작업은 Ubuntu에서만 `cargo deny check`를 돌린다.
- `parity.yml`은 Ubuntu에서 `pytest parity -m "not needs_old_repo"`를 돈다. 옛 저장소가 있어야 하는 시험에는 `needs_old_repo` 표식을 붙인다. CI에는 옛 저장소가 없어서 뺀다.
- `vectors.yml`은 Ubuntu에서 `vectors-sync` 작업 하나를 돈다. `crates/simi-wire/vectors/`의 드론 벡터 파일 sha256을 `parity/pins.toml`의 `[vectors]`와 맞춰 보고, `float_repr.py` 덤프를 다시 돌려 커밋한 `parity/fixtures/wire/float_repr.json`과 바이트를 비교한다. 옛 저장소의 고정 커밋과 비교하는 일은 옛 저장소가 있는 PC에서 `python parity/check_vectors.py --sources`로 한다.
- `graph.yml`은 Ubuntu에서만 돌고 작업이 셋이다. `graph`는 `cargo xtask graph`로 `parity/crate_graph.toml` 밖의 crate 의존을 실패로 내고, `plan-coverage`는 `check_plan_coverage.py`와 `build_spec_index.py --check`로 명세와 계획의 어긋남을 잡고, `gen-drift`는 `web/`에서 `pnpm install`을 한 뒤 `cargo xtask gen`과 `git diff --exit-code`로 생성물이 커밋과 같은지 본다.
- `web.yml`은 `web/`에서 돈다. 단계는 checkout, `packageManager`에 고정한 pnpm 설치, `pnpm-lock.yaml` 기준 캐시를 둔 Node 24, `pnpm install --frozen-lockfile`, `pnpm typecheck`, `pnpm lint`, `pnpm test`, `pnpm build`다. 운영체제 조건은 `rust.yml`과 같다.
- `sitl-e2e.yml`은 Ubuntu에서 `parity/e2e/runner.py`로 SITL 시나리오를 돈다. 스택은 `SIMI_SITL_STACKS`가 고른다. 지금은 `ardupilot`, `px4`, `swarm`, `video`, `agent`, `px4-companion`이다. skip과 xfail은 실패로 센다.
  - `agent`와 `px4-companion`은 비공개 미러 `kiduki77/dx-sky_drone`에서 이미지를 빌드한다. 원본은 회사 저장소 `synctechno/dx-sky_drone`이고 CI가 읽을 수 없어 미러를 둔다. 작업은 `parity/pins.toml`의 `drone_repo`와 `drone_commit`을 읽고, 그 커밋을 `actions/checkout`으로 받아 `SIMI_DRONE_REPO`에 둔다. 읽기 전용 deploy key를 비밀값 `DRONE_DEPLOY_KEY`로 쓴다. 비밀값이 없으면 건너뛰지 않고 실패한다. `drone_commit`을 옮길 때는 그 커밋을 미러에 먼저 올린다. YAML에는 커밋을 적지 않는다.
  - 받기 전에 `git ls-remote`로 저장소를 읽을 수 있는지 본다. 읽을 수 없으면 저장소와 고정 커밋을 적은 오류로 작업이 실패한다. 건너뛰지 않는다.
  - 동반 이미지와 PX4 이미지는 buildx와 GitHub Actions 캐시(scope `dx-sky-drone`, `dx-sky-px4`)로 먼저 빌드한다. 하네스와 compose가 같은 builder에서 다시 빌드하므로 층을 그대로 쓴다. 층 캐시는 내용으로 찾으므로 고정 커밋을 옮기면 바뀐 층만 다시 빌드한다. PX4를 처음 빌드하면 30분쯤 걸려서 작업 제한 시간을 90분으로 둔다.
  - `g1_handshake`는 `simi-identity`의 `handshake` 예제를 cargo로 돌린다. 그래서 `rust-toolchain.toml`의 toolchain과 `Swatinem/rust-cache` 캐시를 두고, 시나리오 전에 예제를 빌드한다.
  - `parity/pins.toml`의 고정 이미지는 digest 참조가 save/load를 거치면 사라져서 캐시하지 않고 매번 받는다.
- 외부 action은 주 판 태그(`@v5` 등)로 고정한다.
- workspace의 `members`는 `xtask` 하나로 시작한다. Cargo는 맞는 경로가 없는 `crates/*` glob을 실패로 내므로 glob을 쓰지 않는다. crate를 만드는 PR이 `Cargo.toml`의 `members`에 자기 줄을 더한다.
- 로컬에서는 같은 명령을 그대로 돌린다. `cargo xtask <gen|graph>`는 `.cargo/config.toml`의 별칭이다.
