# CI 작업 규칙

- 관심사 하나에 workflow 파일 하나를 둔다. 지금은 `rust.yml`이고, 뒤에 `web.yml`, `graph.yml`, `sitl-e2e.yml`이 붙는다. 동시에 진행하는 PR이 같은 파일을 고치지 않게 하려는 것이다.
- 비공개 저장소라 GitHub Actions 시간이 한정되어 있다. 그래서 운영체제마다 도는 때가 다르다.
  - Ubuntu 작업은 모든 PR과 `main` push에서 돈다.
  - Windows 작업은 `main` push, 매일 밤(03:00 KST), 수동 실행(`workflow_dispatch`), `windows` 라벨이 붙은 PR에서 돈다.
  - 이 조건은 작업마다 `if:`로 적는다. PR에 `windows` 라벨을 붙이면 그 순간 Windows 작업만 돈다.
- `rust.yml`의 단계는 checkout, `rust-toolchain.toml`에 고정한 toolchain 설치, `Swatinem/rust-cache` 캐시, `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`다. `deny` 작업은 Ubuntu에서만 `cargo deny check`를 돌린다.
- 외부 action은 주 판 태그(`@v5` 등)로 고정한다.
- workspace의 `members`는 `xtask` 하나로 시작한다. Cargo는 맞는 경로가 없는 `crates/*` glob을 실패로 내므로 glob을 쓰지 않는다. crate를 만드는 PR이 `Cargo.toml`의 `members`에 자기 줄을 더한다.
- 로컬에서는 같은 명령을 그대로 돌린다. `cargo xtask <gen|graph>`는 `.cargo/config.toml`의 별칭이다.
