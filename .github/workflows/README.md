# CI 작업 규칙

- 관심사 하나에 workflow 파일 하나를 둔다. 지금은 `rust.yml`, `graph.yml`, `parity.yml`, `vectors.yml`, `web.yml`이고, 뒤에 `sitl-e2e.yml`이 붙는다. 동시에 진행하는 PR이 같은 파일을 고치지 않게 하려는 것이다.
- 비공개 저장소라 GitHub Actions 시간이 한정되어 있다. 그래서 운영체제마다 도는 때가 다르다.
  - Ubuntu 작업은 모든 PR과 `main` push에서 돈다.
  - Windows 작업은 `main` push, 매일 밤(03:00 KST), 수동 실행(`workflow_dispatch`), `windows` 라벨이 붙은 PR에서 돈다.
  - 이 조건은 작업마다 `if:`로 적는다. 라벨을 붙이는 일 자체로는 실행하지 않는다. 그렇게 하면 Windows가 두 번 돌고, 건너뛴 Ubuntu 결과가 앞선 실제 결과를 가린다.
  - PR을 만들 때 `windows` 라벨을 붙이면 첫 실행부터 Windows가 돈다. 나중에 붙이면 다음 push부터 돈다. 바로 보려면 그 브랜치로 `workflow_dispatch`를 실행한다.
- `rust.yml`의 단계는 checkout, `rust-toolchain.toml`에 고정한 toolchain 설치, `Swatinem/rust-cache` 캐시, `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`다. `deny` 작업은 Ubuntu에서만 `cargo deny check`를 돌린다.
- `parity.yml`은 Ubuntu에서 `pytest parity -m "not needs_old_repo"`를 돈다. 옛 저장소가 있어야 하는 시험에는 `needs_old_repo` 표식을 붙인다. CI에는 옛 저장소가 없어서 뺀다.
- `vectors.yml`은 Ubuntu에서 `vectors-sync` 작업 하나를 돈다. `crates/simi-wire/vectors/`의 드론 벡터 파일 sha256을 `parity/pins.toml`의 `[vectors]`와 맞춰 보고, `float_repr.py` 덤프를 다시 돌려 커밋한 `parity/fixtures/wire/float_repr.json`과 바이트를 비교한다. 옛 저장소의 고정 커밋과 비교하는 일은 옛 저장소가 있는 PC에서 `python parity/check_vectors.py --sources`로 한다.
- `graph.yml`은 Ubuntu에서만 돌고 작업이 셋이다. `graph`는 `cargo xtask graph`로 `parity/crate_graph.toml` 밖의 crate 의존을 실패로 내고, `plan-coverage`는 `check_plan_coverage.py`와 `build_spec_index.py --check`로 명세와 계획의 어긋남을 잡고, `gen-drift`는 `web/`에서 `pnpm install`을 한 뒤 `cargo xtask gen`과 `git diff --exit-code`로 생성물이 커밋과 같은지 본다.
- `web.yml`은 `web/`에서 돈다. 단계는 checkout, `packageManager`에 고정한 pnpm 설치, `pnpm-lock.yaml` 기준 캐시를 둔 Node 24, `pnpm install --frozen-lockfile`, `pnpm typecheck`, `pnpm lint`, `pnpm test`, `pnpm build`다. 운영체제 조건은 `rust.yml`과 같다.
- 외부 action은 주 판 태그(`@v5` 등)로 고정한다.
- workspace의 `members`는 `xtask` 하나로 시작한다. Cargo는 맞는 경로가 없는 `crates/*` glob을 실패로 내므로 glob을 쓰지 않는다. crate를 만드는 PR이 `Cargo.toml`의 `members`에 자기 줄을 더한다.
- 로컬에서는 같은 명령을 그대로 돌린다. `cargo xtask <gen|graph>`는 `.cargo/config.toml`의 별칭이다.
