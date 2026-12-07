/**
 * 3D 재생의 무대(렌더러, 카메라, 궤도 조작, 하늘, 조명). 그 위에 무엇을 놓는지는 모른다.
 * 캔버스 위에 떠 있는 좌우 패널이 가리는 영역을 뺀 가운데를 기준으로 카메라를 맞춘다.
 */
import * as THREE from 'three'
import { OrbitControls } from 'three/examples/jsm/controls/OrbitControls.js'
import { Line2 } from 'three/examples/jsm/lines/Line2.js'

export interface ViewInsets {
  readonly top: number
  readonly right: number
  readonly bottom: number
  readonly left: number
}

export const NO_INSETS: ViewInsets = { top: 0, right: 0, bottom: 0, left: 0 }

export const CAMERA_FOV_DEG = 45

// 누른 자리에서 이만큼 안 움직이고 이 시간 안에 떼면 궤도 끌기가 아니라 누름이다
const TAP_SLOP_PX = 5
const TAP_MAX_MS = 500

export function fitDistance(
  radius: number,
  fovDeg: number,
  width: number,
  height: number,
  insets: ViewInsets,
): number {
  const tanHalf = Math.tan(((fovDeg / 2) * Math.PI) / 180)
  const freeHeight = height - insets.top - insets.bottom
  const freeWidth = width - insets.left - insets.right
  const usableH = freeHeight > height * 0.25 ? freeHeight : height
  const usableW = freeWidth > width * 0.25 ? freeWidth : width
  const tanV = (tanHalf * usableH) / Math.max(height, 1)
  const tanH = (tanHalf * usableW) / Math.max(height, 1)
  const halfAngle = Math.atan(Math.min(tanV, tanH))
  return radius / Math.max(Math.sin(halfAngle), 1e-3)
}

export function principalShift(
  width: number,
  height: number,
  insets: ViewInsets,
): { x: number; y: number } {
  const freeWidth = width - insets.left - insets.right
  const freeHeight = height - insets.top - insets.bottom
  return {
    x: freeWidth > width * 0.25 ? (insets.left - insets.right) / 2 : 0,
    y: freeHeight > height * 0.25 ? (insets.top - insets.bottom) / 2 : 0,
  }
}

interface SkyPalette {
  zenith: string
  horizon: string
}

export function isDarkTheme(): boolean {
  return document.documentElement.classList.contains('dark')
}

// 계기면은 테마와 상관없이 늘 어둡다(DESIGN.md). 바닥만 테마를 따른다.
const SKY_PALETTE: SkyPalette = { zenith: '#070d1a', horizon: '#26364d' }

function skyTexture(palette: SkyPalette): THREE.CanvasTexture {
  const canvas = document.createElement('canvas')
  canvas.width = 2
  canvas.height = 256
  const context = canvas.getContext('2d')
  if (context !== null) {
    const gradient = context.createLinearGradient(0, 0, 0, 256)
    gradient.addColorStop(0, palette.zenith)
    gradient.addColorStop(0.72, palette.horizon)
    gradient.addColorStop(1, palette.horizon)
    context.fillStyle = gradient
    context.fillRect(0, 0, 2, 256)
  }
  const texture = new THREE.CanvasTexture(canvas)
  texture.colorSpace = THREE.SRGBColorSpace
  return texture
}

export interface Stage {
  readonly renderer: THREE.WebGLRenderer
  readonly camera: THREE.PerspectiveCamera
  readonly controls: OrbitControls
  readonly scene: THREE.Scene
  readonly element: HTMLElement
  render: () => void
  beforeRender: (hook: () => void) => () => void
  worldPerPixelAt: (point: THREE.Vector3) => number
  /** 마지막 크기 변화 때 잰 캔버스 높이. 매 프레임 레이아웃을 읽지 않으려고 따로 들고 있다 */
  viewportHeight: () => number
  viewportWidth: () => number
  project: (point: THREE.Vector3) => { x: number; y: number } | null
  setInsets: (insets: ViewInsets) => void
  syncLines: (root: THREE.Object3D) => void
  frame: (center: THREE.Vector3, radius: number) => void
  faceNorth: () => void
  zoomBy: (factor: number) => void
  onTheme: (listener: (dark: boolean) => void) => () => void
  /** 끌기와 구분한 짧은 누름. 광선은 화면 이동(view offset)을 반영한다. */
  onTap: (listener: (ray: THREE.Raycaster) => void) => () => void
  /** 포인터 아래를 고를 수 있으면 true를 돌려 손가락 커서를 띄운다 */
  onHoverProbe: (probe: (ray: THREE.Raycaster) => boolean) => () => void
  dispose: () => void
}

