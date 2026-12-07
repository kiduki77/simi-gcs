/**
 * 3D 재생의 바닥. 지형 표면 또는 평면 위에 사진을 입히고 등고선을 얹는다.
 * 지형이 있으면 서버 격자로 표면을 만들고 arm 표고만큼 내린다.
 */
import * as THREE from 'three'
import { fromLocalMeters, toLocalMeters, type GeographicOrigin } from './replay_track_3d'
import type { GroundBounds } from './scene_ground_extent'
import { mosaicUv, type ImageryMosaic } from './imagery_mosaic'
import type { TerrainContours } from './terrain_contour_lines'
import { buildTerrainMesh, type TerrainGrid } from './terrain_grid_mesh'

const PLAIN_GROUND = { light: 0xd9ddd2, dark: 0x1f2a36 }
const PLAIN_GRID = { light: 0x7c8794, dark: 0x5b6878 }

const FLAT_SEGMENTS = 32

const GRID_STEPS = [10, 20, 50, 100, 200, 500, 1000, 2000] as const
const LARGEST_GRID_STEP = 2000

export function gridCellFor(extentM: number): number {
  const rough = extentM / 12
  return GRID_STEPS.find((step) => step >= rough) ?? LARGEST_GRID_STEP
}

export interface GroundTerrain {
  readonly grid: TerrainGrid
  readonly contours: TerrainContours
  readonly armElevationM: number
}

export interface GroundLayer {
  readonly group: THREE.Group
  readonly extent: THREE.Box3
  /** 바닥 표면. 촬영 점검 그림이 같은 꼭짓점에 입혀진다 */
  readonly surface: THREE.Mesh | null
  setTheme: (dark: boolean) => void
}

function imageryTexture(imagery: ImageryMosaic, anisotropy: number): THREE.CanvasTexture {
  const texture = new THREE.CanvasTexture(imagery.canvas)
  texture.colorSpace = THREE.SRGBColorSpace
  texture.anisotropy = anisotropy
  return texture
}

function surfaceMaterial(texture: THREE.Texture | null, dark: boolean): THREE.MeshLambertMaterial {
  return new THREE.MeshLambertMaterial({
    map: texture,
    color: texture === null ? (dark ? PLAIN_GROUND.dark : PLAIN_GROUND.light) : 0xffffff,
    side: THREE.DoubleSide,
    toneMapped: texture === null,
    polygonOffset: true,
    polygonOffsetFactor: 1,
    polygonOffsetUnits: 1,
  })
}

function terrainSurface(
  terrain: GroundTerrain,
  origin: GeographicOrigin,
  imagery: ImageryMosaic | null,
  texture: THREE.Texture | null,
  dark: boolean,
): THREE.Mesh | null {
  const plan = imagery?.plan ?? null
  const mesh = buildTerrainMesh(
    terrain.grid,
    origin,
    plan === null ? null : (lat, lon) => mosaicUv(plan, lat, lon),
  )
  if (mesh.positions.length === 0) return null
  const geometry = new THREE.BufferGeometry()
  geometry.setAttribute('position', new THREE.BufferAttribute(mesh.positions, 3))
  if (mesh.uvs !== null) geometry.setAttribute('uv', new THREE.BufferAttribute(mesh.uvs, 2))
  geometry.setIndex(new THREE.BufferAttribute(mesh.indices, 1))
  geometry.computeVertexNormals()
  const surface = new THREE.Mesh(geometry, surfaceMaterial(texture, dark))
  surface.position.y = -terrain.armElevationM
  return surface
}

