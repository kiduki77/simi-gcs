# web

- Simi 화면의 pnpm workspace다. 앱은 `apps/`, 공용 패키지는 `packages/`에 둔다.
  - `@simi/gcs`(`apps/gcs`). GCS 화면. `/gcs/` 아래에서 돈다.
  - `@simi/ui`(`packages/ui`). 디자인 토큰(`tokens.css`)과 공용 부품.
  - `@simi/i18n`(`packages/i18n`). ko·en 카탈로그, `translate`, `useTranslate`.
  - `@simi/map`(`packages/map`). OpenLayers 지도 부품. 배경지도 URL은 `BasemapConfig`로 쓰는 쪽이 넘긴다.
  - `@simi/scene3d`(`packages/scene3d`). three 3D 장면 무대, 바닥, 지형, 궤적.
  - `@simi/auth`(`packages/auth`). 세션과 API 호출. 아래 세션 절을 본다.
  - `@simi/api-auth`(`packages/api-auth`), `@simi/api-gcs`(`packages/api-gcs`). 서버 OpenAPI에서 만든 타입. 아래 생성 절을 본다. `@simi/api-gcs/stream`은 손으로 쓴 앱 스트림 클라이언트다.
- pnpm 판은 `package.json`의 `packageManager`에 고정한다. `corepack enable`로 그 판을 쓴다.
- 명령은 이 폴더에서 돌린다. `pnpm install`, `pnpm typecheck`, `pnpm lint`, `pnpm test`, `pnpm build`. 모두 패키지마다 `pnpm -r`로 돈다.

## 패키지는 원천으로 쓴다

- 패키지는 빌드 산출물을 내지 않는다. `package.json`의 `exports`가 `src/index.ts`를 바로 가리킨다. 쓰는 쪽의 Vite가 TypeScript 원천을 함께 컴파일한다.
- 그래서 패키지에는 `build` 명령이 없다. `pnpm -r build`는 앱만 빌드하고, 패키지 원천은 그 빌드 안에서 컴파일된다.
- 이렇게 한 이유는 Studio다. Studio는 이 저장소를 git submodule로 붙이고 `web/packages/*`를 자기 pnpm workspace에 넣는다(Studio 계획 S0-01). 묶음을 따로 내지 않으므로 판은 submodule 커밋 하나로 정해진다.
- 쓰는 쪽에 필요한 것은 셋이다.
  - workspace 의존. `"@simi/ui": "workspace:*"`.
  - Vite와 `@tailwindcss/vite`, `@vitejs/plugin-react`. 판은 이 workspace와 맞춘다.
  - CSS 첫머리의 두 줄. `@import 'tailwindcss';` 다음에 `@import '@simi/ui/tokens.css';`.
  - `@simi/map`을 쓰면 한 줄 더. `@import '@simi/map/map.css';`. OpenLayers 기본 스타일을 넣고 지도 부품의 class를 Tailwind 검색 대상에 넣는다.
- `tokens.css`의 `@source`가 `@simi/ui` 원천을 Tailwind 검색 대상에 넣는다. 패키지가 어느 경로에 있든 부품의 class가 빠지지 않는다. 글꼴(G마켓 산스)도 이 파일이 가져와 번들에 들어간다.

## 생성 API 타입

- `@simi/api-*` 패키지의 `openapi.json`과 `src/index.ts`는 저장소 루트의 `cargo xtask gen`이 쓴다. 손으로 고치지 않는다.
- `xtask gen`은 `simi-gcs openapi`가 내는 합친 문서를 경로 앞부분으로 나눈다. `/api/auth/v1/`은 `api-auth`, `/api/gcs/v1/`은 `api-gcs`다. 패키지마다 자기 경로와 그 경로가 닿는 스키마만 남기고, `openapi-typescript`로 타입을 만든다.
- 영역을 새로 붙이는 PR은 `xtask/src/openapi.rs`의 `PACKAGES`에 줄을 더하고 패키지 폴더를 만든다. 어느 앞부분에도 속하지 않는 경로가 있으면 `gen`이 실패한다.
- 이 폴더에서 `pnpm install`을 먼저 해야 한다. `openapi-typescript`는 `node_modules`에서 돈다.
- CI `gen-drift`가 생성물이 커밋과 같은지 본다.

## 세션과 오류

- 화면의 API 호출은 모두 `@simi/auth`의 `apiRequest`를 지난다. 거부는 서버 오류 봉투를 실은 `ApiError`가 된다. 401이면 세션이 끝나고, 403 `password_change_required`이면 비밀번호 변경만 남는다.
- `useSession()`이 세션 상태를 준다. 앱 셸은 `signed_in`일 때만 화면을 그리고, 그 밖에는 `/gcs/login?next=<원래 주소>`로 보낸다.
- 앱 스트림(`connectStream`)은 0.5 s에서 5 s까지 배로 늘려 다시 붙는다. 4401이면 세션을 끝내고 4403이면 세션을 다시 읽는다. 둘 다 다시 붙지 않는다. 5 s 동안 프레임이 없으면 화면이 "GCS 연결 끊김"을 띄운다.
- 오류 문구는 `apps/gcs/src/app/api_error.tsx`의 코드 목록이 정한다. 코드마다 `error.<code>` 문구가 없으면 `tsc`가 실패한다. 서버가 새 코드를 내면 이 목록과 두 카탈로그에 함께 더한다. 모르는 코드는 상태 코드로 일반 문구를 보인다. 재시도 단추는 재시도로 나아질 수 있는 코드에만 붙는다.

## 개발용 화면

- `/gcs/dev/map-scene`은 빈 지도와 빈 3D 장면을 나란히 띄운다. 두 패키지가 그려지는지 보는 자리다. 운용 화면(G2-21)이 생기면 지운다.

## 문구

- 키의 원본은 `packages/i18n/src/messages_ko.ts`다. `MessageKey`는 그 키 집합이다.
- `messages_en.ts`는 `satisfies Record<MessageKey, string>`로 묶인다. 영어 키가 빠지거나 남으면 `tsc`가 실패한다.
- 화면은 `useTranslate()`가 주는 `t(key, params)`를 쓴다. 언어는 앱이 `LanguageProvider`로 넣는다. 로그인 전은 한국어다.
