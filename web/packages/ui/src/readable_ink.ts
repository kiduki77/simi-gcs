/**
 * 색 위에 얹을 글자·그림 색을 고른다. 기체 8색 팔레트 중 노랑(#EAB308)은 흰 글자 대비가 1.9:1이라
 * 흰색 고정이면 마커 번호가 안 보이므로 칠하는 쪽과 같이 쓴다.
 */

/** 어두운 잉크. 셸 배경(--background)과 같은 남색. */
const DARK_INK = '#0B1120'
const LIGHT_INK = '#ffffff'

/** 문턱. 이 팔레트에서 노랑(0.49)만 넘는다. */
const LIGHT_BACKGROUND_LUMINANCE = 0.45

function linearize(channel: number): number {
  const scaled = channel / 255
  return scaled <= 0.04045 ? scaled / 12.92 : ((scaled + 0.055) / 1.055) ** 2.4
}

/** WCAG 상대휘도. 6자리 hex가 아니면 null. */
function relativeLuminance(hex: string): number | null {
  const match = /^#([\da-f]{2})([\da-f]{2})([\da-f]{2})$/i.exec(hex)
  if (!match) return null

  const [, red, green, blue] = match
  return (
    0.2126 * linearize(parseInt(red!, 16)) +
    0.7152 * linearize(parseInt(green!, 16)) +
    0.0722 * linearize(parseInt(blue!, 16))
  )
}

/** 6자리 hex가 아닌 색은 흰색으로 답한다(팔레트 8색 중 7색이 흰 잉크라 가장 덜 틀림) */
export function readableInk(background: string): string {
  const luminance = relativeLuminance(background)
  if (luminance === null) return LIGHT_INK
  return luminance > LIGHT_BACKGROUND_LUMINANCE ? DARK_INK : LIGHT_INK
}