function flatSurface(
  bounds: GroundBounds,
  origin: GeographicOrigin,
  imagery: ImageryMosaic | null,
  texture: THREE.Texture | null,
  dark: boolean,
): THREE.Mesh {
  const southWest = toLocalMeters(origin, bounds.south, bounds.west)
  const northEast = toLocalMeters(origin, bounds.north, bounds.east)
  const width = northEast.east - southWest.east
  const depth = northEast.north - southWest.north
  const geometry = new THREE.PlaneGeometry(width, depth, FLAT_SEGMENTS, FLAT_SEGMENTS)
  geometry.rotateX(-Math.PI / 2)
  geometry.translate(
    (southWest.east + northEast.east) / 2,
    0,
    -(southWest.north + northEast.north) / 2,
  )
  const plan = imagery?.plan ?? null
  if (plan !== null) {
    // 꼭짓점마다 위경도를 역변환해 사진 UV를 준다. 네 귀퉁이만 맞추면 Mercator 차이만큼 사진이 밀린다.
    const position = geometry.getAttribute('position')
    const uv = geometry.getAttribute('uv')
    for (let index = 0; index < position.count; index += 1) {
      const at = fromLocalMeters(origin, position.getX(index), -position.getZ(index))
      const [u, v] = mosaicUv(plan, at.lat, at.lon)
      uv.setXY(index, u, v)
    }
  }
  const surface = new THREE.Mesh(geometry, surfaceMaterial(texture, dark))
  surface.position.y = -0.05
  return surface
}

function contourLines(terrain: GroundTerrain, onImagery: boolean): THREE.LineSegments | null {
  if (terrain.contours.positions.length === 0) return null
  const geometry = new THREE.BufferGeometry()
  geometry.setAttribute('position', new THREE.BufferAttribute(terrain.contours.positions, 3))
  const lines = new THREE.LineSegments(
    geometry,
    new THREE.LineBasicMaterial({
      color: onImagery ? 0xffffff : 0x2d3a2f,
      transparent: true,
      opacity: onImagery ? 0.4 : 0.35,
      depthWrite: false,
    }),
  )
  lines.position.y = -terrain.armElevationM
  return lines
}

function plainGrid(extent: THREE.Box3, dark: boolean): THREE.GridHelper {
  const size = extent.getSize(new THREE.Vector3())
  const center = extent.getCenter(new THREE.Vector3())
  const span = Math.max(size.x, size.z)
  const cell = gridCellFor(span)
  const divisions = Math.max(2, Math.ceil(span / cell))
  const grid = new THREE.GridHelper(divisions * cell, divisions, 0xffffff, 0xffffff)
  const material = grid.material as THREE.LineBasicMaterial
  material.color.setHex(dark ? PLAIN_GRID.dark : PLAIN_GRID.light)
  material.transparent = true
  material.opacity = 0.22
  material.depthWrite = false
  grid.position.set(center.x, 0, center.z)
  return grid
}

export function buildGround({
  origin,
  terrain,
  flatBounds,
  imagery,
  dark,
  anisotropy,
}: {
  origin: GeographicOrigin
  terrain: GroundTerrain | null
  flatBounds: GroundBounds | null
  imagery: ImageryMosaic | null
  dark: boolean
  anisotropy: number
}): GroundLayer {
  const group = new THREE.Group()
  const extent = new THREE.Box3()
  const texture = imagery === null ? null : imageryTexture(imagery, anisotropy)

  const surface =
    terrain !== null
      ? terrainSurface(terrain, origin, imagery, texture, dark)
      : flatBounds !== null
        ? flatSurface(flatBounds, origin, imagery, texture, dark)
        : null
  if (surface === null) {
    texture?.dispose()
    return { group, extent, surface: null, setTheme: () => {} }
  }
  group.add(surface)
  surface.geometry.computeBoundingBox()
  const box = surface.geometry.boundingBox
  if (box !== null) extent.copy(box).translate(surface.position)

  if (terrain !== null) {
    const contours = contourLines(terrain, texture !== null)
    if (contours !== null) group.add(contours)
  }

  let grid: THREE.GridHelper | null = null
  if (terrain === null && texture === null && !extent.isEmpty()) {
    grid = plainGrid(extent, dark)
    group.add(grid)
  }

  const setTheme = (next: boolean) => {
    if (texture !== null) return
    const material = surface.material as THREE.MeshLambertMaterial
    material.color.setHex(next ? PLAIN_GROUND.dark : PLAIN_GROUND.light)
    if (grid !== null) {
      const gridMaterial = grid.material as THREE.LineBasicMaterial
      gridMaterial.color.setHex(next ? PLAIN_GRID.dark : PLAIN_GRID.light)
    }
  }
  return { group, extent, surface, setTheme }
}
