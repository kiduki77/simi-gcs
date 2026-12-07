import { describe, expect, it } from 'vitest'
import {
  advanceTween,
  beginTween,
  interpolate,
  isSettled,
  progressOf,
  SNAPSHOT_PERIOD_MS,
  unwrapAngle,
} from './marker_interpolation'

describe('progressOf', () => {
  it('흐른 시간을 0..1로 접는다', () => {
    expect(progressOf(0, 500)).toBe(0)
    expect(progressOf(250, 500)).toBe(0.5)
    expect(progressOf(500, 500)).toBe(1)
  })

  it('시간을 넘겨도 1을 넘지 않는다 — 프레임이 밀리면 elapsed가 주기를 넘는다', () => {
    expect(progressOf(5_000, 500)).toBe(1)
  })

  it('보간 시간이 0이면 이미 끝난 것으로 답한다 — 감소모션 경로가 0을 넘긴다', () => {
    expect(progressOf(0, 0)).toBe(1)
  })
})

describe('interpolate', () => {
  it('두 값 사이를 잇는다', () => {
    expect(interpolate(10, 20, 0.25)).toBe(12.5)
  })

  it('끝에서는 목표를 그대로 돌려준다 — 부동소수점 오차가 도달 판정을 깨면 안 된다', () => {
    expect(interpolate(0.1, 0.3, 1)).toBe(0.3)
    expect(interpolate(0.1, 0.3, 0)).toBe(0.1)
  })
})

describe('tween', () => {
  it('처음 보는 기체는 보간하지 않고 그 자리에 꽂는다', () => {
    const tween = beginTween(null, 100, 200, 0, SNAPSHOT_PERIOD_MS)
    expect([tween.x, tween.y]).toEqual([100, 200])
    expect(isSettled(tween)).toBe(true)
  })

  it('스냅샷 주기에 걸쳐 이전 좌표에서 새 좌표로 간다', () => {
    const first = beginTween(null, 0, 0, 0, SNAPSHOT_PERIOD_MS)
    const second = beginTween(first, 100, 50, 1_000, SNAPSHOT_PERIOD_MS)

    expect(advanceTween(second, 1_000)).toMatchObject({ x: 0, y: 0 })
    expect(advanceTween(second, 1_250)).toMatchObject({ x: 50, y: 25 })
    expect(advanceTween(second, 1_500)).toMatchObject({ x: 100, y: 50 })
  })

  it('가는 중에 새 좌표가 오면 **가던 자리**에서 이어 간다', () => {
    const first = beginTween(null, 0, 0, 0, SNAPSHOT_PERIOD_MS)
    const moving = advanceTween(beginTween(first, 100, 0, 0, SNAPSHOT_PERIOD_MS), 250)
    expect(moving.x).toBe(50)

    const next = beginTween(moving, 200, 0, 250, SNAPSHOT_PERIOD_MS)
    expect(next.fromX).toBe(50)
    expect(advanceTween(next, 500).x).toBe(125)
  })

  it('도달하면 멈춰도 된다고 답한다 — rAF 루프를 끊는 조건이다', () => {
    const first = beginTween(null, 0, 0, 0, SNAPSHOT_PERIOD_MS)
    const tween = beginTween(first, 100, 100, 0, SNAPSHOT_PERIOD_MS)

    expect(isSettled(advanceTween(tween, 250))).toBe(false)
    expect(isSettled(advanceTween(tween, 500))).toBe(true)
    expect(isSettled(advanceTween(tween, 900))).toBe(true)
  })

  it('제자리에 있는 기체는 시작하자마자 도달이다 — 서 있는 동안 루프가 돌면 안 된다', () => {
    const first = beginTween(null, 7, 7, 0, SNAPSHOT_PERIOD_MS)
    expect(isSettled(beginTween(first, 7, 7, 500, SNAPSHOT_PERIOD_MS))).toBe(true)
  })

  it('보간 시간이 0이면 시작 즉시 목표다 — 감소모션', () => {
    const first = beginTween(null, 0, 0, 0, 0)
    const tween = beginTween(first, 300, 400, 0, 0)
    expect([tween.x, tween.y]).toEqual([300, 400])
    expect(isSettled(tween)).toBe(true)
  })
})

describe('unwrapAngle', () => {
  it('359° → 1°는 2°만 돈다 — 358°를 거꾸로 돌지 않는다', () => {
    expect(unwrapAngle(359, 1)).toBe(361)
  })

  it('1° → 359°는 −2°다', () => {
    expect(unwrapAngle(1, 359)).toBe(-1)
  })

  it('0° 경계를 반복해 넘어도 계속 이어 붙는다', () => {
    let angle = 350
    for (const heading of [355, 0, 5, 10, 5, 0, 355, 350]) {
      angle = unwrapAngle(angle, heading)
    }
    // 우선회로 360도를 넘겼다가 되돌아온 경우. 제자리라서 한 바퀴 돈 흔적이 없어야 한다.
    expect(angle).toBe(350)
  })

  it('계속 우선회하면 누적각이 자란다 — 720°·1080°가 정상이다', () => {
    let angle = 0
    for (let turn = 0; turn < 3; turn += 1) {
      for (const heading of [90, 180, 270, 0]) angle = unwrapAngle(angle, heading)
    }
    expect(angle).toBe(1080)
  })

  it('계속 좌선회하면 음수로 자란다', () => {
    let angle = 0
    for (const heading of [270, 180, 90, 0]) angle = unwrapAngle(angle, heading)
    expect(angle).toBe(-360)
  })

  it('한 바퀴를 넘긴 뒤에도 다음 각은 ±180° 안쪽으로 붙는다', () => {
    expect(unwrapAngle(1080, 10)).toBe(1090)
    expect(unwrapAngle(1080, 350)).toBe(1070)
  })

  it('처음 본 방위는 자기 자신이다 — 누적각의 출발점', () => {
    expect(unwrapAngle(137, 137)).toBe(137)
  })

  it('정확히 반대편은 반시계로 정해 둔다', () => {
    expect(unwrapAngle(0, 180)).toBe(-180)
    expect(unwrapAngle(90, 270)).toBe(-90)
  })
})
