import { useTranslate } from '@simi/i18n'
import { InlineNotice } from '@simi/ui'
import type { LocalBasemap } from './basemap'

/**
 * 오프라인 배경지도 자체를 열지 못한 장애만 지도 위 인라인 알림으로 표시한다.
 * 받은 범위 밖인 상태는 설정 화면과 활성 경보가 이미 알리므로 반복하지 않는다.
 */
export function BasemapNotice({ local }: { local: LocalBasemap }) {
  const t = useTranslate()
  if (local.kind !== 'unavailable') return null
  return (
    // 지도 위라 불투명한 카드 배경을 한 겹 깐다(없으면 지도 그림에 글자가 묻힘)
    <div className="pointer-events-auto absolute left-6 top-6 z-30 w-[min(360px,calc(100%-3rem))] rounded-lg bg-card/95 shadow-xl backdrop-blur-md">
      <InlineNotice
        severity="warning"
        title={t('basemap.unavailable')}
        detail={local.detail === '' ? undefined : local.detail}
        detailIsRaw
      />
    </div>
  )
}
