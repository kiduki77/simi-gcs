# web

- Simi 화면의 pnpm workspace다. 앱은 `apps/`, 공용 패키지는 `packages/`에 둔다.
  - `@simi/gcs`(`apps/gcs`). GCS 화면. `/gcs/` 아래에서 돈다.
  - `@simi/ui`(`packages/ui`). 디자인 토큰(`tokens.css`)과 공용 부품.
  - `@simi/i18n`(`packages/i18n`). ko·en 카탈로그, `translate`, `useTranslate`.
  - `@simi/map`(`packages/map`). OpenLayers 지도 부품. 배경지도 URL은 `BasemapConfig`로 쓰는 쪽이 넘긴다.
  - `@simi/scene3d`(`packages/scene3d`). three 3D 장면 무대, 바닥, 지형, 궤적.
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

## 개발용 화면

- `/gcs/dev/map-scene`은 빈 지도와 빈 3D 장면을 나란히 띄운다. 두 패키지가 그려지는지 보는 자리다. 운용 화면(G2-21)이 생기면 지운다.

## 문구

- 키의 원본은 `packages/i18n/src/messages_ko.ts`다. `MessageKey`는 그 키 집합이다.
- `messages_en.ts`는 `satisfies Record<MessageKey, string>`로 묶인다. 영어 키가 빠지거나 남으면 `tsc`가 실패한다.
- 화면은 `useTranslate()`가 주는 `t(key, params)`를 쓴다. 언어는 앱이 `LanguageProvider`로 넣는다. 로그인 전은 한국어다.