export function createStage(element: HTMLElement): Stage {
  const scene = new THREE.Scene()
  const camera = new THREE.PerspectiveCamera(CAMERA_FOV_DEG, 1, 0.5, 200_000)
  const renderer = new THREE.WebGLRenderer({ antialias: true, stencil: true })
  renderer.setPixelRatio(Math.min(2, window.devicePixelRatio))
  renderer.toneMapping = THREE.ACESFilmicToneMapping
  renderer.toneMappingExposure = 1.05
  element.append(renderer.domElement)

  // 평지에서 하늘빛(0.55π)과 햇빛(0.6π × cos 35° ≈ 0.49)의 합이 거의 1이 되게 맞춘 값.
  const hemisphere = new THREE.HemisphereLight(0xffffff, 0x8a8f99, Math.PI * 0.55)
  scene.add(hemisphere)
  const sun = new THREE.DirectionalLight(0xfff4e5, Math.PI * 0.6)
  sun.position.set(0.55, 0.82, 0.45)
  scene.add(sun)

  const fog = new THREE.Fog(0xffffff, 1, 10_000)
  scene.fog = fog
  let sky: THREE.CanvasTexture | null = null
  const themeListeners = new Set<(dark: boolean) => void>()
  const applyTheme = () => {
    const palette = SKY_PALETTE
    sky?.dispose()
    sky = skyTexture(palette)
    scene.background = sky
    fog.color.set(palette.horizon)
    const dark = isDarkTheme()
    for (const listener of themeListeners) listener(dark)
    render()
  }

  const controls = new OrbitControls(camera, renderer.domElement)
  controls.enableDamping = true
  controls.dampingFactor = 0.12
  controls.screenSpacePanning = false
  controls.zoomToCursor = true
  // 수평선 바로 위까지만 허용. 바닥 아래로 내려가면 사진 뒷면만 보인다.
  controls.maxPolarAngle = Math.PI / 2 - 0.06

  let insets: ViewInsets = NO_INSETS
  // 프레임마다 clientHeight를 읽으면 React가 DOM을 막 바꾼 직후라 강제 레이아웃이 난다. 크기는 바뀔 때만 잰다
  let viewWidth = element.clientWidth
  let viewHeight = element.clientHeight
  const measureView = () => {
    viewWidth = element.clientWidth
    viewHeight = element.clientHeight
  }
  const hooks = new Set<() => void>()

  const render = () => {
    for (const hook of hooks) hook()
    renderer.render(scene, camera)
  }

  let frame: number | null = null
  let settleFrames = 0
  const tick = () => {
    frame = null
    const moved = controls.update()
    if (moved) settleFrames = 0
    else settleFrames += 1
    if (settleFrames < 20) frame = requestAnimationFrame(tick)
  }
  const wake = () => {
    settleFrames = 0
    if (frame === null) frame = requestAnimationFrame(tick)
  }
  controls.addEventListener('change', render)
  controls.addEventListener('start', wake)
  controls.addEventListener('end', wake)
  renderer.domElement.addEventListener('wheel', wake, { passive: true })

  const applyViewOffset = () => {
    measureView()
    const width = viewWidth
    const height = viewHeight
    if (width === 0 || height === 0) return
    const shift = principalShift(width, height, insets)
    camera.aspect = width / height
    camera.setViewOffset(width, height, -shift.x, -shift.y, width, height)
    camera.updateProjectionMatrix()
  }

  const syncLines = (root: THREE.Object3D) => {
    const width = viewWidth
    const height = viewHeight
    root.traverse((object) => {
      if (object instanceof Line2) object.material.resolution.set(width, height)
    })
  }

  const resize = () => {
    measureView()
    const width = viewWidth
    const height = viewHeight
    if (width === 0 || height === 0) return
    renderer.setSize(width, height, false)
    applyViewOffset()
    syncLines(scene)
    render()
  }
  const observer = new ResizeObserver(resize)
  observer.observe(element)

  const theme = new MutationObserver(applyTheme)
  theme.observe(document.documentElement, { attributes: true, attributeFilter: ['class'] })

  const worldPerPixelAt = (point: THREE.Vector3) => {
    const height = Math.max(viewHeight, 1)
    const distance = camera.position.distanceTo(point)
    return (2 * distance * Math.tan(((camera.fov / 2) * Math.PI) / 180)) / height
  }

  const scratch = new THREE.Vector3()
  const project = (point: THREE.Vector3) => {
    scratch.copy(point).project(camera)
    if (scratch.z > 1 || scratch.z < -1) return null
    return {
      x: ((scratch.x + 1) / 2) * viewWidth,
      y: ((1 - scratch.y) / 2) * viewHeight,
    }
  }

  const fogFor = (radius: number) => {
    fog.near = radius * 3
    fog.far = radius * 14
  }

  const frameTo = (center: THREE.Vector3, radius: number) => {
    measureView()
    const distance = fitDistance(
      radius,
      camera.fov,
      viewWidth,
      viewHeight,
      insets,
    )
    const elevation = (35 * Math.PI) / 180
    const azimuth = (28 * Math.PI) / 180
    controls.target.copy(center)
    camera.position.set(
      center.x + distance * Math.cos(elevation) * Math.sin(azimuth),
      center.y + distance * Math.sin(elevation),
      center.z + distance * Math.cos(elevation) * Math.cos(azimuth),
    )
    camera.near = Math.max(0.5, distance / 2000)
    camera.far = distance * 40
    camera.updateProjectionMatrix()
    controls.minDistance = Math.max(3, radius * 0.05)
    controls.maxDistance = distance * 6
    fogFor(distance)
    controls.update()
    render()
  }

  const faceNorth = () => {
    const offset = camera.position.clone().sub(controls.target)
    const distance = offset.length()
    const flat = Math.hypot(offset.x, offset.z)
    camera.position.set(controls.target.x, controls.target.y + offset.y, controls.target.z + flat)
    camera.position.sub(controls.target).setLength(distance).add(controls.target)
    controls.update()
    render()
  }

  const zoomBy = (factor: number) => {
    const offset = camera.position.clone().sub(controls.target)
    const distance = Math.min(
      controls.maxDistance,
      Math.max(controls.minDistance, offset.length() * factor),
    )
    camera.position.copy(controls.target).add(offset.setLength(distance))
    controls.update()
    render()
  }

  const canvas = renderer.domElement
  const raycaster = new THREE.Raycaster()
  const pointer = new THREE.Vector2()
  const rayAt = (clientX: number, clientY: number) => {
    const rect = canvas.getBoundingClientRect()
    pointer.set(((clientX - rect.left) / rect.width) * 2 - 1, -((clientY - rect.top) / rect.height) * 2 + 1)
    raycaster.setFromCamera(pointer, camera)
    return raycaster
  }

  const tapListeners = new Set<(ray: THREE.Raycaster) => void>()
  let press: { x: number; y: number; id: number; atMs: number } | null = null
  const onPointerDown = (event: PointerEvent) => {
    press = event.button === 0 ? { x: event.clientX, y: event.clientY, id: event.pointerId, atMs: event.timeStamp } : null
  }
  const onPointerUp = (event: PointerEvent) => {
    const start = press
    press = null
    if (start === null || start.id !== event.pointerId) return
    if (event.timeStamp - start.atMs > TAP_MAX_MS) return
    if (Math.hypot(event.clientX - start.x, event.clientY - start.y) > TAP_SLOP_PX) return
    const ray = rayAt(event.clientX, event.clientY)
    for (const listener of tapListeners) listener(ray)
  }

  const hoverProbes = new Set<(ray: THREE.Raycaster) => boolean>()
  let hoverAt: { x: number; y: number } | null = null
  let hoverFrame: number | null = null
  const probeHover = () => {
    hoverFrame = null
    if (hoverAt === null) return
    const ray = rayAt(hoverAt.x, hoverAt.y)
    canvas.style.cursor = [...hoverProbes].some((probe) => probe(ray)) ? 'pointer' : ''
  }
  // 바닥에 광선을 쏘는 값이 있어 한 프레임에 한 번만 본다
  const onPointerMove = (event: PointerEvent) => {
    if (hoverProbes.size === 0 || event.buttons !== 0) return
    hoverAt = { x: event.clientX, y: event.clientY }
    hoverFrame ??= requestAnimationFrame(probeHover)
  }
  const onPointerLeave = () => {
    hoverAt = null
    canvas.style.cursor = ''
  }
  canvas.addEventListener('pointerdown', onPointerDown)
  canvas.addEventListener('pointerup', onPointerUp)
  canvas.addEventListener('pointermove', onPointerMove)
  canvas.addEventListener('pointerleave', onPointerLeave)

  applyTheme()
  resize()

  return {
    renderer,
    camera,
    controls,
    scene,
    element,
    render,
    beforeRender: (hook) => {
      hooks.add(hook)
      return () => hooks.delete(hook)
    },
    worldPerPixelAt,
    viewportHeight: () => viewHeight,
    viewportWidth: () => viewWidth,
    project,
    setInsets: (next) => {
      insets = next
      applyViewOffset()
      render()
    },
    syncLines,
    frame: frameTo,
    faceNorth,
    zoomBy,
    onTheme: (listener) => {
      themeListeners.add(listener)
      return () => themeListeners.delete(listener)
    },
    onTap: (listener) => {
      tapListeners.add(listener)
      return () => tapListeners.delete(listener)
    },
    onHoverProbe: (probe) => {
      hoverProbes.add(probe)
      return () => {
        hoverProbes.delete(probe)
        canvas.style.cursor = ''
      }
    },
    dispose: () => {
      if (frame !== null) cancelAnimationFrame(frame)
      if (hoverFrame !== null) cancelAnimationFrame(hoverFrame)
      canvas.removeEventListener('pointerdown', onPointerDown)
      canvas.removeEventListener('pointerup', onPointerUp)
      canvas.removeEventListener('pointermove', onPointerMove)
      canvas.removeEventListener('pointerleave', onPointerLeave)
      observer.disconnect()
      theme.disconnect()
      controls.removeEventListener('change', render)
      controls.removeEventListener('start', wake)
      controls.removeEventListener('end', wake)
      renderer.domElement.removeEventListener('wheel', wake)
      controls.dispose()
      disposeTree(scene)
      sky?.dispose()
      // 켜고 끄기를 거듭해도 WebGL 문맥이 쌓이지 않게 문맥을 바로 놓는다(브라우저는 문맥 수에 상한이 있다)
      renderer.forceContextLoss()
      renderer.dispose()
      renderer.domElement.remove()
    },
  }
}

/**
 * 겹을 갈아 끼울 때 지오메트리와 텍스처를 놓는다. 재질은 dispose하지 않는다.
 * 재질을 dispose하면 그 셰이더 프로그램을 쓰는 재질이 하나도 안 남아 프로그램이 지워지고, 새 겹이 같은 프로그램을 다시 링크한다(지형이 늦게 오면 장면 전체가 한 번 더).
 * 재질은 GPU 자원이 없고(텍스처는 위에서 따로 놓는다), 프로그램은 렌더러를 놓을 때 함께 사라진다.
 */
export function disposeTree(root: THREE.Object3D): void {
  root.traverse((object) => {
    const disposable = object as { geometry?: THREE.BufferGeometry; material?: unknown }
    disposable.geometry?.dispose()
    const shed = (material: THREE.Material) => {
      const map = (material as { map?: THREE.Texture | null }).map
      map?.dispose()
    }
    const material = disposable.material
    if (Array.isArray(material)) material.forEach(shed)
    else if (material instanceof THREE.Material) shed(material)
  })
}
