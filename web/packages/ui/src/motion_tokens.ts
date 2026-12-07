/** 화면 움직임의 속도와 거리 토큰(한 벌). 애니메이션 값이 화면마다 달라 같은 동작이 다른 속도로 보이는 것을 막는다. */

/** 초 단위(Motion). CSS duration-* 유틸과 구분되게 이름에 역할을 적는다. */
export const MOTION_DURATION = {
  /** 눌림·색 전환처럼 반응만 알리는 것 */
  instant: 0.1,
  /** 메뉴·툴팁 등장 */
  fast: 0.16,
  /** 카드·패널 등장과 퇴장 */
  normal: 0.24,
  /** 지도 위 한 번짜리 연출(생성·통과) */
  slow: 0.4,
} as const

/** 등장 거리(px). 멀리서 날아오지 않게 한다. */
export const MOTION_OFFSET = {
  /** 메뉴 항목 아이콘 같은 아주 작은 반응 */
  nudge: 2,
  /** 메뉴·툴팁 */
  menu: 4,
  /** 토스트·배너 */
  notice: 12,
  /** 패널·서랍 */
  panel: 16,
} as const

/** 무게감이 필요한 패널·서랍. 시간 대신 물리로 멈춘다. */
export const MOTION_SPRING = {
  panel: { type: 'spring', stiffness: 350, damping: 30 },
  /**
   * 자세계가 표본을 따라가는 값. 표본 간격(0.5초, vehicle_stream._SNAPSHOT_PERIOD_S)에 맞춘 유일한 값이다.
   * 스프링이 더 빨리 도착하면 가속-정지가 초당 두 번 반복돼 끊겨 보인다.
   */
  instrument: { type: 'spring', stiffness: 50, damping: 15, mass: 1 },
} as const
