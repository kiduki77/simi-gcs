/** 3D 장면의 굵은 선(항적, 계획 경로). 겹친 선이 서로 덮지 않게 선마다 스텐실 값을 따로 준다. */
import * as THREE from 'three'
import { Line2 } from 'three/examples/jsm/lines/Line2.js'
import { LineGeometry } from 'three/examples/jsm/lines/LineGeometry.js'
import { LineMaterial } from 'three/examples/jsm/lines/LineMaterial.js'

let nextStencilRef = 0
function stencilRefForLine(): number {
  nextStencilRef = (nextStencilRef % 255) + 1
  return nextStencilRef
}

export function fatLine(
  positions: number[],
  color: THREE.ColorRepresentation,
  widthPx: number,
  opacity: number,
): Line2 {
  const geometry = new LineGeometry()
  geometry.setPositions(positions)
  const material = new LineMaterial({
    color,
    linewidth: widthPx,
    // 불투명이어도 반투명 단계에 넣는다. three는 불투명을 먼저 그려서 테두리에 덮이기 때문.
    transparent: true,
    opacity,
    depthWrite: false,
    stencilWrite: true,
    stencilRef: stencilRefForLine(),
    stencilFunc: THREE.NotEqualStencilFunc,
    stencilZPass: THREE.ReplaceStencilOp,
  })
  return new Line2(geometry, material)
}
