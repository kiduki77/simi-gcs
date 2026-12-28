# Simi GCS 구현 계획

- Simi GCS를 Rust 백엔드와 새 React 화면으로 처음부터 만드는 순서다. 무엇을 만드는지는 [`../spec/README.md`](../spec/README.md), 왜 그런 모양인지는 [`../architecture.md`](../architecture.md), 시뮬 PC와의 연결은 [`../design/sim-to-real.md`](../design/sim-to-real.md)가 정한다. 형식과 검증 수준은 [`README.md`](README.md)를 따른다.
- 단계는 G0~G8이고 PR은 149개다. PR 하나는 1~3일 일이다.
- 이 저장소(`simi-gcs`)에 공용 기반 crate와 `*-api` crate가 산다. Studio는 이것을 git 태그로 가져온다.
- Simi GCS는 새 제품이다. 기존 설치본이 없으므로 데이터 이관과 교체 기간이 없다. 옛 저장소(`old/dx-sky_gcs`, `old/dx-sky_drone`)는 행동의 참고, Python 계산 fixture와 시험 벡터의 원천으로만 쓴다.

## 범위와 끝 정의

- simi-gcs는 아래가 모두 참일 때 끝난다.
  1. 부록 A의 기능 201개가 모두 합쳐진 PR을 가지고, 그 PR의 **끝** 칸을 확인했다. 폐기 10개는 폐기로 적었다.
  2. 명세 부록 A(명령) 불변식 시험 26개 규칙 전부, 명세 부록 B(시동 상태 차단) 적용 위치 시험 전부, 명세 부록 C(업로드 관문) C-1~C-9 시험이 CI에서 통과한다.
  3. 드론 계약 벡터 5개 파일(`contract-vectors.json`, `vectors-collect.json`, `vectors-collect-live.json`, `vectors-ai.json`, release bundle 바이트 시험)이 바이트 단위로 통과하고, 실제 `dx-sky_drone` 컨테이너와 페어링·설정 Push·AI 배포·OTA가 된다.
  4. `parity/e2e` 시나리오 전부가 skip 0으로 통과한다. skip은 실패로 센다.
  5. 오류 의미 표의 상황이 새 오류 enum에 빠짐없이 덮인다(`error_semantics_covered` 시험). Studio 기능, `폐기` 기능, 명세가 없앤 연산의 오류 상황은 시험의 처분 목록(`apps/simi-gcs/tests/error_semantics/dispositions.rs`)에 적고 검사기가 그 명세 줄을 확인한다. 2026-12-28
  6. 깨끗한 Windows 11 PC에 설치기로 설치하고 첫 실행 마법사로 SITL 기체를 운용한다.
  7. Simi 판 N에서 N+1로 업그레이드하고, 실패를 주입해 되돌림을 확인한다.
  8. 백업을 다른 PC에 복원하고 같은 상태로 뜬다.
  9. `python parity/check_plan_coverage.py`가 gcs 계획에 대해 문제 0을 낸다.
- 범위 밖. 시뮬 기동, 기체 설계 편집, 월드 생성, 검증(Studio). 드론 SW 변경(부록 C, `simi-drone`).

## 저장소 레이아웃

```
simi-gcs/
├─ Cargo.toml                 workspace. 판은 태그 `v0.<단계>.<n>`로 낸다
├─ rust-toolchain.toml
├─ crates/                    아래 표. 처음 필요한 PR이 만든다
├─ apps/
│  ├─ simi-gcs/               바이너리. 조립 코드(src/assembly/), 하위 명령(serve, reset-password)
│  ├─ simi-gcs-shell/         Tauri 데스크톱 셸(G7-04)
│  └─ simi-predictor/         현장 품질 예측기 보조 실행 파일. ONNX Runtime, 서버 밖 프로세스(G6-21)
├─ xtask/                     `cargo xtask gen`(OpenAPI·WS 스키마 → web/packages/api-*), `cargo xtask graph`
├─ web/                       pnpm workspace
│  ├─ apps/gcs/               GCS 화면
│  └─ packages/
│     ├─ ui/                  @simi/ui. 디자인 토큰과 공용 부품
│     ├─ map/                 @simi/map. OpenLayers, 배경지도, 좌표
│     ├─ scene3d/             @simi/scene3d. three.js
│     ├─ i18n/                @simi/i18n. ko·en 카탈로그
│     ├─ auth/                @simi/auth. 로그인, 401·4401 처리
│     └─ api-auth, api-platform, api-ops, api-fleet, api-catalog, api-assistant, api-gcs
│                             생성 클라이언트. api-gcs는 조립 응답과 스트림 메시지
├─ parity/                    sitl/, observer/, e2e/, fixtures/, error_semantics/, feature_map/, pins.toml
├─ deploy/windows/            설치기, MediaMTX 판 고정(mediamtx.version), 방화벽 규칙
└─ docs/
```

- 의존 규칙은 `parity/crate_graph.toml` 허용 표로 적고 `cargo xtask graph`가 CI에서 검사한다. 표 밖의 화살표는 실패다.
- 기반 crate는 영역을 모른다. `*-api` crate는 기반만 쓴다(예외 하나는 표에 적었다). 영역 crate는 기반, 자기 영역 crate, 다른 영역의 `*-api`만 쓴다. 여러 영역을 함께 아는 일은 `apps/simi-gcs/src/assembly/`에만 있다.

| crate | 하는 일 | 쓸 수 있는 의존 | 만드는 PR |
| --- | --- | --- | --- |
| `simi-wire` | Python 호환 정규 JSON, 장치 서명 메시지, 설정 digest, 계약 판, 비컨, release digest, sortie 계약, collect·탐지 파서, `ContentHash` | 없음 | G1-01 |
| `simi-identity` | GCS 키, scrypt 페어링, 봉투 암호화, 자체서명 인증서, pin TLS | `simi-wire` | G1-04 |
| `simi-mavlink` | MAVLink 어휘, 펌웨어 프로필, 모드 표, 임무·펜스 코덱, 링크 서명 키링 | 없음 | G2-05 |
| `simi-geo` | 4326↔5179 TM, GEOS 지오메트리, GeoTIFF 읽기, 격자 | 없음 | G2-16 |
| `simi-store` | SQLite writer actor, reader pool, 마이그레이션, 파일 락, `VACUUM INTO` | 없음 | G2-01 |
| `simi-http` | 오류 봉투, 라우트 등록(감사·도우미 분류·인증 방식 필수), Origin 검사, 감사 미들웨어, OpenAPI 조립, WS 도우미 | `simi-store` | G2-02 |
| `cli-sandbox` | argv 허용목록, Job Object spawn, 메모리 상한 | 없음 | G6-13 |
| `accounts` | 계정, 세션, 로그인 제한, 첫 관리자, 서비스 토큰 | `simi-store`, `simi-http` | G2-03 |
| `ops-api` | `VehicleSnapshot`, `LinkControl`, `VehicleStates`, `ArmedGuard`, 운용 포트 | `simi-mavlink`, `simi-geo` | G2-06 |
| `world-api` | Universal World Package(UWP) 판 1 형식과 읽기, 촬영 목표 `CaptureTargets`, 재촬영 요청 `ReshootRequest` | `simi-wire`, `simi-geo` | G4-06 |
| `catalog-api` | 부품 조회 trait, `PartRef`, 카메라·짐벌 사양, `CatalogSnapshot` 형식 | `simi-wire` | G5-01 |
| `design-api` | `VehicleDesign` 형식과 읽기, `VehicleDesignRef` | `simi-wire`, `catalog-api`(예외) | G5-10 |
| `sim-api` | 시뮬 호스트 포트 연산 타입, `SimHostPort` trait, HTTP 클라이언트(feature `client`) | `simi-wire` | G5-20 |
| `record-api` | 소티 아카이브 파일 형식, 사진별 촬영 기록 `CaptureRecord`, 모델 검증 기록 파일 형식 | `simi-wire`, `simi-geo` | G5-22 |
| `ops-link` | 링크 태스크, 링크 관리자 actor, 경로, ACK 상관, 비컨 | `ops-api`, `simi-mavlink`, `simi-store` | G2-07 |
| `ops-vehicle` | 기체 actor, 디코드·병합·신선도·경보·펜스, 명령 검증·발행, 시퀀서 | `ops-api`, `simi-mavlink`, `simi-geo`, `simi-store`, `simi-http` | G2-11 |
| `ops-records` | 사건 기록기, 소티 색인·회수·캐시·판정, 계보, 촬영 기록 붙이기, 현장 품질 분석 실행기 | `ops-api`, `record-api`, `world-api`, `capture-quality`, `catalog-api`, `cli-sandbox`, `simi-geo`, `simi-store`, `simi-http` | G2-12 |
| `capture-quality` | 착륙 뒤 품질 지도와 재촬영 고르기. 순수 계산이고 GCS 현장 분석과 Studio 사무실 분석이 같이 쓴다 | `world-api`, `record-api`, `simi-geo` | G6-19 |
| `ops-mission` | 계획 문서, 검사, 보관함, 계획기, 지형, 배경지도, 업로드 기록 | `ops-api`, `world-api`, `design-api`, `simi-geo`, `simi-mavlink`, `simi-store`, `simi-http` | G4-01 |
| `ops-video` | MediaMTX 감독, 설정 생성, 인증 훅, 스트림 상태 | `ops-api`, `cli-sandbox`, `simi-http` | G6-13 |
| `catalog` | 카탈로그 저장·읽기·스냅샷 들여오기(편집은 Studio 계획) | `catalog-api`, `simi-store`, `simi-http` | G5-01 |
| `fleet-agent` | 서명 HTTP·WS 클라이언트, 세션·pin, collect 허브, 전송 리스너 | `simi-wire`, `simi-identity`, `ops-api`, `simi-http` | G5-03 |
| `fleet-registry` | 등록부, 장치, sysid, 팀, 탑재 장비·장착 이력, 설계 연결 | `ops-api`, `catalog-api`, `design-api`, `simi-store`, `simi-http` | G5-04 |
| `fleet-config` | 현장·RTK 프로필, 원하는 설정, 설정 Push, 공용 실행 모델, 서명 단계, 작업 프로필 | `ops-api`, `simi-wire`, `simi-mavlink`, `simi-store`, `simi-http` | G5-11 |
| `fleet-setup` | NTRIP, 파라미터, 보정, 설정 마법사, 연결 마법사 | `ops-api`, `simi-mavlink`, `design-api`, `simi-store`, `simi-http` | G5-11 |
| `fleet-models` | 모델 등록부, 형식 판별과 메타데이터 읽기, 승인, AI 설정 | `simi-wire`, `record-api`, `simi-store`, `simi-http` | G5-21 |
| `fleet-deploy` | rollout·job·ticket 엔진, 드론 SW 라이브러리, AI 상태 | `ops-api`, `simi-wire`, `simi-store`, `simi-http` | G5-24 |
| `assistant` | 턴, 근거 대조, 도구 등록부, 승인 카드, 음성 | `cli-sandbox`, `simi-store`, `simi-http` | G7-01 |

- Studio가 태그로 가져오는 crate: `simi-wire`, `simi-identity`, `simi-mavlink`, `simi-geo`, `simi-store`, `simi-http`, `cli-sandbox`, `accounts`, `catalog-api`, `catalog`, `design-api`, `world-api`, `sim-api`, `record-api`, `capture-quality`. 화면 패키지 `@simi/ui`, `map`, `scene3d`, `i18n`, `auth`는 묶음을 따로 내지 않는다. Studio가 이 저장소를 git submodule로 붙여 태그 커밋의 `web/packages/` 원천을 그대로 빌드한다(G0-07).

## 핵심 데이터 모양

- 아래는 필드의 뼈대다. 각 PR이 정확한 정의를 쓴다. 모르는 값은 타입에서 모름으로 드러낸다. 기본값으로 채우지 않는다.

```rust
// simi-wire / ops-api: 신원과 시각
pub struct Sysid(u8);                      // 1..=250. 251..=255와 0은 생성자가 거부
pub struct DeviceId(String);               // 드론 에이전트 신원
pub struct ContentHash([u8; 32]);          // Python 호환 정규 JSON의 sha256
pub struct Stamp { wall: SystemTime, mono: Instant }   // 스냅샷과 경보에 둘 다 싣는다

// ops-api: 관측과 신선도. 판정은 기체 actor 한 곳(3 s stale, 10 s offline)
pub enum Fresh<T> { Unknown, Fresh { value: T, at: Stamp }, Stale { value: T, at: Stamp } }
pub enum Armed { Armed, Disarmed }
pub enum ArmedBasis { Telemetry, CommandAck }          // 시동 ACK를 바로 반영, 텔레메트리가 이긴다
pub enum Airborne { Yes, No, Unknown }                 // armed && alt > 1.0 m. 고도 모르면 Unknown
pub enum Profile { Unresolved, Unsupported { mav_type: u8 }, Resolved { firmware: Firmware } } // 멀티로터만 Resolved(G4-18)
pub enum Firmware { Px4, ArduPilot }
pub enum VehicleOrigin { Real, Sim { studio: String, run_id: String } }

pub enum LinkState {
    NeverSeen,
    Alive { route: RouteSummary, last_heartbeat: Stamp },
    Lost { since: Stamp, last_route: RouteSummary },  // 관측은 지우지 않는다
}
pub enum IdentityState { Ok, Conflict { links: Vec<LinkId> } }  // A-15

pub struct VehicleSnapshot {                // 불변. actor가 reduce 끝에 watch로 게시
    sysid: Sysid, origin: VehicleOrigin, profile: Profile,
    link: LinkState, identity: IdentityState,
    source: TelemetrySource,                // { current: Companion | Mavlink, switched: Option<SwitchReason> }
    position: Fresh<Position>, altitude: Fresh<Altitude>, heading: Fresh<f32>,
    velocity: Fresh<Velocity>, battery: Fresh<Battery>, armed: Fresh<(Armed, ArmedBasis)>,
    mode: Fresh<Mode>, gps: Fresh<GpsFix>, home: Option<Home>,
    status: VehicleStatus,                  // derive_status 결과
    availability: BTreeMap<Verb, Availability>,   // Allowed | Blocked(RejectReason). 발행과 같은 함수
    breaches: Vec<Breach>,                  // { fence, kind, distance_m, basis: Fresh | Stale, gps_fix }
    mission: MissionProgress,               // { state, current_item, total_items, reached_item, basis }
    gimbal: GimbalPointing,                 // 재기동 뒤 Unknown
    pending: Pending,                       // land_here, pad_order 대기
    updated: Stamp,
}

// ops-vehicle: 디코드 결과. 펌웨어 중립
pub enum DecodedTelemetry {
    Heartbeat { profile: Profile, armed: Armed, mode: Mode, system_status: u8 },
    GlobalPosition { pos: Position, alt: Altitude, vel: Velocity },
    Attitude { roll: f32, pitch: f32, yaw: f32 },
    Battery { voltage_v: f32, remaining_pct: Option<u8> },
    Gps { fix: GpsFix, satellites: Option<u8>, hdop: Option<f32> },
    Ekf { flags: u32 }, StatusText { severity: u8, text: String, chunk: Option<Chunk> },
    MissionCurrent { seq: u16, total: Option<u16> }, MissionItemReached { seq: u16 },
    CommandAck { command: u16, result: u8, target_component: u8 },
    ParamValue { name: ParamName, value: ParamValue, index: u16, count: u16 },
    RadioStatus { rssi: u8, remrssi: u8, noise: u8 }, GimbalManagerStatus { .. },
    Home { home: Home },
}
pub struct Tagged { source: SourceTag /* Mavlink(LinkId) | Companion */, at: Stamp, msg: DecodedTelemetry }

// ops-link: 경로
pub struct Route { link: LinkId, autopilot_comp: u8, priority: Priority, signed: bool, last_seen: Instant }
pub struct Priority(u8);                    // primary 10, secondary 50, recovery 90, 서명이면 −5
pub enum LinkOrigin { Fixed, Manual, Discovered, Registry, Sim }

// ops-vehicle: 명령. 범위는 생성자가 검사하고 OpenAPI에 나타난다
pub enum Command {
    Arm, Disarm, Takeoff { alt_m: AltM }, Land, Rtl, SetMode { mode: ModeName },
    ChangeSpeed { mps: Mps }, Pause, Continue, MissionStart, SetCurrent { item: ItemNo },
    Goto { lat: Lat, lon: Lon, alt_m: AltM }, LandHere { lat: Lat, lon: Lon },
    ChangeAltitude { alt_m: AltM }, SetYaw { deg: Deg }, HoldYaw,
    Capture, Gimbal { pitch: Deg, yaw: Deg }, PointGimbalAt { lat: Lat, lon: Lon },
    PointGimbalClear, StopTracking,
    MotorTest { motor: MotorNo, throttle_pct: ThrottlePct /* ≤30 */, duration: TestSecs /* ≤3 */ },
    MotorStop { motor: Option<MotorNo> /* PX4는 필수. 상태 조건 없음(명세 A-10) */ },
}
pub enum CommandOutcome { Accepted { adjusted: Option<Clamp>, message: MessageCode } }
pub enum CommandError {
    Rejected(RejectReason),                 // GCS가 보내기 전에 막음. 명세 부록 A
    VehicleRejected(VehicleResult),         // TemporarilyRejected | Denied | Unsupported | Failed | Cancelled
    NoAck,                                  // 3 s 안에 응답 없음. 실행 여부 모름
    RequestInFlight,                        // A-17
    LinkUnavailable(LinkUnavailable),       // NoRoute | IdentityConflict | SigningPending
}
pub enum RejectReason {
    Airborne, NotAirborne, Stale(FieldGroup), ProfileUnresolved, HomeUnknown, ModeNotGuided,
    Disarmed, ArmedForMotorTest, GeofenceBlocked { fence: FenceName }, GeofenceUnknown,
    PadOrderHeld, NoTrackingComponent, InvalidParam(ParamFault), FirmwareUnsupported,
    AltitudeAboveLimit { limit_m: f64 },    // 설정 상한을 넘고 승인 번호가 없다(G4-36)
    SafetyUnverified(UnverifiedCause),      // 올린 안전 설정과 기체 값이 다르거나 모른다(G4-22)
}

// ops-api: 시동 상태 차단 한 벌
pub enum GuardPolicy {
    Maintenance,                            // 시동 또는 모름(stale, 링크 끊김 포함)이면 거부
    AirborneKeys(&'static [&'static str]),  // 설정 Push. ai., payload.camera. 만 바뀌면 허용
    GroundRetrieval,                        // 기록 받기. 지금 동작(120 s disarm 신뢰, link_down 예외)을 이름으로 보존
}
pub enum GuardScope { Vehicles(BTreeSet<Sysid>), AllVehicles }
pub enum GuardDecision { Clear, Blocked(Vec<Blocker>) }
pub struct Blocker { sysid: Sysid, reason: BlockReason }   // Armed | ArmedUnknown | Stale | LinkLost
pub enum GuardSite { ParamWrite, SetupWizardApply, /* 명세 부록 B 적용 위치마다 하나 */ }

// ops-vehicle: 펜스
pub struct Fence { name: FenceName, kind: FenceKind /* KeepIn | KeepOut */, polygon: ValidPolygon,
                   applies_to: AppliesTo /* All | Sysids(BTreeSet<Sysid>) */, revision: ContentHash }
pub struct OnboardFenceRecord { sysid: Sysid, set_hash: ContentHash, action: FenceAction, verified_at: Stamp }

// ops-mission: 계획
pub struct MissionPlan { version: u32, name: String, head: Vec<Slot>, lanes: Vec<Lane>,
                         tail: Vec<Slot>, fences: Vec<FenceName> }
pub enum MissionItem { Takeoff{..}, Waypoint{..}, LoiterTime{..}, LoiterTurns{..}, LoiterUnlim{..},
    LoiterToAlt{..}, Land{..}, Rtl, Delay{..}, Speed{..}, Yaw{..}, RoiSet{..}, RoiClear,
    Jump{..}, Gimbal{..}, Survey(SurveyIntent) }
pub struct OrderedMission { firmware: Firmware, items: Vec<WireItem>, survey: Option<SurveyIntent> }
pub struct MissionUploadRecord { id: Uuid, sysid: Sysid, library_key: String, revision: RevisionId,
    lane: LaneId, firmware: Firmware, wire: Vec<WireItem>, uploaded_at: Stamp,
    last_verify: Option<VerifyResult>, cleared_at: Option<Stamp> }

// ops-records: 소티
pub struct SortieKey { device: DeviceId, sortie: String }
pub enum EndReason { Disarm, LinkLost, Unobserved, .. }     // Option<EndReason> = None 이면 비행 중
pub struct SortieIndexRow { key: SortieKey, generation: u32, origin: RecordOrigin /* Real | Sim */,
    started: Stamp, end: Option<EndReason>, archive: ArchiveState /* Ok | FilesMissing | HashMismatch */ }
// record-api: 내보내기 파일
pub struct ArchiveManifest { format: u32, sorties: Vec<SortieKey>, files: Vec<FileEntry /* path, sha256, size */>,
    origin: RecordOrigin, flown_plan: Option<OrderedMission>, camera: Option<CameraSpecCopy> }

// fleet-registry: 등록부와 장치
pub struct RegistryVehicle { sysid: Sysid, name: String, color: ColorId, visible: bool,
    origin: RegistryOrigin /* Real | Sim { studio_instance_id, run_id } */,
    site_profile: Option<SiteProfileId>, device: Option<DeviceId>,
    design: Option<(VehicleDesignRef, VehicleDesignCopy)>, notes: String }
pub struct Device { id: DeviceId, pubkey: Ed25519Pub, pairing: Pairing /* Paired { at } | Released { at } */,
    last_identity: IdentityCheck /* Matches | Changed { seen } | Unchecked */ }
pub struct Mount { id: Uuid, sysid: Sysid, station: StationId, unit: PayloadUnitId, part: PartRef,
    component: MavComponent /* 0 거부 */, mounted_at: Stamp, unmounted_at: Option<Stamp>, by: Actor }

// fleet-deploy: 배포 엔진
pub enum JobKind { AiModel, AiRollback, AiProfile, Software }
pub struct Rollout { id: RolloutId, kind: JobKind, strategy: Strategy, concurrency: u8,
    failure_cap: u8, scheduled: Option<SystemTime>, created_by: Actor }
pub enum Strategy { OneByOne, AllAtOnce, Canary { hold_s: u32 }, ManualBatches { sizes: Vec<u8> } }
pub enum JobState { Queued, HeldArmed, Sent, Installing, Installed, Activating, Committed,
    Reverted, Failed(JobFailure), Cancelled(CancelResult), Abandoned { reason: String } }
pub struct Ticket { id: TicketId, job: JobId, secret_sha256: [u8; 32], expires_at: SystemTime, file: GrantedFile }
pub trait JobKindSpec { type Request; fn request_body(&self, req: &Self::Request) -> Vec<u8>;
    fn observe(&self, facts: &AgentFacts) -> Observation; }

// simi-http: 영역 오류
pub trait DomainError { fn code(&self) -> &'static str; fn status(&self) -> StatusCode;
    fn situations() -> &'static [SituationId]; }        // 오류 의미 표 덮기 시험이 쓴다
// 영역마다 닫힌 enum: AuthError, PlatformError, OpsError(CommandError 포함), MissionError,
// RecordsError, CatalogError, FleetError(기능별 하위 enum), DeployError, AssistantError

// apps/simi-gcs: 앱 스트림 하나 (/api/gcs/v1/stream)
pub enum GcsStreamMessage {
    Snapshot(OpsFrame),          // 2 Hz. vehicles, alerts, missions, server_time. 주기마다 한 번 만들어 공유
    Ops(OpsEvent),               // MessageLine, LinkChanged, FenceChanged, VideoStream, GimbalPointing,
                                 // WaypointReached, SurveyRun, BasemapDownload, ParamFetch, Calibration
    Records(RecordsEvent),       // RetrievalProgress, RetrievalState, SortieJudgmentReady, CacheRebuild
    Fleet(FleetEvent),           // Candidates, Readiness, ConfigJob, Run, SigningStage, Provisioning
    Deploy(DeployEvent),         // ImportJob, Rollout, Job, VehicleAi, Listener
    Platform(PlatformEvent),     // Notice(AdminNotice), SessionRevoked
}
```

### 월드 엔진 형식

- Universal Real-to-Sim World Engine(사용자 승인 2026-12-09)의 공용 형식이다. 이 저장소가 주인이고 Studio는 태그로 쓴다. 장면은 한 번 재구성하고, 모든 시뮬레이터 출력과 GCS는 UWP만 읽는다.
- 라이선스 칸은 정보다. 고르기와 거부에 쓰지 않는다. 항우연 납품 전 검토가 이 칸을 읽는다.

```rust
// world-api (G4-06). UWP 판 1
struct WorldPackageManifest {
    format: "simi-world", version: 1,
    world: WorldRef { world_id, version },
    profile: PackageProfile,              // Full | Gcs | Engine(EngineKind)
    frame: WorldFrame { origin: GeoOrigin { lat, lon, h_ellipsoid_m }, axes: Enu, unit: Metre },
    extent: Polygon,
    artifacts: Vec<Artifact>,
    licenses: Vec<LicenseInfo>,           // 실린 엔진·가중치·데이터의 라이선스 정보. 거부 규칙 없음
}
struct Artifact {
    id: ArtifactId, kind: ArtifactKind, schema: u32,
    sha256: ContentHash, size: u64,
    storage: Storage,                     // Embedded { path } | External
    crs: LayerCrs { horizontal: Crs, vertical: VerticalDatum, to_frame: Option<Sim3> },
    produced_by: Option<StepRun>,         // { step, engine: EngineRef { id, version, image_digest, license }, params_sha256, mode }
    depends_on: Vec<ArtifactId>,
    tiles: Option<ArtifactId>,            // TileIndex
}
struct LicenseInfo { code: String, weights: Option<String>, source_url: String, checked_at: Date, note: Option<String> }
enum ArtifactKind {
    CaptureSet, CaptureRecords, CameraCalibration, SfmModel, Alignment,
    Dtm, Dsm, Ortho, SensorMesh, CollisionMesh, Gaussian { engine: EngineId },
    SurfaceClass, Roughness, Semantic, Obstacles, Edits, Buildings, Roads,
    TileIndex, AccuracyReport, FidelityReport, BenchmarkReport, Scenario, Provenance,
}
enum VerticalDatum { Ellipsoid, Egm2008, KnGeoid18 }
type WorldPackageId = ContentHash;        // manifest 정규 JSON의 sha256

// world-api/src/capture.rs (G4-06). 계획(G4-08)과 분석(G6-19)이 같은 촬영 목표를 읽는다
struct CaptureTargets { gsd_m_per_px: f64, front_overlap: f64, side_overlap: f64, min_views: u8, stereo_angle_deg: (f64, f64) }

// world-api/src/reshoot.rs. id 타입은 G4-06, 요청 본체는 G4-34. 현장 GCS(G6-20)나 Studio(S2-31)가 만들고 G4-34만 임무로 바꾼다
struct ReshootRequestId(Uuid);          // G4-06. 만든 쪽이 정한다
struct ReshootRequest {
    id: ReshootRequestId, world: Option<WorldRef>, capture: CaptureSetId, round: u16, created_at: Stamp,
    source: RequestSource,                // GcsField { gcs, sorties } | Studio { studio } | InFlight { sysid }
    analysis: Vec<AnalysisStage>,         // 실제로 돈 단계
    budget: ReshootBudget { max_images: u32, max_path_m: f64, max_time_s: f64, alt_agl_m: (f64, f64) },
    targets: Vec<ReshootTarget>,          // 실행 가능 표시 칸이 없다. 요청은 언제나 제안이다
}
struct ReshootTarget {
    id: TargetId, region: Polygon, centroid: GeoPoint3,   // 타원체고
    reason: ReshootReason, confidence: f32,               // 0..=1
    min_new_views: u8, stereo_angle_deg: (f64, f64),      // 기본 3, (8, 60)
    views: Vec<ViewRequest { position: GeoPoint3, look: Look, gsd_m_per_px: f64 }>,
    strips: Vec<StripRequest { start: GeoPoint3, end: GeoPoint3, gimbal_pitch_deg: f64, spacing_m: f64 }>,
}
enum ReshootReason { Gap, FewViews { have: u8 }, NarrowBaseline, HighReprojection, LowGsd, Blur,
                     Occlusion, Facade, ThinStructure, PoseUncertain, LowTexture, PredictedLowQuality, Manual }

// record-api/src/capture.rs (G6-18)
struct CaptureRecord {
    image: ImageRef { name, sha256 }, sortie: SortieKey, seq: u32,
    trigger: TriggerSource,               // CameraFeedback | CompanionLog | ExifOnly
    time: CaptureTime { utc, source: TimeSource, sigma_ms: f32 },  // GnssPps | CompanionNtp | SystemTimeAnchor | ExifClock
    position: Option<Measured<GeoPoint3>>,  // 타원체고, sigma_h, sigma_v, fix: RtkFixed | RtkFloat | Gnss3d
    attitude: Option<Measured<Attitude>>,   // 기체와 짐벌, sigma_deg
    camera: CameraRef { part_id, revision, serial: Option<String>, calibration: CalibrationRef },
    exposure: Exposure { shutter_s, iso, aperture, focus_m },
    motion: Motion { speed_mps, est_blur_px },
    profile: CaptureProfileTag, plan_point: Option<PlanPointRef>,
    confidence: CaptureConfidence { pose: f32, time: f32, image: f32, overall: f32, reasons: Vec<ConfidenceReason> },
}

// capture-quality (G6-19). 저장소, HTTP, 운용 포트에 기대지 않는 순수 계산
enum AnalysisStage { Geometry, PreviewSfm { image_long_edge_px: u32, device: Device }, Predictor { model: PredictorId, image_long_edge_px: u32 } }
fn assess(records: &[CaptureRecord], sparse: Option<&SparseModel>, predicted: Option<&[CellPrediction]>,
          ground: &dyn GroundModel, targets: &CaptureTargets) -> QualityMap;
fn plan_reshoot(map: &QualityMap, ground: &dyn GroundModel, budget: &ReshootBudget, round: u16) -> ReshootRequest;
```

## 시험 체계

### 수준

- README의 검증 수준을 그대로 쓴다. PR의 **검증** 칸은 `모든 PR`, `계산`, `운용`, `안전·계약`, `화면` 중 해당하는 것과 시험 이름을 적는다. `모든 PR`은 적지 않아도 늘 돈다.
- 안전·계약 PR은 독립 검토 에이전트 하나가 diff를 읽은 기록이 PR에 있어야 합친다.

### 안전 불변식 시험

- 명세 부록 A는 `crates/ops-vehicle/tests/appendix_a.rs`와 `crates/ops-link/tests/appendix_a.rs`에 둔다. 함수 이름이 규칙 번호로 시작한다.
- 시험은 명세 부록의 **결정(2026-12-08)**을 고정한다. 옛 동작과 다른 곳은 A-3, A-6, A-10, A-15, A-17, A-22, A-24, A-25다.

| 규칙 | 시험 이름 | PR |
| --- | --- | --- |
| A-1 | `a01_disarm_blocked_when_airborne`, `a01_disarm_allowed_when_altitude_unknown` | G2-14 |
| A-2 | `a02_stale_armed_does_not_block_arm_disarm`, `a02_stale_airborne_still_blocks_disarm` | G2-14 |
| A-3 | `a03_airborne_only_verbs_rejected_on_ground` | G2-14 |
| A-4 | `a04_observation_verbs_rejected_when_basis_stale` | G2-14 |
| A-5 | `a05_land_here_rejects_stale_position`, `a05_land_here_arrival_3m_deadline`, `a05_land_here_cancelled_by_next_command` | G2-18 |
| A-6 | `a06_goto_clamped_5m_inside`, `a06_short_move_blocked`, `a06_fence_unknown`, `a06_outside_fence_ignored`, `a06_breach_hysteresis_3m`, `a06_path_crossing_keepout_rejected`, `a06_breached_vehicle_moves_only_outward` | G2-16 |
| A-7 | `a07_profile_unresolved_rejects_all_mode_verbs`, `a07_px4_goto_requires_home_amsl` | G2-14 |
| A-8 | `a08_ardupilot_takeoff_guided_only`, `a08_takeoff_rejected_when_disarmed` | G2-14 |
| A-9 | `a09_yaw_verbs_ardupilot_guided_only` | G2-14 |
| A-10 | `a10_motor_test_limits_and_disarmed`, `a10_motor_stop_unconditional` | G2-14 |
| A-11 | `a11_mission_start_rejected_when_disarmed`, `a11_ardupilot_start_sets_the_first_item_then_starts`, `a11_mission_start_refused_in_the_mission_mode`, `a11_px4_mission_start_needs_fresh_armed`, `a11_px4_start_sets_the_item_then_the_mission_mode` | G2-14 |
| A-12 | `a12_coordinate_commands_use_command_int_1e7` | G2-15 |
| A-13 | `a13_tracking_only_reported_component`, `a13_operator_gimbal_overrides_tracking` | G2-15 |
| A-14 | `a14_gimbal_angles_only_rates_nan` | G2-15 |
| A-15 | `a15_identity_conflict_blocks_all_sends` | G2-08 |
| A-16 | `a16_signed_link_rejects_until_fc_time_known` | G2-08 |
| A-17 | `a17_single_flight_command_param_mission` | G2-08 |
| A-18 | `a18_ack_key_includes_component_payload_strict` | G2-08 |
| A-19 | `a19_in_progress_counts_as_accepted` | G2-15 |
| A-20 | `a20_link_death_by_silence_only`, `a20_route_expires_per_vehicle` | G2-07 |
| A-21 | `a21_route_moves_only_dead_or_strictly_higher` | G2-08 |
| A-22 | `a22_pad_order_held_rejects_mission_start`, `a22_operator_command_releases_hold` | G2-18 |
| A-22 | `a22_client_cannot_set_source` | G2-15 |
| A-23 | `a23_ardupilot_arm_waits_log_yield_2s_then_revalidates` | G2-15 |
| A-24 | `a24_px4_codec_rejects_unverified`, `a24_ardupilot_codec_rejects_seq_gap_and_bad_home` | G2-10 |
| A-25 | `a25_beacon_port_never_sends`, `a25_discovered_switch_needs_15s_silence_3_beacons`, `a25_discovery_off_by_default`, `a25_first_add_needs_3_beacons` | G2-08 |
| A-25 | `a25_signed_vehicle_unsigned_beacon_dropped` | G5-13 |
| A-26 | `a26_emergency_verbs_never_blocked_airborne` | G2-14 |

- 명세 부록 B 규칙 자체는 `crates/ops-api/tests/appendix_b.rs`(`b_armed_blocks`, `b_unknown_blocks`, `b_stale_blocks`, `b_link_lost_blocks`, `b_airborne_keys_exception`, `b_ground_retrieval_policy_table`)에 둔다.
- 명세 부록 B 적용 위치는 `ops_api::GuardSite` enum 하나에 모두 적는다. `apps/simi-gcs/tests/appendix_b_sites.rs`가 enum의 모든 값에 시험이 하나씩 있는지와 실제 호출이 그 값을 넘기는지 본다(G5-30). 시험 이름은 `b_site_<site>`다.
- G2-06 뒤 새 위치는 그 위치를 부르는 PR이 `crates/ops-api/src/guard.rs`의 `guard_sites!`에 한 줄을 더하고 자기 `b_site_*` 시험을 둔다. 아래 표의 PR이 그 PR이다. 그 PR은 `guard.rs`를 **만든다**에 적는다.

| 위치(`GuardSite`) | 동작 | PR |
| --- | --- | --- |
| `FirstRunRestart`, `FirstRunReset`, `FixedEndpointRemove` | 거부 | G3-06 |
| `ListenerLostHold` | 종료 보류 | G3-07 |
| `LinkRemoveSoleRoute`, `OnboardFenceClear` | 읽기 전용, 경고와 재확인 | G2-09, G2-17 |
| `MissionSafetyPush` | 거부. 쓸 값이 있을 때만 판정하고, 걸리면 안전 설정이 있는 업로드 전체가 실패한다 | G4-22 |
| `Unpair`, `RegistryDelete` | 거부, 링크 끊김·본 적 없음은 확인 받기 | G5-07 |
| `ConfigPush` | 거부, `ai.`·`payload.camera.` 예외 | G5-12 |
| `ProfileFanOut`, `SigningStage`, `SigningEnforce`, `SigningRelax`, `SigningRotate` | 거부 | G5-13 |
| `SigningRotateResume` | 미룸 | G5-13 |
| `CompanionProvisioning` | 거부 | G5-14 |
| `ParamWrite`, `EscCalibration` | 거부 | G5-16 |
| `CalibrationStart`, `CalibrationRcApply`, `AutopilotReboot` | 거부 | G5-17 |
| `SetupWizardApply`, `BaselineApply` | 거부 | G5-18 |
| `AiProfileApply` | 거부, `ai.` 예외 | G5-25 |
| `AiActivate` | 보류(`armed_state_unknown` 포함). 내려받기와 준비는 위치를 지나지 않는다 | G5-26 |
| `Ota` | 거부, 다음 기체 차례마다 다시 판정 | G5-29 |
| `BackgroundDefer` | 미룸 | G6-01 |
| `FlightLogRetrieval` | `GroundRetrieval` 정책 | G6-02 |
| `SortieRelease` | `Maintenance` 정책. 해시 전, 해시 뒤, DELETE 바로 전에 판정 | G6-03 |
| `AssistantCardExecute` | 카드 안 각 요청의 위치를 그대로 지남 | G7-03 |
| `BackupRun`, `RestoreRestart` | 미룸, 거부 | G8-01, G8-03 |
| `ShellQuit`, `Upgrade` | 확인 받기, 거부 | G8-05, G8-06 |

- `SetupWizardReset`은 맞는 명세 기능이 없어 G3-07이 `guard.rs`에서 지운다. G3-07이 맞는 기능을 찾으면 지우지 않고 명세 부록 B에 그 기능을 적는다. 그때는 G5-18이 끝점과 `b_site_setup_wizard_reset`을 만든다(명세 부록 B 결정 2).
- 명세 부록 C는 `apps/simi-gcs/tests/appendix_c.rs`에 둔다. `c1_survey_camera_mismatch`, `c2_capture_unsupported`, `c3_capture_trigger_unreadable`, `c4_capture_trigger_unconfigured`, `c5_camera_unknown_does_not_block`(G5-30). C-6~C-9는 `c6_airspace_prohibited_refused`, `c6_airspace_permit_recorded`, `c6_airspace_unverified_needs_ack`, `c6_airspace_advisory_recorded`, `c7_terrain_unknown_refuses_never_zero`, `c7_home_unknown_refuses`, `c7_clearance_below_ceiling_refuses`, `c8_safety_readback_mismatch_fails_upload`, `c8_safety_push_skips_equal_values`, `c8_mission_not_sent_after_safety_failure`, `c8_link_loss_values_read_back`, `c9_altitude_above_limit_refused`, `c9_altitude_permit_recorded`, `c9_terrain_unknown_refuses_never_zero`(G4-09).

### 드론 계약 벡터

- `crates/simi-wire/vectors/`에 드론 저장소 파일을 바이트 그대로 둔다. `parity/pins.toml`의 `drone_commit`과 각 파일 sha256을 적고, CI의 `vectors-sync` 작업이 그 커밋의 파일과 sha256을 비교한다(G1-01).
- golden 시험은 벡터의 모든 항목을 돈다. 하나라도 어긋나면 실패다. 허용오차는 없다.
- 실제 컨테이너 확인은 `parity/sitl`의 `dx-sky_drone` compose로 한다(G1-05, G5-32).

### Python fixture

- `parity/fixtures/dump/<영역>.py`가 `parity/pins.toml`의 `old_gcs_commit`으로 옛 코드를 import해 입력과 출력을 `parity/fixtures/<영역>/<이름>.json`으로 쓴다. Rust 시험은 이 JSON을 읽고 허용오차로 비교한다.
- 허용오차는 fixture 파일 머리의 `tolerance`가 정한다. 좌표 1 mm, 고도 1 cm, 판정 섹션 값 1e-6 상대 오차가 기본이다.
- fixture는 쓰는 PR이 덤프 스크립트와 함께 만든다. G0-05는 도구와 첫 묶음(TM 쌍, 펜스 클램프)만 만든다.

### SITL 하네스와 시나리오

- `parity/sitl/`이 시뮬 기체를 띄운다. GCS 단계에서 `simi-dev`는 쓰지 않는다.

| 스택 | 띄우는 것 | 쓰임 |
| --- | --- | --- |
| `px4-companion` | `dx-sky_drone/docker-compose-sitl.yml`(PX4 SIH + mavp2p + 동반 컨테이너 전부) | 페어링, 설정 Push, collect, AI, 소티, OTA |
| `ardupilot` | ArduCopter SITL + mavp2p, TCP 5760 | goto, land_here, 임무, 펜스, 설정 마법사 |
| `px4` | PX4 SITL, 5761 | PX4 임무·재개, 모드 |
| `swarm` | 한 링크에 sysid 11·12·13 | 다기체, sysid 충돌, 패드 순서 |
| `video` | `dx-sky_drone/dev/video/docker-compose.yml`의 시험 RTSP 원천 | 영상 제어면 |

- 관찰자(`parity/observer`)는 Python pymavlink로 mavp2p에 따로 붙는다. 우리 `simi-mavlink`와 코드를 나누지 않는다. 묻는 것은 위치, 모드, armed, FC에 올라간 임무·펜스 항목, 파라미터 값이다.
- 시나리오(`parity/e2e/scenarios/*.py`)는 새 API를 HTTP·WS로 몰고 판정은 관찰자로 한다. 실행기는 JUnit XML을 쓰고 skip이 하나라도 있으면 종료 코드 1이다. 전제가 없으면(도커 없음, 포트 없음) 사유를 적고 실패한다.

### 오류 의미 표와 기능 표

- `parity/error_semantics/table.tsv`는 옛 `COMMAND_ERR_STATUS`와 `api_error(...)` 호출에서 뽑은 `(situation_id, old_code, old_status, area, source)` 표다(G0-06). 각 영역 오류 enum의 `situations()` 합이 표를 다 덮는지 `apps/simi-gcs/tests/error_semantics.rs::error_semantics_covered`가 본다. 코드 이름은 달라도 된다. Studio 기능, `폐기` 기능, 명세가 없앤 연산의 오류 상황은 시험의 처분 목록(`apps/simi-gcs/tests/error_semantics/dispositions.rs`)에 적고 검사기가 그 명세 줄을 확인한다. 2026-12-28
- `parity/feature_map/*.tsv`의 옛 연산 342개 대응표에 `new_operation`과 `pr` 칸을 더한다. 기능을 덮는 PR이 자기 칸을 채우고, `check_feature_map.py --new`가 단계 끝에 빈 칸을 실패로 만든다.

### CI

| 작업 | 실행 환경 | 언제 |
| --- | --- | --- |
| `rust` | Windows, Ubuntu | 모든 PR. fmt, clippy `-D warnings`, test |
| `web` | Windows, Ubuntu | 모든 PR. tsc, eslint, vitest, build |
| `graph`, `gen-drift`, `plan-coverage`, `vectors-sync` | Ubuntu | 모든 PR |
| `sitl-e2e` | Ubuntu(도커) | ops·fleet·records·apps를 고친 PR과 매일 밤 전체 |
| `windows-only` | Windows | 시리얼, 서비스, Job Object, named pipe, 설치기 시험 |

## 화면 앱 구조

- 앱 하나(`web/apps/gcs`)를 `/gcs/` 아래에 둔다. 서버가 정적 파일을 내고 같은 출처 쿠키 하나로 인증한다.
- 경로:

| 경로 | 화면 | 처음 만드는 PR |
| --- | --- | --- |
| `/gcs/login` | 로그인, 첫 관리자, 가입, 비밀번호 변경 필수 | G2-20 |
| `/gcs/setup` | 첫 실행 마법사 | G3-06 |
| `/gcs/ops` | 운용 지도, 기체 목록, 인스펙터, 명령 콘솔, 영상 카드 | G2-21 |
| `/gcs/plan`, `/gcs/plan/:key` | 계획 | G4-13 |
| `/gcs/review`, `/gcs/review/:deviceId/:sortieId` | 검토 | G6-07 |
| `/gcs/vehicles`, `/gcs/vehicles/:sysid/:tab` | 기체 관리, 기체 설정 | G5-04 |
| `/gcs/ai/:section` | AI 작업 공간 | G5-21 |
| `?settings=<section>` | 설정 창(어느 경로 위에서나 연다) | G3-04 |

- 상태. 서버 값은 TanStack Query, 화면 상태는 zustand. 스트림 스냅샷은 store 하나가 받고 화면은 selector로 읽는다.
- 생성 클라이언트. `cargo xtask gen`이 영역별 OpenAPI를 `openapi-typescript`로 `@simi/api-*`에 쓴다. 손으로 고치지 않는다. 오류는 영역 enum의 판별 유니언 타입이다.
- WS 클라이언트(`@simi/api-gcs/stream`). 재연결 0.5 s에서 5 s까지 배로, 4401이면 로그아웃, 4403이면 비밀번호 변경 화면. 5 s 동안 프레임이 없으면 "GCS 연결 끊김"을 화면이 판정한다. 화면이 판정하는 유일한 상태다.
- 옮길 디자인 시스템 부품(옛 `frontend/src/shared/ui`, `app`, `map`, `scene3d`에서 시험째): `button`, `dialog`, `alert-dialog`, `select`, `option_select`, `checkbox`, `input`, `number_input`, `label`, `popover`, `table`, `chip`, `key_value_row`, `command_block`, `step_frame`, `step_progress`, `resizable_card_handles`, `use_draggable_dialog`, `motion_tokens`, `InlineNotice`, `ErrorBoundary`, `toast_queue`, `readable_ink`, `time_text`, `reduced_motion`. 지도는 `create_map`, `coordinate_transform`, `marker_interpolation`, `map_tile_layer`, `use_basemap_layer`, `BasemapNotice`, `BasemapPicker`, `MapZoomControls`, `MapAnchoredOverlay`, `overlay_host`, `geometry_anchor`, `StartLocationModal`, `tile_estimate`. 3D는 `scene3d/` 전부.
- 옮기지 않는 것: 화면에 있던 판정 사본(`stale_policy`, `active_alerts`, `vehicle_command_preconditions`, `mission_command_validation`, `plan_upload`), 손으로 베낀 wire 타입, localStorage 토큰.
- i18n. `@simi/i18n`의 ko·en 카탈로그. 오류 코드·경보 코드·검사 코드마다 문구가 있는지 `Record<Code, MessageKey>` 타입으로 빌드가 본다. 서버는 문장을 보내지 않는다.
- IA 승인 관문. G0-09의 화면 구성안을 사용자가 승인하기 전에는 G2-20 이후 화면 PR을 합치지 않는다.

## 새 제품

- 기존 Python GCS의 설치본과 사용자가 없다. 이관기, 교체 단계, 옛 GCS와의 공존은 이 계획에 없다.

## Studio가 기대는 것

- Studio 계획은 아래 PR이 합쳐진 태그를 전제로 한다.

| 기대는 것 | GCS 쪽에서 하는 일 | PR |
| --- | --- | --- |
| 공용 기반 crate | `simi-wire`, `simi-identity` | G1-01, G1-04 |
| 공용 기반 crate | `simi-store`, `simi-http`, `simi-mavlink`, `simi-geo` | G2-01, G2-02, G2-05, G2-16 |
| 계정과 로그인 | `accounts`, `@simi/auth` | G2-03, G2-20 |
| 화면 패키지 | `ui`, `map`, `scene3d`, `i18n`, `auth` 원천을 태그 커밋의 `web/packages/`에 둔다. Studio는 submodule로 쓴다 | G0-07, G0-08, G2-20 |
| 독립 관찰자 | `parity/observer`를 태그 커밋에 둔다 | G0-04 |
| 수직 datum 계약 | `simi-geo::datum`(수평 CRS, 수직 datum, 고도 기준) | G2-16 |
| 지형 래스터 읽기 | `simi-geo::raster`(GeoTIFF, GeoKey, 격자 표본). W1 바탕의 VWorld 건물 조회는 Studio `world`가 맡는다. GCS도 월드 캡처 고리 계획에 쓰려고 V-World 건물 층을 받는다(G4-20) | G4-05 |
| 설계의 파라미터 제안 적용 | 제안 파일을 현재 FC 값과 나란히 보이고 고른 것만 쓴다 | G5-18 |
| Universal World Package 형식 | `world-api` UWP 판 1 정의, `CaptureTargets`, GCS `Gcs` 프로필 들여오기 | G4-06 |
| 재촬영 요청 형식과 승인 경로 | `world-api::reshoot`, 형식 시험 파일, 8443 `studio-link` 재촬영 요청 받기, GCS 안전 검사와 운용자 승인 | G4-34 |
| 사진별 촬영 기록 | `record-api::CaptureRecord`, 아카이브의 `captures.jsonl`과 `calibration/*.json` | G6-18 |
| 착륙 뒤 품질 분석 | `capture-quality` crate(`assess`, `plan_reshoot`, COLMAP 희소 모델 읽기, `preview@1.toml`) | G6-19 |
| 품질 예측기 | `simi-predictor` 보조 실행 파일과 OpenFlyScan Pi3X ONNX 모델 | G6-21 |
| 월드 캡처 촬영 명세 | 촬영 품질 보고와 `CaptureManifest`가 업로드 기록을 거쳐 소티 아카이브에 실림 | G4-08, G4-23 |
| 비행 전 리허설 | `sim-api::rehearsal` 요청·결과 형식, GCS의 요청과 기록 | G4-27 |
| 카탈로그 스냅샷 형식 | `catalog-api::CatalogSnapshot`, GCS 들여오기 | G5-02 |
| `VehicleDesign` 형식 | `design-api` 정의, GCS 들여오기·연결 | G5-10 |
| 서비스 토큰 | 발급·폐기, `sim_attach` 범위 | G5-19 |
| 두 PC 짝짓기 | 10자 Crockford base32 코드, mDNS 광고, 인증서 고정, 연결 점검(GCS PC 네트워크 프로필 보고 포함), 시계 왕복 | G5-19 |
| 시뮬 기체 붙이기 | `sim-api` 연산 전부(sysid, 링크, 동반 페어링, 시뮬 카메라, 영상 시작, relay 경로, 정리) | G5-20 |
| 시뮬 영상 경로 | relay 경로를 MediaMTX에 반영 | G6-14 |
| 비행 기록 | `record-api` 아카이브 형식, 내보내기 | G6-11 |
| 모델 파일 | 올린 모델 파일과 sha256, 파일 내려받기 | G5-21, G5-23 |
| 모델 검증 기록 | `record-api` 검증 기록 형식, GCS 승인 화면 들여오기 | G5-22 |
| 드론 SW 번들 검사 | release digest와 서명 검사 함수 | G1-02, G5-29 |
| 시뮬 컴패니언 이미지 | GCS 라이브러리에서 받지 않는다. Studio가 받는다 | G5-29 |

## 계획에서 정한 것

- 명세가 열어 둔 것 중 이 계획이 정한 것이다. 바꾸려면 해당 PR 전에 정한다.
  1. 세션은 HttpOnly·SameSite=Strict 쿠키 하나다(명세 결정 7). 모델 패키지 내려받기는 세션 GET 하나로 끝내고 티켓 장부를 없앤다(G5-23). 소티 파일 재생 티켓은 명세대로 남긴다(G6-07).
  2. 파라미터 쓰기는 시동 중이거나 모르면 막는다. 비행 중 튜닝 허용 목록은 만들지 않는다(명세 결정 1, G5-16).
  3. 비행 중 임무 업로드와 지우기를 서버가 막는다(명세 결정 2, G4-09, G4-11).
  4. 기록 받기의 시동 판정 예외 두 개는 `GuardPolicy::GroundRetrieval`로 지금 동작을 보존한다. 남길지는 G6 끝 시연 때 사용자가 정한다(명세 결정 3, G6-02).
  5. 운용자도 기록을 받는다(명세 결정 4, G6-02).
  6. GCS는 카탈로그를 읽고 스냅샷을 들여오기만 한다. 첫 카탈로그는 옛 저장소의 부품 데이터(JSON 12, webp 168)를 바이너리에 넣는다. 현장 부품 등록은 만들지 않는다(명세 결정 5, G5-01).
  7. GCS 도우미의 시뮬 시작·정지 카드는 없다(명세 결정 6, G7-03).
  8. 복원 뒤 재시작은 `ArmedGuard`를 지난다(명세 결정 8, G8-03).
  9. 제품 사이 API는 HTTP 8000이 아니라 TLS 전용 8443 리스너로 연다. GCS 신원 인증서(Ed25519)를 Studio가 고정하려면 TLS가 필요하기 때문이다. 이 리스너는 `sim`·`studio-link` 연산만 받는다(G5-19).
  10. 앱 WS는 `/api/gcs/v1/stream` 하나다. 영역마다 이벤트 enum을 두고 조립 코드가 합친다. 채널과 탐지는 기체별 WS로 따로 둔다(G2-13).
  11. 비행 기록과 모델 검증 기록 파일 형식은 `record-api` crate에 둔다. Studio 검증이 실시간 운용 인터페이스(`ops-api`)에 기대지 않게 하려는 것이다(G6-11).
  12. 모델은 회사가 사내에서 시험한 뒤에만 올린다(사용자 결정, 2026-12-08). GCS는 모델을 검사하지도 실행하지도 않는다. 확장자와 앞 바이트로 형식만 가리고, ONNX의 입출력과 opset은 서버 안에서 순수 Rust protobuf 읽기로 보여 준다. 설치본에 Python이 없어야 하기 때문이다(G5-21).
  13. GLO-30 온라인 지형 폴백은 남기고 설정으로 끈다. 시도 상한은 3 s다(G4-05).
  14. MediaMTX는 `simi-gcs`의 자식 프로세스다(사용자 결정, G6-13).
  15. P2 기능도 모두 이 계획 안에서 만든다. 끝 정의가 부록 A 전부이기 때문이다.
  16. 고도 펜스(OPS-15의 P2 항목)와 기체별 다른 카메라 자동 측량(MIS-12의 P2 항목)은 명세가 미룬 하위 항목이라 만들지 않는다.
  17. SITL e2e는 Ubuntu에서만 돈다. Windows 고유 동작은 `windows-only` 작업과 G8 설치 확인이 맡는다.
  18. 옛 판 PG 스키마와 옛 저장 임무 2판 문서 들여오기는 만들지 않는다. 기존 사용자가 없다. 저장 임무 JSON v1 파일 가져오기(MIS-21)만 남긴다.
  19. 명세 부록 A·B·C의 옛 동작과 계획이 다르던 14곳은 사용자가 맡겨 조정자가 안전을 먼저 두고 정했다(2026-12-08). 규칙은 각 부록의 **결정(2026-12-08)**에 있고 아래 PR 칸은 그 결정을 따른다.
  20. 기체는 멀티로터만 받는다(사용자, 2026-12-09). 고정익, VTOL, 헬리콥터는 `Profile::Unsupported`이고 명령과 업로드를 거부한다. 이미 합쳐진 `VehicleClass`와 ArduPlane 모드 표는 G4-18이 지운다.
  21. 주 사업은 셋이다(사용자, 2026-12-09). sim-to-real 월드를 만드는 3D 촬영(G4-08, G4-23), 순찰(G4-24, G4-25, G6-16), 측량(G4-03, G4-04)이다. 3D 촬영은 Studio 월드 흐름(G4-08 → 소티 아카이브 → Studio 재구성 → G4-06)의 일부라 G4-08을 넓히고 따로 사진측량 기능을 두지 않는다.
  22. 지형·AMSL 고도는 GCS가 home 상대 고도로 펼쳐 올린다. 기체의 지형 프레임은 쓰지 않는다. 수직 datum은 지형 원천과 같은 EGM2008이고 기체 AMSL은 계산에 넣지 않는다(G4-19).
  23. 공역 자료는 V-World 2D 데이터 API의 비행 제한 층이다. 막는 층 넷에 걸리면 비행 승인 번호 없이 올리지 않는다. 자료가 없거나 오래됐으면 운용자의 명시적 확인 없이 올리지 않는다. 승인 번호와 확인은 운용자 누구나 넣고(관리자 아님) 감사와 업로드 기록에 남는다(사용자 결정 2026-12-09, G4-20, G4-21).
  24. 임무 안전 설정은 업로드와 함께 쓰고 다시 읽어 대조한다. 쓸 값이 있는 업로드는 시동만 걸린 지상 기체도 막는다(`MissionSafetyPush`, G4-22). GCS 링크 손실 동작은 운용자가 기체마다 고른다(`rtl`, `land`, `continue`, `off`, `keep_vehicle`). RC가 끊기면 언제나 RTL이다(조정자 결정 2026-12-10 C1). GCS는 Simi가 올리고 대조한 기체에서만 임무를 시작한다.
  25. 지형 추종, 공역, 안전 설정은 업로드 PR(G4-09)보다 먼저 합쳐진다. 업로드는 이 셋 없이 나가지 않는다.
  26. 순찰 예약 실행은 명세에 없어 만들지 않는다. 운용자가 순찰을 시작한다.
  27. 임무 고도에 코드로 고정한 상한이 없다(사용자 결정 2026-12-09. 고객 항우연은 고고도 승인을 받을 수 있다). 상한은 설정 값(기본 지면 위 150 m)이다. 넘으려면 승인 번호가 있어야 하고, 번호는 운용자 누구나 넣으며 감사 기록에 남는다. 공역 차단 풀기와 같은 규칙이다(G4-36, 명세 부록 C-9).
  28. 월드 엔진(사용자 승인 2026-12-09). 장면은 한 번 재구성하고 모든 출력은 UWP(G4-06)만 읽는다. 착륙 뒤 분석은 현장 GCS가 같은 방문 안에 한다(G6-18~G6-20). 분석 코드는 `capture-quality` 하나이고 Studio도 같은 crate를 쓴다. 비행할 수 있는 재촬영 임무는 G4-34만 만든다. 모든 재촬영은 업로드와 같은 안전 검사와 운용자 승인을 지나고, 자동 업로드 경로는 없다.
  29. 라이선스는 엔진을 들이는 관문이 아니다(사용자 2026-12-09). 고객은 항우연이고 납품 전에 검토한다. 엔진과 가중치의 라이선스는 UWP `licenses`와 출처에 정보로 싣는다.
  30. 설치본은 현장 분석용 COLMAP 4.x 실행 파일(CUDA 판과 CPU 판), ONNX Runtime, `simi-predictor`를 싣는다. Python은 여전히 없다. 12의 "모델을 실행하지 않는다"는 기체에 올리는 AI 모델 이야기이고, 예측기는 GCS 자신의 분석 도구다(G6-21, G8-04).

## G0. 기반 도구

- **목표.** 첫 기능 PR이 시작되는 날 시험·생성·검사 도구가 이미 돈다.
- **끝 조건.**
  - 빈 workspace에서 `rust`, `web`, `graph`, `gen-drift`, `plan-coverage` 작업이 Windows·Ubuntu에서 통과한다.
  - `parity/sitl up ardupilot`, `up px4-companion`, `up swarm`이 뜨고 관찰자가 HEARTBEAT·위치를 읽는다. 시나리오 실행기가 skip을 실패로 낸다.
  - 화면 구성안을 사용자가 승인했다.
- **만드는 것.** workspace, `xtask`, `parity/` 도구, `web/` monorepo, `@simi/ui`, `@simi/map`, `@simi/scene3d`, `@simi/i18n`. crate는 아직 없다.
- **위험.** SITL 하네스가 CI 도커에서 느리거나 불안정하면 G2부터 모든 운용 PR이 막힌다. 그래서 G0에서 띄우고 매일 밤 돌린다.

#### G0-01 아키텍처 문서를 순서 변경에 맞춘다
- **기능.** 없음(부록 B)
- **의존.** 없음
- **만든다.** `docs/architecture.md`
  - 단계 2~7의 시뮬 기체 문장을 고친다. GCS 단계의 시뮬 기체는 `parity/sitl`이 `dx-sky_drone` compose로 띄운다. `simi-dev`는 Studio 저장소 S0에서 생긴다.
  - MediaMTX 열린 질문을 닫는다. `simi-gcs`의 자식 프로세스로 Job Object 아래 감독한다. 설정은 Rust가 만들고 판은 `deploy/windows/mediamtx.version`에 고정한다. `webrtcAllowOrigins`는 GCS 출처 하나다(옛 설정은 `["*"]`). HTTP 인증 훅은 남긴다.
  - 단계 표 머리에 `docs/plan/`이 실제 순서라고 적는다. 옛 단계 9(설치기)는 G8이 대신한다.
  - 설계 문서에 남은 데이터 이관 문장이 있으면 지운다.
- **검증.** 문서 PR. 검토자가 README 순서 절과 어긋나는 문장이 없는지 읽는다.
- **끝.** 아키텍처 문서와 이 계획 사이에 시뮬 기체 출처, MediaMTX 형태, 단계 표가 같다.

#### G0-02 Cargo workspace와 CI 골격
- **기능.** 없음(부록 B)
- **의존.** 없음
- **만든다.** `Cargo.toml`(workspace, `[workspace.lints]`에 `unsafe_code = "forbid"`, clippy pedantic 일부), `rust-toolchain.toml`, `xtask/`(빈 하위 명령 `gen`, `graph`), `.github/workflows/ci.yml`의 `rust`·`web` 작업(Windows·Ubuntu), `deny.toml`(cargo-deny 라이선스. GPL 거부).
- **검증.** 모든 PR. `cargo deny check`가 CI에서 돈다.
- **끝.** 빈 crate 하나를 넣었다 빼는 PR에서 두 운영체제 작업이 녹색이다.

#### G0-03 crate 그래프 검사와 계획 덮기 검사
- **기능.** 없음(부록 B)
- **의존.** G0-02
- **만든다.** `parity/crate_graph.toml`(이 문서 저장소 레이아웃 표의 의존 칸을 그대로 옮긴다), `xtask/src/graph.rs`(`cargo metadata`로 실제 의존을 읽어 표 밖 화살표를 실패로 낸다. dev-dependency는 따로 허용 칸), CI `graph`·`plan-coverage`·`gen-drift` 작업.
- **검증.** `graph_rejects_unlisted_edge`, `graph_allows_dev_dependency_fixture` 시험. 일부러 `ops-vehicle → fleet-registry`를 넣은 가짜 workspace가 실패한다.
- **끝.** 이후 crate를 만드는 PR은 표 한 줄을 함께 고친다.

#### G0-04 SITL 하네스, 관찰자, 시나리오 실행기
- **기능.** 없음(부록 B)
- **의존.** G0-02
- **만든다.**
  - `parity/sitl/stacks/*.toml`(스택 5개. 이미지와 판은 `parity/pins.toml`. 허용 이미지는 `orthuk/ardupilot-sitl`, PX4 SITL, `bluenviron/mavp2p`, `dx-sky_drone` compose의 이미지), `parity/sitl/cli.py`(`up`, `down`, `status`. 포트 충돌을 사유와 함께 실패로 낸다).
  - `parity/observer/observer.py`(pymavlink. mavp2p의 별도 출구에 붙는다. `position(sysid)`, `mode`, `armed`, `mission_items`, `fence_items`, `param(name)`. 옛 하네스 기한을 쓴다. HEARTBEAT 60 s, GPS 180 s, ARM 120 s, TAKEOFF 90 s, LAND 240 s).
  - `parity/e2e/runner.py`(pytest 감싸기. JUnit XML. skip·xfail 하나라도 있으면 종료 코드 1), 시나리오 `harness_smoke.py`(세 스택이 뜨고 관찰자가 sysid 1·11·12·13의 HEARTBEAT를 본다).
  - CI `sitl-e2e` 작업(Ubuntu, 도커, 매일 밤 전체).
- **검증.** `harness_smoke`가 CI에서 통과한다. 도커를 끈 실행이 실패(skip 아님)로 끝나는지 `runner_fails_on_skip` 시험이 본다.
- **끝.** 운용 PR이 시나리오 파일 하나만 더해 e2e를 쓸 수 있다.

#### G0-05 Python fixture 도구
- **기능.** 없음(부록 B)
- **의존.** G0-02
- **만든다.** `parity/fixtures/dump/common.py`(`old_gcs_commit` 체크아웃의 `backend`를 import 경로에 넣는다. 결과 JSON 머리에 `source`, `commit`, `tolerance`), 첫 묶음 `dump/geo.py`(4326↔5179 점 2000쌍, 펜스 클램프 300건) → `parity/fixtures/geo/*.json`, `parity/fixtures/README.md`(새 fixture를 더하는 법).
- **검증.** 덤프를 두 번 돌려 바이트가 같다(`dump_is_deterministic`).
- **끝.** G2-16이 이 JSON을 읽어 비교할 수 있다.

#### G0-06 오류 의미 표
- **기능.** 없음(부록 B)
- **의존.** G0-02
- **만든다.** `parity/error_semantics/extract.py`(옛 `COMMAND_ERR_STATUS`, `api_error(` 호출, `HTTPException(` 호출을 AST로 모은다), `parity/error_semantics/table.tsv`(`situation_id`, `old_code`, `old_status`, `area`, `source`). `situation_id`는 사람이 붙인 안정 이름이다.
- **검증.** 추출을 다시 돌려 표와 차이가 없다(`table_is_current`).
- **끝.** 영역 오류 enum이 `situations()`로 가리킬 이름이 모두 있다.

#### G0-07 web monorepo와 `@simi/ui`, `@simi/i18n`
- **기능.** 없음(부록 B)
- **의존.** G0-02
- **만든다.** `web/pnpm-workspace.yaml`, `web/apps/gcs`(Vite, React 18, react-router 7, TanStack Query 5, zustand 5, Tailwind 4. 빈 셸), `web/packages/ui`(화면 앱 구조 절의 부품을 옛 시험과 함께 옮긴다. 토큰은 `tokens.css` 하나), `web/packages/i18n`(ko·en, `t(key, params)`, 키 누락을 tsc가 잡는 `MessageKey` 타입), 패키지 원천은 태그 커밋의 `web/packages/`에 그대로 둔다. Studio는 이 저장소를 git submodule로 붙여 pnpm workspace에 넣는다(Studio 계획 S0-01). 묶음을 따로 내지 않는다.
- **검증.** 화면. 옮긴 부품의 vitest 시험이 그대로 통과한다.
- **끝.** `pnpm -r build`와 `pnpm -r test`가 두 운영체제에서 통과한다.

#### G0-08 `@simi/map`과 `@simi/scene3d`
- **기능.** 없음(부록 B)
- **의존.** G0-07
- **만든다.** `web/packages/map`(OpenLayers 10. 화면 앱 구조 절의 지도 부품. 배경지도 URL은 인자로 받는다), `web/packages/scene3d`(three 0.187. 옛 `scene3d/` 전부).
- **검증.** 화면. 옛 `coordinate_transform`, `marker_interpolation`, `tile_estimate`, `terrain_grid_mesh` 시험이 통과한다.
- **끝.** 두 패키지를 앱이 import해 빈 지도와 빈 장면을 띄운다.

#### G0-09 화면 구성안과 승인
- **기능.** 없음(부록 B)
- **의존.** G0-07
- **만든다.** `docs/ia.md`(화면 앱 구조 절의 경로 표, 각 화면의 영역 배치, 설정 절 12개, 운용 화면의 비상 조작 위치와 단축키 HOLD·RTL), `web/apps/gcs/src/routes/`의 빈 경로와 자리표시 화면.
- **검증.** 화면. 사용자 승인 기록을 PR에 남긴다. Impeccable 검토를 붙인다.
- **끝.** 사용자가 구성안을 승인했다.

## G1. 드론 계약

- **목표.** 지금 `dx-sky_drone`과 바이트 단위로 같은 말을 하는 Rust 계약 crate 두 개.
- **끝 조건.**
  - `simi-wire`·`simi-identity`가 드론 저장소 벡터 5개 파일과 GCS 쪽 벡터를 모두 통과한다.
  - `parity/e2e/scenarios/g1_handshake.py`가 `px4-companion` 스택의 실제 에이전트와 페어링 핸드셰이크, 서명 요청 하나, 응답 서명 검증, pin TLS 연결을 한다.
  - 태그 `v0.1.0`을 낸다. Studio가 처음 가져올 수 있다.
- **만드는 것.** `simi-wire`, `simi-identity`. 화면은 없다.
- **위험.** 정규 JSON의 float 표기(Python repr)와 비ASCII 처리. `serde_jcs`는 쓰지 않는다. 벡터가 이 위험을 바로 잡는다.

#### G1-01 `simi-wire` 정규 JSON과 벡터 동기화
- **기능.** 없음(부록 B)
- **의존.** G0-03
- **만든다.** `crates/simi-wire/src/canonical.rs`(`to_canonical(&serde_json::Value) -> Result<String, CanonicalError>`. 키 정렬, 구분자 `,` `:`, `ensure_ascii=False`, NaN·Inf 거부, float는 Python repr 규칙. `ContentHash::of(&T)`), `src/jcs.rs`(RFC 8785. 임무 payload 해시 전용), `crates/simi-wire/vectors/`(드론 저장소 5개 파일과 GCS 쪽 3개 파일, 바이트 그대로), `parity/pins.toml`의 `drone_commit`·`old_gcs_commit`과 sha256, CI `vectors-sync`.
- **검증.** 안전·계약. `canonical_matches_python_vectors`(contract-vectors의 정규화 항목 전부), `float_repr_matches_python`(1e16, 0.1, -0.0, 5e-324 등 Python이 만든 2000개), `nan_rejected`, `jcs_mission_payload_hash`.
- **끝.** 벡터 파일 sha256이 고정 커밋과 같고 정규화 항목 전부가 바이트 단위로 같다.

#### G1-02 장치 서명 메시지, 설정 digest, 계약 판, release digest
- **기능.** 없음(부록 B)
- **의존.** G1-01
- **만든다.** `simi-wire/src/signing.rs`(9줄 정규 문자열 `dxsky-v1`, device_id, METHOD, raw_path, raw_query, 소문자 content-type, timestamp, nonce, sha256(body). 요청 서명·응답 서명 검증. 응답 서명은 오류 응답도 덮고 파싱 전에 검사), `src/config_digest.rs`(pydantic dump 모양을 따르는 `ConfigDigest::of(&DesiredConfig)`), `src/contract.rs`(`ContractVersion`, 호환 판정), `src/release.rs`(release digest, bundle 바이트 검사, 서명 검사 함수 `verify_release(bundle, trusted_keys)`), `src/beacon.rs`(비컨 파싱).
- **검증.** 안전·계약. `signing_vectors`, `response_signature_checked_before_parse`, `config_digest_vectors`, `release_bundle_bytes`, `beacon_vectors`.
- **끝.** contract-vectors.json과 release bundle 바이트 시험의 모든 항목이 통과한다.

#### G1-03 소티 계약, collect·탐지 파서
- **기능.** 없음(부록 B)
- **의존.** G1-01
- **만든다.** `simi-wire/src/sortie.rs`(소티 목록·메타데이터 타입, 16 MiB 목록 상한), `src/collect.rs`(collect 파일과 live 프레임 파서. `vectors-collect.json`, `vectors-collect-live.json`), `src/detection.rs`(탐지 프레임), `src/ai.rs`(AI 계약 타입. `vectors-ai.json`), `src/geo_vectors.rs`(`vectors-geo.json`).
- **검증.** 안전·계약. `collect_vectors`, `collect_live_vectors`, `ai_vectors`, `geo_vectors`, `sortie_listing_cap_16mib`.
- **끝.** 남은 드론 벡터 파일 전부가 통과한다.

#### G1-04 `simi-identity` 키, scrypt 페어링, 봉투 암호화
- **기능.** 없음(부록 B)
- **의존.** G1-02
- **만든다.** `crates/simi-identity/src/key.rs`(`GcsIdentity` Ed25519. 파일은 `O_EXCL`로 처음 한 번만 만든다), `src/pairing.rs`(scrypt log2N 15, r 8, p 1, 32 바이트. 10자 Crockford base32 페어링 코드에서 키 유도(계약 벡터 `pairing_code_length` 10)), `src/envelope.rs`(X25519 → HKDF-SHA256 → AES-256-GCM, `seal`/`open`).
- **검증.** 안전·계약. `pairing_vectors`, `envelope_vectors`, `identity_file_created_once`.
- **끝.** 계약 벡터의 페어링·봉투 항목 전부가 통과한다.

#### G1-05 자체서명 인증서와 pin TLS, 실제 에이전트 핸드셰이크
- **기능.** 없음(부록 B)
- **의존.** G1-04, G0-04
- **만든다.** `simi-identity/src/cert.rs`(GCS 키로 서명한 자체서명 인증서. 옛 DER과 바이트 단위로 같게 TBS를 손으로 쓴다), `src/pin.rs`(rustls `ServerCertVerifier` 구현 `PinVerifier { fingerprint }`. CA 검증 없음, 지문만), `parity/e2e/scenarios/g1_handshake.py`와 이를 부르는 `simi-identity/examples/handshake.rs`.
- **검증.** 안전·계약. `cert_der_matches_vector`, `pin_rejects_other_cert`, 운용 시나리오 `g1_handshake`.
- **끝.** 실제 에이전트 컨테이너와 페어링하고 서명 GET `/health`의 응답 서명을 검증한다.

## G2. 실시간 운용

- **목표.** 로그인한 운용자가 새 화면에서 SITL 기체 여러 대를 보고, 명세 부록 A를 지키는 명령을 보내고, 펜스를 쓴다.
- **끝 조건.**
  - 명세 부록 A의 시험 26개 규칙 전부가 통과한다.
  - 옛 e2e를 옮긴 시나리오(goto, land_here, 다기체 링크, sysid 충돌, 펜스 왕복)가 skip 0으로 통과한다.
  - 2 Hz 스냅샷이 기체 10대에서 프레임당 5 ms 안에 만들어진다(`bench_frame_10_vehicles`).
  - 시연. 로그인 → 운용 지도 → 이륙·goto·land_here·RTL → 펜스 침범 경보 화면 녹화.
- **만드는 것.** `simi-store`, `simi-http`, `accounts`, `simi-mavlink`, `ops-api`, `ops-link`, `ops-vehicle`, `ops-records`(사건 기록기), `simi-geo`, `apps/simi-gcs` 골격. 화면은 로그인, 운용 지도, 기체 목록·인스펙터, 명령 콘솔, 경보·준비·메시지 로그, 펜스.
- **위험.** 경로 선택과 ACK 상관이 틀리면 명령이 엉뚱한 기체·구성요소로 간다. G2-08을 먼저 끝내고 독립 검토를 붙인다. actor 안에서 막히는 일(DB 쓰기, 파일)이 있으면 2 Hz가 무너진다. actor는 I/O를 하지 않고 writer actor에 보낸다.

#### G2-01 `simi-store` 저장소
- **기능.** 없음(부록 B)
- **의존.** G0-03
- **만든다.** `crates/simi-store/src/`
  - `Store::open(path) -> Result<Store, StoreError>`. WAL, `busy_timeout` 5 s, 파일 락 `var/gcs.lock`(두 번째 GCS는 `StoreError::AlreadyRunning { pid }`).
  - `Writer` actor 하나(`write(|tx| ..) -> oneshot`, `Durability::Critical`이면 그 트랜잭션만 `synchronous=FULL`), `Readers` pool 4개.
  - `migrate.rs`(`migrations/NNNN_name.sql`을 crate별로 모아 순서대로. `schema_migrations` 표).
  - `snapshot.rs`(`vacuum_into(dest)`).
- **검증.** `second_instance_refused`, `critical_write_survives_kill`(자식 프로세스를 쓰기 직후 죽이고 다시 연다), `migrations_apply_once`, `vacuum_into_opens`.
- **끝.** 다른 crate가 자기 `migrations/`만 두고 `Store`를 받아 쓴다.

#### G2-02 `simi-http` 라우트 등록, 오류, 감사
- **기능.** 없음(부록 B)
- **의존.** G2-01, G0-06
- **만든다.** `crates/simi-http/src/`
  - `route.rs`. method와 path는 핸들러의 `#[utoipa::path]`에서 온다. `RouteSpec { auth: Auth /* Public | Session(Role) | ServiceToken(Scope) */, audit: Audit /* Audited(EventKind) | NotAudited(&'static str) */, assistant: AssistantClass /* Read | Proposal | Forbidden */ }`. 세 칸이 빠지면 컴파일되지 않는다.
  - `error.rs`. `DomainError` trait, 봉투 `{ code, status, params }`. 문장은 보내지 않는다.
  - `parity/error_semantics/extract.py`에 `domain_error` 원천을 더한다. 옛 코드가 `api_error(503, result.error.code)`처럼 영역 `Error` 코드를 그대로 내보내는 31곳과, 표에 없는 literal `Error("code")` 81개가 그 대상이다. 그래야 영역 enum의 `situations()`가 옛 서버가 구별한 상황을 모두 덮는다.
  - `origin.rs`. 쓰기 요청의 Origin이 GCS 출처가 아니면 403 `origin_mismatch`.
  - `audit.rs`. `audit_events` 표(`at`, `actor`, `kind`, `target`, `params_json`, `result`). 두 단계 기록(`result_unknown` → `accepted`/`rejected`). 설정 쓰기는 감사 실패 시 503 `audit_unavailable`. 비행 명령은 감사 실패와 독립이다(REC-27 폐기 대신).
  - `openapi.rs`(utoipa 조각 합치기), `ws.rs`(인증된 WS 업그레이드, 4401·4403 닫기 코드, 송신 기한 2 s).
- **검증.** `route_requires_audit_and_class`(trybuild), `origin_rejected_on_write`, `audit_two_phase`, `config_write_503_when_audit_fails`.
- **끝.** 영역 crate가 `Router`와 OpenAPI 조각을 이 틀로 낸다.

#### G2-03 `accounts` 로그인과 첫 관리자
- **기능.** PLT-01, PLT-02
- **의존.** G2-02
- **만든다.** `crates/accounts/src/`
  - 표 `users(id, username, password_hash, role, must_change, created_at)`, `sessions(id_hash, user_id, created_at, last_seen, revoked)`.
  - `/api/auth/v1`: `POST /login`, `POST /logout`, `GET /me`, `GET /first-admin`(필요 여부), `POST /first-admin`(설치 토큰 필수).
  - 쿠키 하나(HttpOnly, SameSite=Strict, Secure는 TLS일 때). 로그인 제한은 계정·주소 쌍에 건다(실패 5번 뒤 2 s부터 두 배씩 300 s까지). 주소별 제한은 실패 20번 뒤 900 s까지다. 한 계정의 실패가 50번을 넘으면 이미 실패한 주소는 실패마다 잠긴다. 실패가 없는 주소는 막지 않는다. 시도는 해시 전에 센다.
  - 비밀번호 해시는 scrypt다. 새 해시는 N=2^17이고, 매개변수는 저장된 문자열에서 읽어 해시마다 올릴 수 있다. 옛 형식(N=2^14) fixture도 검증한다.
  - `AuthError`(`invalid_credentials`, `locked { retry_after_s }`, `first_admin_exists`, `install_token_invalid`, `session_expired`).
- **검증.** 안전·계약. `scrypt_verifies_python_hash`(fixture), `login_lockout`, `first_admin_once`, `session_revoked_closes_ws`.
- **끝.** curl로 첫 관리자를 만들고 로그인해 `/me`를 읽는다.

#### G2-04 `apps/simi-gcs` 골격
- **기능.** 없음(부록 B)
- **의존.** G2-03
- **만든다.** `apps/simi-gcs/src/main.rs`(하위 명령 `serve`), `src/config.rs`(`var/gcs-config.json` 읽기, `GcsConfig` 타입, 포트 8000·8010·14600~14849·14549), `src/assembly/mod.rs`(라우터 조립, `/gcs/` 정적 파일, `/api/gcs/v1/openapi.json`), `src/logging.rs`(tracing → `logs/gcs.jsonl`, 회전 50 MiB × 10), `src/install_token.rs`(처음 시작 때 `var/install-token`이 없으면 만든다. 설치기(G8-04)가 만들기 전의 개발 경로), `xtask gen`이 OpenAPI를 `@simi/api-*`로 쓴다.
- **검증.** `serves_static_and_openapi`, CI `gen-drift`(생성물을 커밋과 비교).
- **끝.** `simi-gcs serve`가 뜨고 브라우저가 빈 `/gcs/`를 연다.

#### G2-05 `simi-mavlink` 어휘, 펌웨어 프로필, 모드 표
- **기능.** 없음(부록 B)
- **의존.** G0-03
- **만든다.** `crates/simi-mavlink/src/`(`mavlink` crate의 common·ardupilotmega 방언 위)
  - `profile.rs`. HEARTBEAT `autopilot`·`type`에서 `Profile`. 모르면 `Unresolved`.
  - `modes.rs`. `(Firmware, VehicleClass) → ModeTable`. 이름 ↔ custom_mode. 표에 없는 조합은 `None`.
  - `encode.rs`. `CommandLong`, `CommandInt { lat_e7, lon_e7 }` 만들기. 좌표 명령은 `CommandInt`만 낸다(타입이 강제한다).
  - `param.rs`. PX4 정수 파라미터 bitcast.
- **검증.** `mode_table_matches_python`(옛 모드 표 fixture), `px4_int_param_bitcast`, `unknown_type_unresolved`.
- **끝.** ops crate가 MAVLink 숫자를 직접 다루지 않는다.

#### G2-06 `ops-api` 공용 타입과 `ArmedGuard`
- **기능.** 없음(부록 B)
- **의존.** G2-05
- **만든다.** `crates/ops-api/src/`(핵심 데이터 모양 절의 `Sysid`, `Stamp`, `Fresh<T>`, `Armed`, `Airborne`, `LinkState`, `VehicleSnapshot`, `Route` 요약, `LinkEndpoint`, `MavlinkFrame`), trait `LinkControl`(add/remove/status, `send_command_long`, 파라미터 읽기·쓰기·전체 받기, 링크 서명), trait `VehicleStates`(`snapshot(sysid)`, `subscribe() -> watch::Receiver`), `guard.rs`(`ArmedGuard::check(site, policy, scope) -> GuardDecision`, `GuardSite` enum).
- **검증.** 안전·계약. 명세 부록 B 규칙 시험 6개(`b_armed_blocks` 외).
- **끝.** `ArmedGuard` 한 함수가 시동, 모름, stale, 링크 끊김을 모두 막는다.

#### G2-07 링크 태스크와 링크 죽음 판정
- **기능.** 없음(부록 B)
- **의존.** G2-06
- **만든다.** `crates/ops-link/src/link_task.rs`(UDP 서버·클라이언트, TCP, 시리얼 `tokio-serial`. 링크 하나에 tokio 태스크 하나. HEARTBEAT 1 Hz 송신, 스트림 요청 30 s마다, 침묵 5 s면 죽음, 연 뒤 첫 HEARTBEAT 15 s), `src/route_expiry.rs`(기체별 경로 만료).
- **검증.** 안전·계약. `a20_link_death_by_silence_only`, `a20_route_expires_per_vehicle`(가짜 시계).
- **끝.** 링크 태스크가 프레임을 `MavlinkFrame`으로 관리자에게 넘긴다.

#### G2-08 링크 관리자, 경로, ACK 상관
- **기능.** 없음(부록 B)
- **의존.** G2-07
- **만든다.** `ops-link/src/manager.rs`(actor 하나가 `sysid → Route` 표를 가진다. 우선순위 primary 10, secondary 50, recovery 90, 서명 −5. 현재 링크가 죽었거나 새 링크가 엄격히 높을 때만 옮긴다), `src/ack.rs`(상관 키 `(sysid, command, target_component)`. autopilot 0/1 허용은 autopilot에만. single flight `(sys, cmd, comp)`, `(sys, param)`은 `request_in_flight`, 파라미터 전체 받기는 sysid마다 하나로 `param_list_busy`, sysid별 임무 트랜잭션은 `mission_busy`. 키 하나에 ACK 모호성 규칙 하나. 바이트가 같은 명령과 비상 명령은 앞 명령을 대신하고, 앞 명령의 것일 수 있는 ACK는 `AckAmbiguous`. IN_PROGRESS를 받은 명령은 대신해도 답을 받을 수 있는 것으로 남는다. 명세 A-19 결정), `src/identity.rs`(한 sysid가 서로 다른 장치로 보이면 `IdentityState::Conflict`. 그 sysid를 대상으로 하는 모든 프레임을 막는다. 운용자 명령, 파라미터·임무 요청, 링크 태스크의 주기 스트림 요청, 진행 중 트랜잭션의 재전송까지. 진행 중 트랜잭션과 대기 명령은 `identity_conflict`로 실패. broadcast GCS 하트비트는 계속. 비상 명령은 후보 링크 모두로 보내고, AUTOPILOT_VERSION을 10 s마다 다시 물어 30 s 동안 한 보드만 답하면 푼다. 30 s는 충돌 시작부터 잰다. 보드 하나를 남기면 `IdentityState::Restricted`다. 일반 명령은 마지막 AUTOPILOT_VERSION이 그 보드를 말한 링크로만 보내고, 없으면 `identity_restricted`. 비상 명령은 그 밖의 링크도 들으면 후보 링크 모두로 보내고, 그 링크의 ACK는 `AckAmbiguous`. 관리자 동작 `acknowledge_identity`는 `LinkAdmin` trait에 두고 관리자 HTTP 경로만 부른다. 명세 A-15 결정), `src/signing.rs`(서명 링크는 FC 시각을 알기 전 5 s까지 `link_signing_pending`. 재생 타임스탬프는 스트림마다 저장. 기체의 키는 앞으로만 옮긴다(퇴역, 현재, 대기). 대기 키는 늦어도 10분 뒤 현재가 되고, 옛 키에 남은 기체는 `LinkStatus`의 `behind`로 보인다. 최근 옛 키로 서명한 기체에는 두 키로 서명해 보낸다. 퇴역 키는 관리자 `retire_signing_key`나 24 h까지 유효), `src/beacon.rs`(14549. 절대 보내지 않는다. 발견은 설정으로 켜고 기본은 끔. 켜면 처음 만드는 발견 링크도 같은 호스트의 일치 비컨 3번 뒤에만, 옮기는 것은 옛 링크 침묵 15 s와 일치 비컨 3번 뒤에만. 서명 기체 비컨 검증은 G5-13. 발견 링크는 설정 링크가 들은 적 없는 sysid만 맡고 신원 증거가 되지 않는다).
- **검증.** 안전·계약. `a15_*`, `a16_*`, `a17_*`, `a18_*`, `a21_*`, `a25_*`. 독립 검토.
- **끝.** `LinkControl` 구현이 완성되고 시험 이름 9개가 통과한다.

#### G2-09 링크 API, 저장, 스트림 주기
- **기능.** OPS-18, OPS-20
- **의존.** G2-08, G2-04
- **만든다.** 표 `links(id, origin, endpoint_json, priority, created_by, created_at)`, `stream_rates(group, hz)`. `/api/ops/v1/links`(`GET`, `POST`, `DELETE /{id}`, `GET /serial-ports`), `/api/ops/v1/stream-rates`(`GET`, `PUT`). 링크 상태에 RADIO_STATUS RSSI. 시동 기체의 유일한 경로를 지우려 하면 409 `confirm_required { vehicle_name }`. 다시 보낼 때 기체 이름을 받아 맞으면 지우고 감사한다(`GuardSite::LinkRemoveSoleRoute`).
- **검증.** `links_survive_restart`, `b_site_link_remove_sole_route`, 운용 시나리오 `multi_vehicle_link.py`(옛 `test_multi_vehicle_link` 옮김).
- **끝.** 화면 없이 API로 링크를 더하고 지우며, 재시작 뒤 같은 링크가 뜬다.

#### G2-10 임무·펜스 코덱과 트랜잭션
- **기능.** 없음(부록 B)
- **의존.** G2-08
- **만든다.** `simi-mavlink/src/mission_codec.rs`(`OrderedMission ↔ Vec<MISSION_ITEM_INT>`. PX4는 펌웨어 판이 지원 판 표에 있을 때만. 표는 `simi-mavlink` 프로필에 두고 SITL e2e가 도는 v1.18로 시작한다. 판은 그 판의 SITL 임무 시나리오가 통과하는 PR에서만 더한다. 표에 없거나 판을 모르면 임무·펜스 올리기를 `codec_unverified { version }`으로 거부하고 관리자 우회는 없다. ArduPilot은 seq 빈틈과 잘못된 home 항목을 거부. 실패는 닫힌다), `src/fence_codec.rs`(펜스 다각형 ↔ 펜스 항목), `ops-link/src/mission_tx.rs`(upload·download·clear 상태기계. 재시도와 기한. sysid별 single flight, 중복은 `mission_busy`. 펜스 트랜잭션도 같은 자리).
- **검증.** 안전·계약. `a24_px4_codec_rejects_unverified`, `a24_ardupilot_codec_rejects_seq_gap_and_bad_home`, `mission_codec_matches_python`(옛 코덱 fixture 200건).
- **끝.** SITL에 임무를 올리고 읽어 관찰자 값과 같다(`mission_roundtrip_wire.py` 옮김).

#### G2-11 기체 actor와 텔레메트리 병합·신선도
- **기능.** OPS-03
- **의존.** G2-08
- **만든다.** `crates/ops-vehicle/src/`
  - `decode.rs`. `MavlinkFrame → Option<Tagged>`(펌웨어 중립 `DecodedTelemetry`).
  - `actor.rs`. 기체마다 actor 하나. reduce 단계는 decode → 원천 우선 병합(동반 컴퓨터와 MAVLink. 전환 사유를 남긴다) → 경보 → 펜스 → `watch` 게시. 부수 효과는 `broadcast`, 떨어진 이벤트는 센다.
  - `fresh.rs`. 3 s stale, 10 s offline. 판정은 여기 한 곳.
  - `status.rs`. `derive_status`.
- **검증.** `merge_prefers_source_by_rule`(옛 `test_telemetry` 125건을 fixture로), `stale_after_3s_offline_after_10s`, `dropped_events_counted`.
- **끝.** SITL 기체의 `VehicleSnapshot`이 관찰자 값과 1 m·1 s 안에서 같다.

#### G2-12 사건 기록기와 기체 메시지 로그
- **기능.** OPS-04, REC-25
- **의존.** G2-11, G2-04
- **만든다.** `crates/ops-records/src/events.rs`(표 `gcs_events(id, at_wall, at_mono, sysid, kind, params_json)`. 기체 actor `broadcast`를 받아 writer에 묶어 보낸다. 떨어진 수를 사건으로 남긴다), `src/message_log.rs`(STATUSTEXT 조각 합치기, 표 `message_log`). `/api/ops/v1/vehicles/{sysid}/messages?before=&limit=`, `/api/ops/v1/events?from=&to=&kind=`.
- **검증.** `statustext_chunks_joined`, `events_dropped_count_recorded`.
- **끝.** 기체 메시지와 GCS 사건을 API로 읽는다.

#### G2-13 앱 스트림과 기체 조회
- **기능.** OPS-01, OPS-02
- **의존.** G2-11, G2-04
- **만든다.** `apps/simi-gcs/src/assembly/stream.rs`(`/api/gcs/v1/stream`. `GcsStreamMessage`. 2 Hz `Snapshot(OpsFrame)`을 주기마다 한 번 직렬화해 모든 연결이 공유. `server_time`에 wall·mono), `ops-vehicle/src/http.rs`(`GET /api/ops/v1/vehicles`, `GET /api/ops/v1/vehicles/{sysid}`). 경로에는 `{sysid}`만 쓴다.
- **검증.** `stream_shares_one_serialization`, `bench_frame_10_vehicles`, `stream_closes_4401_on_logout`.
- **끝.** 브라우저 개발 도구에서 2 Hz 프레임을 본다.

#### G2-14 명령 검증과 가능 여부
- **기능.** OPS-07
- **의존.** G2-11
- **만든다.** `ops-vehicle/src/command/validate.rs`(`validate(&VehicleSnapshot, &Command, &dyn FenceCheck) -> Result<Validated, RejectReason>`. 순수 함수. `FenceCheck` trait는 여기서 정하고 실제 구현은 G2-16이 넣는다. 그때까지 기체 actor에는 `FencesNotLoaded`(이동 verb를 `geofence_unknown`으로 거부)를 넣는다. 허용하는 구현은 시험 코드에만 둔다), `src/command/availability.rs`(모든 `Verb`에 같은 함수를 돌려 스냅샷 `availability`를 채운다), `src/command/types.rs`(`Command` 판별 유니언과 범위 타입). 비행 중 전용 verb는 armed를 모르면 고도와 상관없이 거부한다(명세 A-3 결정). `motor_stop`은 상태 조건 없이 펌웨어와 PX4 모터 번호만 본다(명세 A-10 결정).
- **검증.** 안전·계약. `a01_*`, `a02_*`, `a03_*`, `a04_*`, `a07_*`, `a08_*`, `a09_*`, `a10_*`, `a11_*`, `a26_*`, `availability_equals_validate`(proptest. 모든 스냅샷·verb에서 미리보기와 발행 판정이 같다). 독립 검토.
- **끝.** 화면이 판정 사본 없이 `availability`만 읽는다.

#### G2-15 명령 발행과 ACK 처리
- **기능.** OPS-06, OPS-10
- **의존.** G2-14, G2-13
- **만든다.** `ops-vehicle/src/command/issue.rs`(actor 안에서 `validate` → 인코드 → `LinkControl` 송신 → `oneshot` ACK. 3 s 기한. IN_PROGRESS는 accepted. 시동 ACK는 `armed: Armed, basis: CommandAck`), `src/command/gimbal.rs`(각도만, rate NaN. 추적·ROI는 보고된 추적 구성요소로만. 운용자 짐벌 명령은 `stop_tracking(source=operator_override)`을 먼저), `src/command/arm_yield.rs`(ArduPilot 시동은 동반 컴퓨터 로그 받기 양보를 2 s까지 기다리고 다시 검증. 그사이 새 명령이 오면 취소). `POST /api/ops/v1/vehicles/{sysid}/commands`(body `Command`, 응답 `CommandOutcome` 또는 `OpsError`). 명령 출처(`CommandSource`)는 서버만 붙인다. body에 출처 칸이 없고 모르는 칸(`source` 등)은 400으로 거부한다(명세 A-22 결정). 짐벌 지향은 스트림 `GimbalPointing` 이벤트.
- **검증.** 안전·계약. `a12_*`, `a13_*`, `a14_*`, `a19_*`, `a23_*`, `a22_client_cannot_set_source`, 운용 시나리오 `command_basics.py`(arm → takeoff → RTL → land, ArduPilot·PX4). 독립 검토.
- **끝.** SITL에서 arm·takeoff·RTL·land가 관찰자로 확인된다.

#### G2-16 `simi-geo`, 펜스 등록부, 클램프, 침범 판정
- **기능.** OPS-15, OPS-16
- **의존.** G2-14, G0-05
- **만든다.**
  - `crates/simi-geo/src/`(`tm.rs` Krüger 4326↔5179, `polygon.rs` `ValidPolygon::try_from(geojson)`(자기 교차·면적 0 거부), `geos` crate 감싸기), `datum.rs`(옛 `backend/contracts/geo.py`의 계약. `HorizontalCrs`, `VerticalDatum { EllipsoidalWgs84, OrthometricKngeoid18 }`, `AltitudeReference`. 고도 값은 이 셋을 싣지 않으면 만들 수 없다).
  - `ops-vehicle/src/fence/`(표 `fences(name, kind, polygon_geojson, applies_to_json, revision, updated_by, updated_at)`. `clamp(target, fences) -> ClampResult`. 여유 5 m. 클램프가 1 m 미만으로 자른 이동, 금지 목표, 현재 위치에서 목표까지 직선이 금지 구역을 가로지르거나 허용 구역 밖으로 나가는 이동은 `geofence_blocked`다. 운용자가 일부러 보낸 짧은 이동은 보낸다. 펜스 등록부를 아직 읽지 못했으면 `geofence_unknown`이다. 등록된 펜스가 하나도 없으면 목표를 그대로 통과시킨다(옛 동작, fixture `no_fence`). 펜스는 건너뛰지 않는다. 여유 띠 안이나 경계 너머의 기체는 넘은 경계에서 멀어지는 목표로만 간다(명세 A-6 결정). 침범 판정 히스테리시스 3 m, `basis`와 GPS fix를 싣는다).
  - `/api/ops/v1/fences`(`GET`, `PUT /{name}`, `DELETE /{name}`), `POST /api/ops/v1/vehicles/{sysid}/clamp-preview`. 변경은 스트림 `FenceChanged`.
- **검증.** 계산, 안전·계약. `tm_matches_python`(1 mm), `clamp_matches_python`(fixture. 옛 코드가 펜스를 건너뛰었거나 가로지르는 경로를 잘라 보낸 건은 빼고 A-6 결정 시험이 맡는다), `a06_*` 7개.
- **끝.** goto 목표가 펜스 안 5 m로 당겨지고 응답에 `adjusted`가 실린다.

#### G2-17 온보드 펜스 올리기·확인·지우기
- **기능.** OPS-17
- **의존.** G2-16, G2-10
- **만든다.** `ops-vehicle/src/fence/onboard.rs`(표 `onboard_fence_records(sysid, set_hash, action, verified_at, by)`. 올린 뒤 읽어 해시를 대조해야 기록). `POST /api/ops/v1/vehicles/{sysid}/onboard-fence`(`{fences: [name], action}`), `POST .../onboard-fence/verify`, `DELETE .../onboard-fence`. 시동 중 지우기는 409 `confirm_required`, 다시 확인하면 감사와 함께 지운다(`GuardSite::OnboardFenceClear`).
- **검증.** `b_site_onboard_fence_clear`, 운용 시나리오 `fence_roundtrip.py`(옛 `test_fence_roundtrip` 옮김. 관찰자가 FC 펜스 항목을 읽는다).
- **끝.** 올린 펜스 해시와 FC에서 읽은 해시가 같고 기록이 남는다.

#### G2-18 지정 착륙과 패드 순서 시퀀서
- **기능.** OPS-09, FLT-11
- **의존.** G2-15, G2-16
- **만든다.** `ops-vehicle/src/sequencer/land_here.rs`(상태 없음·stale 위치면 거부. 클램프한 점 3 m 안, 1 m/s 이하나 속도 모름이면 도착. 기한 60 s + 거리/2 m/s. 다음 명령이 취소), `src/sequencer/pad_order.rs`(다기체 이착륙 순서. 멈추면 `mission_start`를 `pad_order_held`로 거부. 중립이 아닌 운용자 명령이 그 기체를 순서에서 푼다. 대기 상태를 스냅샷 `pending`에 싣는다. 시퀀서와 지정 착륙의 명령은 서버 안에서 출처 `PadOrder`, `LandHere`를 붙여 발행한다. 클라이언트는 출처를 붙일 수 없다(명세 A-22 결정)). 시퀀서는 `watch::changed()`로 기다린다. `POST /api/ops/v1/pad-orders`, `DELETE /api/ops/v1/pad-orders/{id}`.
- **검증.** 안전·계약. `a05_*` 3개, `a22_*` 2개, 운용 시나리오 `goto_loop.py`, `land_here_loop.py`(옮김), `pad_order_swarm.py`(swarm 스택 3대).
- **끝.** SITL에서 지정 착륙이 도착 판정으로 끝나고 패드 순서가 3대를 차례로 이륙시킨다.

#### G2-19 경보와 준비 상태
- **기능.** OPS-11, OPS-12
- **의존.** G2-11, G2-17
- **만든다.** `ops-vehicle/src/alerts.rs`(`Alert { sysid, kind, severity, detail_code, params, raised_at, raised_mono }`. 서버가 `link_loss`, `identity_conflict`, 원천 전환을 올린다. 저전압과 GPS는 히스테리시스), `src/readiness.rs`(`Readiness { status, checks: Vec<Check { id, outcome: Pass | Fail | Unknown, reason_code, hint_code }> }`. 배터리, GPS, EKF, 온보드 펜스 확인, 페일세이프 파라미터. 읽지 못하면 `Unknown { unreachable | unreadable | not_configured }`. 다른 영역 검사는 `ReadinessCheckPort`로 조립 코드가 더한다). `GET /api/ops/v1/vehicles/{sysid}/readiness`, `POST /api/ops/v1/alerts/{id}/ack`.
- **검증.** `low_battery_hysteresis`, `readiness_unknown_not_pass`, `readiness_matches_python`(fixture).
- **끝.** 링크를 끊으면 경보가 뜨고 준비 상태가 `Unknown`으로 바뀐다.
- **결정.**
  - 저전압은 20% 미만에 서고 25% 이상에서 풀린다. GPS 상실은 3D 미만에 서고 3D가 5 s 이어지면 풀린다. 모르거나 낡은 값은 경보를 세우지도 풀지도 않는다. 확인은 경보를 지우지 않는다. 조건이 풀려야 사라진다.
  - 준비 상태 기준(배터리 90%, 위성 12개, HDOP 1.2)은 옛 비행 전 점검표 값을 상수로 둔다. 사이트 프로필에 기준 칸이 생기면 옮긴다.
  - 판정은 1 s마다 한 번 계산해 REST와 앱 스트림(`readiness_changed`)이 같은 결과를 읽는다. 페일세이프 파라미터는 닿는 기체에서 60 s마다 읽어 두고 판정은 읽어 둔 값만 쓴다.
  - 닿지 않는 기체는 다른 검사가 실패여도 `Unknown`이다. 기체에서 읽는 검사는 모두 `unknown`/`unreachable`이 된다.
  - 온보드 펜스 `pass`는 마지막 검증의 폴리곤 항목 해시, FENCE_ACTION, FENCE_ENABLE이 지금 등록부와 맞는다는 뜻만이다. FENCE_TYPE의 고도·원형 비트, FENCE_MARGIN, PX4 GF_MAX_*는 보지 않는다.
  - 링크가 끊기거나 신원 신뢰가 깨지면 새 링크 에포크가 시작된다. 온보드 펜스 `pass`와 페일세이프 판독값은 읽은 에포크 안에서만 쓴다. 다시 연결되면 같은 sysid에 다른 기체가 답할 수 있으므로, 새로 검증하기 전까지 펜스는 `unknown`(`fence_unverified_since_reconnect`)이다.
  - 장치 신원 경보(G5-05 `fleet_agent::identity_alert`)는 아직 이 경보 목록에 오지 않는다. 그 경보는 자체 확인 경로를 가진다. `AlertPort`(`device_identity`)와 `ReadinessCheckPort`로 조립에 더하는 일은 다음 작업이다.

#### G2-20 로그인 화면, `@simi/auth`, 오류 표시, 앱 셸
- **기능.** PLT-40
- **의존.** G2-03, G2-13, G0-09
- **만든다.** `web/packages/auth`(`useSession`, 401·4401이면 `/gcs/login`, 4403이면 비밀번호 변경), `web/apps/gcs/src/app/`(셸, 알림 자리, `ErrorBoundary`), `src/login/`(로그인, 첫 관리자), `web/packages/api-gcs/src/stream.ts`(WS 클라이언트와 zustand store), `src/app/api_error.tsx`(오류 봉투 → `MessageKey`. 재시도 가능한 코드만 재시도 버튼).
- **검증.** 화면. `api_error_codes_have_messages`(tsc), `stream_reconnect_backoff`(vitest).
- **끝.** 브라우저로 첫 관리자를 만들고 로그인해 빈 운용 화면에 들어간다.

#### G2-21 운용 지도, 기체 목록, 인스펙터
- **기능.** OPS-25, OPS-26
- **의존.** G2-20, G0-08
- **만든다.** `web/apps/gcs/src/ops/map/`(기체 표지, 항적 꼬리, 끊긴 기체는 회색과 "n초 전", 펜스 겹침), `src/ops/vehicles/`(목록, 선택, 인스펙터. 비행 정보와 지상 작업 탭을 나눈다). 신선도 표시는 스냅샷의 `Fresh` 상태만 읽는다.
- **검증.** 화면. `stale_badge_from_snapshot_only`(vitest).
- **끝.** SITL 3대가 지도에 뜨고 하나를 끊으면 회색이 된다.

#### G2-22 명령 콘솔, 비상 조작, 지도 이동·착륙, 짐벌
- **기능.** OPS-08
- **의존.** G2-21, G2-18
- **만든다.** `web/apps/gcs/src/ops/commands/`(verb 단추는 `availability`로 켜고 끈다. 거부 사유 문구. 비상 표 HOLD, 촬영, 짐벌 ROI, ROI 해제는 확인 없이. 단축키 HOLD·RTL. 여러 기체 결과를 기체별로), `src/ops/map/goto_tool.tsx`(클램프 미리보기를 지도에 그린다. 고도를 모르면 빈 칸), `src/ops/gimbal/`.
- **검증.** 화면. `emergency_verbs_skip_confirm`, `multi_vehicle_results_per_vehicle`(vitest).
- **끝.** 화면만으로 이륙, goto, land_here, RTL을 SITL에서 한다.

#### G2-23 경보, 준비 상태, 메시지 로그 화면
- **기능.** 없음(부록 B)
- **의존.** G2-21, G2-19, G2-12
- **만든다.** `web/apps/gcs/src/ops/alerts/`(목록, 확인), `src/ops/readiness/`(검사 표. `Unknown`은 통과로 보이지 않는다), `src/ops/messages/`.
- **검증.** 화면. `alert_code_messages_complete`(tsc).
- **끝.** 링크를 끊었을 때의 경보와 준비 상태 변화를 화면에서 본다.

#### G2-24 펜스 화면
- **기능.** 없음(부록 B)
- **의존.** G2-21, G2-17
- **만든다.** `web/apps/gcs/src/ops/fences/`(목록, 지도 그리기·수정, 적용 기체, 온보드 올리기·확인·지우기, 시동 중 지우기 재확인 대화).
- **검증.** 화면. `fence_editor_rejects_self_intersection`(vitest. 서버 거부 코드를 표시).
- **끝.** 화면으로 펜스를 만들고 SITL에 올려 확인 기록을 본다.

#### G2-25 G2 시나리오 묶음과 시연
- **기능.** 없음(부록 B)
- **의존.** G2-22, G2-24
- **만든다.** `parity/e2e/scenarios/sysid_collision.py`(옛 `test_sysid_collision`), `ops_ui_smoke.py`(Playwright로 로그인 → 이륙 → RTL), `docs/demo/g2.md`(스크린샷, 녹화 링크).
- **검증.** 운용. G2 시나리오 전부가 skip 0.
- **끝.** G2 끝 조건 전부.

## G3. 첫 실행, 설정, 계정 관리

- **목표.** 새 PC에서 첫 실행 마법사로 GCS를 맞추고, 관리자가 계정과 설정을 화면에서 다룬다.
- **끝 조건.**
  - 빈 `var/`에서 시작해 마법사만으로 링크·영상·지도 키를 넣고 SITL 기체를 본다(`first_run_e2e.py`).
  - 설정 창 12개 절이 모두 열린다. 아직 주인이 없는 절은 자리만 있다.
  - 시연. 첫 실행 → 가입 신청 → 승인 → 비밀번호 강제 변경.
- **만드는 것.** `accounts` 확장, 조립 코드 `apps/simi-gcs/src/assembly/platform/`. 화면은 마법사, 설정 창, 사용자 관리, 알림함.
- **위험.** 설정 문서를 영역마다 나누지 않으면 한 파일을 여러 PR이 고친다. G3-04가 절 id enum과 주인 표를 먼저 정한다.

#### G3-01 가입 신청과 사용자 관리
- **기능.** PLT-03, PLT-04
- **의존.** G2-20
- **만든다.** 표 `signup_requests`. `/api/auth/v1`: `POST /signup`(오류 `{field, code}`), `GET /users`, `PATCH /users/{id}`(역할), `POST /users/{id}/reset-password`, `DELETE /users/{id}`, `POST /signup-requests/{id}/approve|reject`. 마지막 관리자는 내리거나 지울 수 없다(`last_admin`). 가입 신청이 오면 알림함 항목(G3-08이 받는다). 화면 `src/settings/users/`.
- **검증.** `last_admin_protected`, `signup_field_errors`, 화면 vitest.
- **끝.** 신청 → 승인 → 로그인이 화면으로 된다.

#### G3-02 비밀번호 변경, 강제 변경, CLI 재설정
- **기능.** PLT-05, PLT-08
- **의존.** G3-01
- **만든다.** `POST /api/auth/v1/me/password`, `must_change`이면 다른 API가 403 `password_change_required`와 WS 4403. `apps/simi-gcs` 하위 명령 `reset-password <username>`(서비스가 돌아도 `busy_timeout`으로 쓰고, 서버는 30 s마다 세션 표를 다시 읽어 그 사용자 세션을 끊는다). 화면 `src/login/change_password.tsx`.
- **검증.** `cli_reset_while_running_revokes_sessions`(서버를 띄운 채 CLI 실행), `forced_change_blocks_api`.
- **끝.** CLI로 재설정한 계정이 다음 로그인에서 변경 화면으로 간다.

#### G3-03 계정 화면 설정
- **기능.** PLT-06
- **의존.** G3-01
- **만든다.** 표 `user_preferences(user_id, prefs_json)`. `GET|PATCH /api/auth/v1/me/preferences`(`{ language, theme, basemap, start_location }`). 화면이 처음 그릴 때 읽고 localStorage에 두지 않는다.
- **검증.** `preferences_partial_patch`.
- **끝.** 언어를 바꾸고 다른 PC에서 로그인하면 같은 언어다.

#### G3-04 설정 창 틀과 설정 문서
- **기능.** PLT-11, PLT-19
- **의존.** G3-01
- **만든다.** `apps/simi-gcs/src/assembly/platform/settings.rs`(`SettingsSection` enum 12개. 일반, 네트워크·링크, 지도, 영상, 알림, RTK·현장 프로필, 페이로드, 보안, AI 도우미, 백업·보존, 감사 기록, 진단. 절마다 주인 crate와 `SettingsDoc` 타입. `GET|PUT /api/platform/v1/settings/{section}`, `POST .../preview`는 바뀔 효과 목록). 화면 `src/settings/`(`?settings=<section>`, 절 id는 생성 타입). 네트워크·링크 절은 G2-09 API를 쓴다.
- **검증.** `every_section_has_owner`, `settings_put_audited`.
- **끝.** 설정 창이 12개 절을 열고 링크 절에서 링크를 더한다.

#### G3-05 시스템 점검, 네트워크 어댑터, 설치 토큰, 지도 키
- **기능.** PLT-12, PLT-13, PLT-15, PLT-16
- **의존.** G3-04
- **만든다.** `assembly/platform/system_check.rs`(`CheckCode` enum. SQLite 무결성·여유 공간·WAL 크기, 포트 점유, 방화벽 규칙, 시계), `network.rs`(어댑터 목록. Windows는 `GetAdaptersAddresses`, Ubuntu는 `getifaddrs`), `install_token.rs`(위치와 권한 확인), `vworld.rs`(키 저장은 `var/gcs-secrets.json`, 시험 타일 한 장을 받아 확인). `/api/platform/v1/system-check`, `/network-adapters`, `/install-token`, `PUT /vworld-key`, `POST /vworld-key/test`.
- **검증.** `check_codes_have_messages`, `vworld_test_reports_status`(가짜 서버).
- **끝.** 진단 절에서 점검 결과를 코드별 문구로 본다.

#### G3-06 첫 실행 마법사
- **기능.** PLT-10
- **의존.** G3-05
- **만든다.** `assembly/platform/first_run.rs`(`FirstRunStep` enum. 관리자, 네트워크, 링크, 영상, 지도, 완료. 저장소 단계는 없다. 링크와 영상은 재시작 없이 바로 적용. 자기 재시작과 초기화, 고정 엔드포인트 지우기는 `ArmedGuard`를 지난다). `/api/platform/v1/first-run`(`GET` 진행, `POST /{step}`, `POST /restart`, `POST /reset`). 화면 `/gcs/setup`.
- **검증.** `b_site_first_run_restart`, `b_site_first_run_reset`, `b_site_fixed_endpoint_remove`, 운용 시나리오 `first_run_e2e.py`.
- **끝.** 빈 설치에서 마법사로 SITL 기체가 지도에 뜬다.

#### G3-07 GCS 상태, 지표, 감사 기록 조회
- **기능.** PLT-25, PLT-26, PLT-27
- **의존.** G3-04
- **만든다.** `/api/platform/v1/health/live`, `/health/ready`(`ReadyState` 타입. 저장소, 링크 관리자, 기체 actor 수), `/health/detail`(관리자), `/metrics`(Prometheus 글. 이름은 `simi_` 접두사), `GET /api/platform/v1/audit?from=&to=&actor=&kind=&cursor=`, `GET /audit.csv`. 화면 머리 상태 점, 감사 기록 절. 주 API 리스너를 잃으면 `ArmedGuard(ListenerLostHold, AllVehicles)`가 막는 동안 종료를 보류하고 `ReadyState`에 보류를 싣는다. 통과하면 종료해 서비스가 다시 띄운다. `crates/ops-api/src/guard.rs`에 `ListenerLostHold`를 더하고 `SetupWizardReset`을 지운다(명세 부록 B 결정 2, 3).
- **검증.** `ready_reports_store_down`, `audit_csv_escapes`, `b_site_listener_lost_hold`.
- **끝.** 감사 절에서 G2·G3의 쓰기 기록을 거르고 CSV로 받는다.

#### G3-08 알림함, 토스트, 알림 선호, 중복 창
- **기능.** PLT-38, PLT-39, PLT-41
- **의존.** G3-03, G2-12
- **만든다.** `assembly/platform/inbox.rs`(사건에서 알림을 만든다. 표 `inbox(user_id, event_id, read_at)`). `GET /api/platform/v1/inbox`, `POST /inbox/{id}/read`, 선호는 `user_preferences.notifications`. 스트림 `Platform(Notice)`. 화면 `NotificationCenter`, 토스트 큐, 중복 창 감지(BroadcastChannel).
- **검증.** `notice_respects_preferences`, 화면 vitest `duplicate_window_detected`.
- **끝.** 가입 신청과 링크 끊김이 알림함에 뜨고 끈 종류는 토스트가 없다.

## G4. 임무 계획, 지형, 업로드

- **목표.** 운용자가 주 사업 셋(sim-to-real 월드를 만드는 3D 촬영, 순찰, 측량)의 임무를 계획 화면에서 만들고 검사해 기체에 올리고, 대조하고, 재개한다. 업로드 전에 지형 추종, 공역, 안전 설정을 서버가 지킨다. 기체는 멀티로터만 받는다.
- **끝 조건.**
  - 계획기 fixture 전부가 허용오차 안에서 통과한다(측량, 분담, 이격, 자동 측량, 월드 캡처, 회랑).
  - 옛 e2e를 옮긴 임무 시나리오 4개(왕복, 비행 고리, 바쁨, 시작 verb)가 ArduPilot·PX4에서 skip 0.
  - 비행 중 업로드·지우기가 `vehicle_airborne`으로 거부된다.
  - 지형을 모르거나 공역 자료를 확인하지 못한 업로드가 조용히 통과하지 않는다(C-6, C-7).
  - 안전 설정이 있는 업로드 뒤 관찰자가 읽은 안전 파라미터, 링크 손실 값, 집결점이 계획과 같다(C-8, ArduPilot·PX4).
  - 기본 고도 상한을 넘는 계획은 승인 번호 없이 올라가지 않는다(C-9).
  - 두 바퀴 순찰에서 관찰자가 점마다 도착을 두 번 본다.
  - 연직, 사선, 건물 고리를 조합한 월드 캡처 계획이 한 계획으로 나오고 품질 보고가 프로필별 기여를 보인다(G4-33).
  - 관제권에 걸린 대상 하나가 섞인 재촬영 요청에서 그 대상만 빠지고, 승인 전에는 어떤 업로드도 받지 않는다(G4-34).
  - 시연. 다각형 → 측량 → 검사 → 업로드 → 비행 → 진행 표시. 현장 하나의 월드 캡처 계획과 품질 보고. 관제권에 걸린 계획의 거부.
- **만드는 것.** `ops-mission`, `world-api`, `sim-api` 리허설 연산. 화면은 계획 화면 전부와 업로드·진행 표시.
- **위험.**
  - 측량 계획기의 숫자 일치. 옛 Python 결과와 다르면 현장 사진 겹침이 바뀐다. fixture를 먼저 덤프하고 계산을 옮긴다.
  - V-World 공역·건물 층의 속성(고도 한계, 건물 높이)은 실제 키로 받아 봐야 안다. G4-20이 확정하기 전까지 공역은 지면부터 무한, 건물 높이는 어림 또는 손 입력이다.
  - 지형 원천이 DSM(30 m)이라 좁은 장애물은 놓칠 수 있다. 여유 비율과 리허설(G4-27)로 덮고, 구조물 근처는 G4-23 건물 자료로 따로 지킨다.

#### G4-01 계획 문서, 펼치기, 검사
- **기능.** MIS-01, MIS-04, MIS-05
- **의존.** G2-10, G2-16
- **만든다.** `crates/ops-mission/src/plan.rs`(`MissionPlan`, `MissionItem`, `SurveyIntent`. serde 판 `version: 1`), `src/expand.rs`(`expand(&MissionPlan, Firmware, lane) -> Result<OrderedMission, Vec<PlanIssue>>`), `src/validate.rs`(`PlanIssue { code, slot, step_index, params }`. 이륙 먼저, 끝 명령 규칙(#649), 펌웨어 지원 표, 펜스 안). 지원 표는 `GET /api/ops/v1/missions/firmware-support`로 화면 상수가 된다. `POST /api/ops/v1/missions/validate`.
- **검증.** 계산. `expand_matches_python`, `validate_matches_python`(옛 `mission_command_validation` fixture), `takeoff_first_rule`.
- **끝.** 화면 검사 사본 없이 서버 검사 결과로 단추를 막는다.

#### G4-02 임무 보관함, 이력, 파일
- **기능.** MIS-18, MIS-19, MIS-20, MIS-21
- **의존.** G4-01
- **만든다.** 표 `missions(key, name, folder, revision, plan_json, updated_by, updated_at)`, `mission_revisions(key, revision, plan_json, by, at)`. `/api/ops/v1/missions`(`GET`, `POST`, `PATCH /{key}` body에 `base_revision`, 어긋나면 409 `revision_conflict`, 검사 실패는 422, 원자적), `POST /{key}/move`, `DELETE /{key}`, `GET /{key}/revisions`, `POST /{key}/revert`, `GET /{key}/export?format=simi|qgc`, `POST /import`(Simi JSON v1, QGC `.plan`).
- **검증.** `concurrent_patch_conflicts`, `qgc_plan_roundtrip`(옛 fixture), `revert_creates_new_revision`.
- **끝.** 두 창에서 같은 임무를 고치면 하나가 충돌을 받는다.

#### G4-03 면적 측량, 분담 측량, 구간 이격
- **기능.** MIS-09, MIS-10, MIS-11
- **의존.** G4-01
- **만든다.** `ops-mission/src/survey/area.rs`(`plan_area(polygon, CameraModel, overlap, gsd|alt, heading) -> SurveyLines`. 카메라는 값으로 받는다. 카탈로그 부품 고르기는 G5-01 뒤 화면이 더한다), `src/survey/split.rs`(기체 수로 나누기), `src/separation.rs`(`MissionPlan` 둘의 구간 이격). `POST /api/ops/v1/missions/survey/area`, `/survey/split`, `/separation`.
- **검증.** 계산. `parity/fixtures/survey/*.json`(옛 계획기 500건. 좌표 1 mm, 장수 같음), `separation_matches_python`.
- **끝.** 같은 입력에서 옛 계획기와 같은 측선과 촬영점이 나온다.

#### G4-04 자동 측량 생성과 도로 피함 구역
- **기능.** MIS-12, MIS-13
- **의존.** G4-03, G4-05, G4-20
- **만든다.** `ops-mission/src/survey/fleet_run.rs`(검사 → 지형 → 탐색 순서. rayon. 실행은 메모리에만. 진행은 스트림 `Ops(SurveyRun)`), `src/road_zones.rs`(월드 패키지의 도로를 먼저, 없으면 G4-20이 받아 둔 V-World 도로 층). 템플릿은 측량만 옮긴다(waypoint_route, takeoff_route_*, orbit는 옮기지 않는다. corridor는 G4-25가 옮긴다). `POST /api/ops/v1/missions/survey/runs`, `GET /runs/{id}`, `DELETE /runs/{id}`.
- **검증.** 계산. `fleet_run_matches_python`, `run_cancel_stops_workers`.
- **끝.** 기체 3대 자동 측량이 진행 이벤트와 함께 끝난다.

#### G4-05 지형 표고와 표면 격자
- **기능.** MIS-27, MIS-28
- **의존.** G2-16
- **만든다.** `simi-geo/src/raster.rs`(GeoTIFF 읽기, GeoKey, 격자 표본), `ops-mission/src/terrain.rs`(원천 순서 월드 패키지 → 캐시 → GLO-30. GLO-30 시도 상한 3 s, 실패는 `terrain_offline`. 타일 받기는 single flight. 설정 `terrain.online_fallback`). `POST /api/ops/v1/terrain/elevations`, `POST /terrain/grid`.
- **검증.** 계산. `elevation_matches_python`(1 cm), `offline_fallback_reports_code`.
- **끝.** 네트워크를 끊어도 캐시 지역은 표고를 주고 밖은 `terrain_offline`을 준다.

#### G4-06 `world-api` Universal World Package 판 1과 들여오기
- **기능.** MIS-29
- **의존.** G4-05
- **만든다.**
  - `crates/world-api/src/`. `manifest.rs`는 UWP 판 1(핵심 데이터 모양의 월드 엔진 형식)이다. `WorldPackageManifest`, `Artifact`(종류, 스키마 판, sha256, 크기, 저장 방식, 좌표 정보, 만든 단계와 엔진, 의존 산출물), `ArtifactKind`, `VerticalDatum`, `LicenseInfo`(정보. 거부 규칙 없음), `read_manifest`, `verify`. `capture.rs`는 `CaptureTargets`다. `reshoot.rs`에는 재촬영 요청 id 타입 `ReshootRequestId`만 둔다. 월드 캡처 프로필(G4-33)이 요청 본체보다 먼저 이 id를 쓰기 때문이다. 요청 본체 `ReshootRequest`와 `parse`는 G4-34가 같은 파일에 더한다.
  - `ops-mission/src/world_import.rs`. GCS는 프로필 `Gcs` 패키지를 들인다. 포함된 산출물은 전부 sha256을 확인하고, 하나라도 틀리면 아무것도 들이지 않는다. 외부 산출물은 해시만 기록한다. 모르는 종류는 무시한다. 지형 층은 EGM2008 정표고여야 한다(G4-05 계약). 아니면 `terrain_datum_unsupported`로 거부한다.
  - `POST /api/ops/v1/world-packages`(multipart), `GET`, `DELETE /{id}`.
- **검증.** 안전·계약. `world_package_rejects_bad_checksum`, `world_package_all_or_nothing`, `unknown_artifact_kind_ignored`, `external_artifact_hash_recorded`, `gcs_terrain_must_be_egm2008`, `license_info_never_rejects`, 형식 시험 파일 `world-api/tests/fixtures/minimal.simiworld`(Studio가 같은 파일을 쓴다).
- **끝.** `Gcs` 프로필 패키지를 들이면 지형과 도로 피함이 그 패키지를 먼저 쓴다.

#### G4-07 배경지도, 지도 내려받기, 지역 관리, 지도로 찾기
- **기능.** MIS-15, MIS-30, MIS-31, MIS-32
- **의존.** G3-05
- **만든다.** `ops-mission/src/basemap/`(`var/basemap.mbtiles`, 층 base·satellite, 쿠키 인증 타일 `GET /api/ops/v1/basemap/{layer}/{z}/{x}/{y}`, 내려받기 작업 `POST /basemap/downloads`, 취소 `DELETE /basemap/downloads/{id}`, 진행은 스트림, 지역 목록·지우기, 장소 찾기 `GET /basemap/search?q=`는 VWorld 검색을 감싼다). 화면 `@simi/map`의 `BasemapPicker`, `MapDownloadModal`.
- **검증.** `tile_requires_session`, `download_cancel_keeps_partial_tiles_consistent`.
- **끝.** 오프라인 PC에서 내려받은 지역의 위성 지도가 뜬다.

#### G4-08 월드 캡처 임무
- **기능.** MIS-34
- **의존.** G4-03, G4-19, G4-09, G4-06
- **만든다.**
  - `ops-mission/src/survey/world_capture.rs`. `WorldCaptureIntent { site: Vec<PlanPoint>, profiles: Vec<CaptureProfile>, altitude: AltitudeMode, camera: SurveyCamera, trigger: CaptureTrigger, exposure: ExposureHint, targets: CaptureTargets, ground_checks: Vec<PlanPoint> }`. 이 PR의 `CaptureProfile`은 `Nadir(GridSpec)`와 `FiveDirOblique { grid, pitch_deg, headings: [f64; 4] }` 둘이다. 나머지 프로필과 조합은 G4-33이다. `CaptureTrigger { Distance { m }, Time { s } }`, `ExposureHint { shutter_max_s, iso_max }`. `CaptureTargets`는 `world-api`(G4-06)의 타입이다. 현장 분석(G6-19)이 같은 목표를 읽기 때문이다. `AltitudeMode { Fixed, TerrainFollow(FollowConfig) }`는 이 PR이 정의한다(`FollowConfig`는 G4-19). 모든 프로필에 걸리는 조합 칸이고, 지형 기준이면 G4-19가 펼친다. G4-33은 이 타입을 그대로 쓴다.
  - `MissionIntent::WorldCapture`와 `PhotoTrigger::Time { s }`를 G4-01 `plan.rs`에 더한다. 시간 트리거는 `MAV_CMD_IMAGE_START_CAPTURE` 간격으로 펼치고 펌웨어 지원 표가 판정한다.
  - `src/survey/capture_quality.rs`. `CaptureQuality { surfaces: Vec<SurfaceStat>, gaps: Vec<Vec<PlanPoint>>, expected_photos, meets_targets }`, `SurfaceStat { kind: Ground | Roof | Facade, gsd_m_per_px: (min, median, max), front_overlap, side_overlap, min_views }`. 계획한 촬영점의 발자국을 지형 격자(G4-05)에 투영해 센다. `Roof`, `Facade`는 G4-23이 채운다.
  - `src/survey/capture_manifest.rs`. `CaptureManifest { intent_digest, camera, trigger, exposure, expected_photos, ground_checks, rtk_expected, quality }`. 업로드가 `MissionUploadRecord.capture`에 붙이고 소티 아카이브(G6-11)가 Studio로 옮긴다(S2-06). 사진마다 위치, RTK 상태, 짐벌 자세, 시각, 노출 값은 동반 컴퓨터 촬영 기록과 EXIF에서 소티에 실린다. 업로드 때 RTK 고정과 카메라·짐벌 능력은 경고만 한다.
  - `POST /api/ops/v1/missions/world-capture`(계획과 품질 보고). 재촬영은 이 연산으로 들어오지 않는다. G4-34의 요청 형식과 안전 검사로만 들어온다.
- **검증.** 계산. `world_capture_overlap`(앞·옆 겹침 목표 오차 1% 안), `five_dir_has_four_obliques_and_nadir`, `quality_report_finds_gap`(합성 구멍), `time_trigger_expands_to_interval`, `manifest_travels_with_upload_record`.
- **끝.** 현장 하나의 연직과 다섯 방향 사선 프로필이 한 계획으로 나오고, 품질 보고가 GSD와 빈 곳을 보이고, 촬영 명세가 업로드 기록에 실린다.

#### G4-09 기체 임무 업로드와 올린 임무 조회
- **기능.** MIS-22, MIS-23
- **의존.** G4-02, G2-15, G4-18, G4-19, G4-21, G4-22, G4-36
- **만든다.** `ops-mission/src/upload.rs`(요청 `{ library_key, revision, lane_id, airspace_permit?, airspace_unverified_ack?, altitude_permit?, link_loss, confirm_link_loss?, ack_warnings? }`. 서버가 보관함에서 꺼내 펼치고 검사. 비행 중이면 409 `vehicle_airborne`, 멀티로터가 아니면 `vehicle_unsupported`(G4-18). 순서는 펼치기 → 지형 추종(G4-19. 기체의 신선한 HOME_POSITION, 없으면 `home_unknown`) → 계획 검사 → 공역 정책(G4-21) → 고도 상한 정책(G4-36) → 부록 C 관문 → 안전 설정 올리기와 대조(G4-22) → 기체 actor의 임무 트랜잭션이다. 성공 뒤 `MissionUploadRecord`를 `Durability::Critical`로. 기록에 펼친 home, 공역 기록, 고도 기록, 안전 적용 값을 싣는다. 기록 실패는 `record_failed`). 표 `mission_uploads`. 업로드 전 관문은 조립 코드가 `UploadGate` 포트로 꽂는다(G5-30). 같은 요청에 `link_loss`(필수), `confirm_link_loss?`, `ack_warnings?`(`mission_end_ignores_link_loss`, `rtl_fence_not_judged`, `rtl_hover_forever`)를 싣는다(G4-22). 안전 설정 올리기가 낸 증표 `SafetyPushed`가 있어야 임무 트랜잭션을 연다. `POST /api/ops/v1/vehicles/{sysid}/mission`, `GET /api/ops/v1/vehicles/{sysid}/mission/uploads`.
- **검증.** 안전·계약. `upload_refused_airborne`, `upload_record_has_wire_items`, 명세 부록 C-6~C-9 시험(`c6_*`, `c7_*`, `c8_*`, `c9_*`, `apps/simi-gcs/tests/appendix_c.rs`), 운용 시나리오 `mission_roundtrip.py`, `mission_busy.py`(옮김), `terrain_follow_upload.py`(지형 기준 임무가 home 상대 항목으로 올라간다).
- **끝.** 올린 기록의 wire 항목이 관찰자가 FC에서 읽은 항목과 같다.

#### G4-10 기체 임무 대조·읽어 오기
- **기능.** MIS-24
- **의존.** G4-09
- **만든다.** `POST /api/ops/v1/vehicles/{sysid}/mission/verify`(FC에서 읽어 마지막 업로드 기록과 대조. 결과 `Match | Differs { first_seq } | NoRecord`, 읽은 임무를 함께 준다. 읽어 오기와 대조를 하나로). 결과는 업로드 기록 `last_verify`.
- **검증.** `verify_detects_foreign_upload`(관찰자가 다른 임무를 올린 뒤).
- **끝.** 다른 GCS가 바꾼 임무를 대조가 찾는다.

#### G4-11 기체 임무 지우기
- **기능.** MIS-25
- **의존.** G4-09
- **만든다.** `DELETE /api/ops/v1/vehicles/{sysid}/mission`. 비행 중이면 409 `vehicle_airborne`. 감사, 업로드 기록 `cleared_at`.
- **검증.** `clear_refused_airborne`, `clear_audited`.
- **끝.** 지상 기체의 임무가 지워지고 비행 기체는 거부된다.

#### G4-12 임무 재개
- **기능.** MIS-26
- **의존.** G4-09
- **만든다.** `ops-vehicle/src/sequencer/resume.rs`(PX4 재개. 끊긴 항목에서 이어 붙인 임무를 올리고 `SetCurrent`. actor 안 시퀀서). `POST /api/ops/v1/vehicles/{sysid}/mission/resume`(`{ from_item }`). ArduPilot 재개는 명세대로 P2 하위 항목이라 `firmware_unsupported`를 준다.
- **검증.** 운용 시나리오 `mission_resume_px4.py`(비행 중 RTL → 재개 → 관찰자가 남은 항목 통과를 본다).
- **끝.** PX4 SITL이 끊긴 항목부터 임무를 마친다.

#### G4-13 계획 화면 편집기, 지도 그리기, 지오펜스 편집
- **기능.** MIS-02, MIS-03, MIS-08
- **의존.** G4-01, G2-24
- **만든다.** `web/apps/gcs/src/plan/`(경로 `/gcs/plan`, `/gcs/plan/:key`. 명령 목록 편집, 지도 위 점·선·다각형 그리기와 끌기, 계획에 딸린 펜스 편집. 검사 결과를 항목 옆에 표시).
- **검증.** 화면. 옛 계획 화면 시험 중 편집 동작 시험을 옮긴다.
- **끝.** 계획을 그리고 저장해 보관함에서 다시 연다.

#### G4-14 고도 그래프와 3D 보기
- **기능.** MIS-06, MIS-07
- **의존.** G4-13, G4-05
- **만든다.** `src/plan/altitude_graph/`(지형 표고와 항목 고도), `src/plan/scene/`(`@simi/scene3d` 지형 격자와 경로).
- **검증.** 화면. `altitude_graph_marks_terrain_conflict`(vitest).
- **끝.** 지형 위 경로를 3D로 돌려 본다.

#### G4-15 측량·자동 측량·월드 캡처 패널과 보관함 화면
- **기능.** 없음(부록 B)
- **의존.** G4-13, G4-04, G4-08
- **만든다.** `src/plan/survey/`, `src/plan/fleet_survey/`(진행 표시), `src/plan/world_capture/`, `src/plan/library/`(폴더, 이력, 되돌리기, 파일 내보내기·가져오기).
- **검증.** 화면. `revision_conflict_dialog`(vitest).
- **끝.** 화면에서 측량 → 자동 분담 → 저장이 된다.

#### G4-16 업로드·대조·지우기·재개 화면과 임무 진행 표시
- **기능.** OPS-27
- **의존.** G4-15, G4-10, G4-11, G4-12
- **만든다.** `ops-vehicle/src/mission_progress.rs`(`MissionProgress { state, current_item, total_items, reached_item, basis }`를 MISSION_CURRENT·ITEM_REACHED와 업로드 기록으로 채운다), 화면 `src/plan/upload/`, `src/ops/mission_progress/`(운용 지도 위 지난 항목·현재 항목).
- **검증.** 운용 시나리오 `mission_flight_loop.py`(옮김), 화면 vitest `progress_unknown_when_no_record`.
- **끝.** 화면에서 올린 임무의 진행이 운용 지도에 그려진다.

#### G4-17 G4 시나리오 묶음과 시연
- **기능.** 없음(부록 B)
- **의존.** G4-16, G4-28, G4-29
- **만든다.** `parity/e2e/scenarios/plan_ui_smoke.py`(Playwright), `mission_start_verbs.py`(옛 `test_mission_start_verbs` 옮김), PX4 판 임무 시나리오 4개, `safety_and_airspace_upload.py`(공역 거부와 승인 번호, 확인 못 한 공역, 안전 설정 대조), `docs/demo/g4.md`. G4-30~G4-32(P2)는 이 시연 뒤에 만든다.
- **검증.** 운용. G4 시나리오 전부 skip 0.
- **끝.** G4 끝 조건 전부.

#### G4-18 멀티로터만 받는다
- **기능.** 없음(부록 B)
- **의존.** G2-05
- **만든다.**
  - `simi-mavlink/src/profile.rs`. `Profile { Unresolved, Unsupported { mav_type: u8 }, Resolved { firmware: Firmware } }`. `VehicleClass`를 지운다. 멀티로터 MAV_TYPE(쿼드, 헥사, 옥토, 트라이, 동축, 데카, 도데카)만 `Resolved`다. 고정익, VTOL(19~24), 헬리콥터는 `Unsupported`다.
  - `src/modes.rs`. ArduPlane 표를 지운다. 모드 표는 `Firmware → ModeTable`이다.
  - `ops-vehicle`(`http.rs`의 `VehicleClass`, `readiness.rs`의 지원 판정, 명령 검증)과 `fleet-registry/src/vehicle.rs`(`AirframeKind`에서 `FixedWing`, `Vtol`을 지운다). `Unsupported` 기체도 지도와 목록에 텔레메트리와 함께 보인다. 명령은 `Unresolved`와 같은 자리(부록 A-7)에서 거부하고 사유는 `vehicle_unsupported { mav_type }`다. 임무·펜스 올리기도 같다.
  - `parity/error_semantics`에 `vehicle_unsupported` 한 줄. 생성 클라이언트 재생성.
- **검증.** 안전·계약. `unsupported_types_never_resolve`(고정익, VTOL 범위, 헬리콥터), `mode_table_has_no_plane`, `unsupported_vehicle_refuses_mode_verbs_and_uploads`.
- **끝.** 고정익·VTOL·헬리콥터 HEARTBEAT를 내는 기체에 어떤 모드 verb도 업로드도 나가지 않는다.

#### G4-19 지형 추종 고도 펼치기
- **기능.** MIS-35
- **의존.** G4-01, G4-05
- **만든다.**
  - `ops-mission/src/terrain_follow.rs`. `HomeGround { position: PlanPoint, ground_amsl_m: f64, above_ground_m: f64, source: HomeSource }`, `HomeSource { VehicleHome { at: Stamp }, PlannedTakeoff }`, `FollowConfig { clearance_ratio: f64, max_spacing_m: f64 }`. `follow(&[ExpandedItem], &HomeGround, &impl TerrainSource, &FollowConfig) -> Result<Vec<ExpandedItem>, Vec<PlanIssue>>`.
  - 지형·AMSL 항목을 home 상대 고도로 바꾼다. 구간은 G4-05 경로 표본과 `ceiling`을 읽는다. 선형 보간한 고도가 ceiling 위 "요청 지면 위 고도 × (1 − `clearance_ratio`)"(기본 0.2) 아래로 가면 점을 더 넣는다. 점 간격이 격자 해상도에 닿으면 그 구간을 ceiling 위 요청 고도로 평평하게 올린다. 항목 상한을 넘으면 `TooManyItems`다.
  - 측량, 회랑, 순찰, 월드 캡처의 경로 점도 같은 함수를 지난다. 지형 추종 측량은 촬영점마다 지면 위 고도가 같다. 월드 캡처에서는 `AltitudeMode::TerrainFollow(FollowConfig)`가 모든 프로필에 걸리는 조합 칸이다(정의 G4-08, 조합 G4-33).
  - 수직 datum. home 지면 표고는 지형과 같은 원천(GLO-30, EGM2008)에서 읽는다. 계획의 AMSL도 EGM2008로 읽는다. 기체 AMSL은 계산에 넣지 않고, home 지면 표고와 10 m 넘게 다르면 경고 `HomeAmslDisagrees`다.
  - `validate.rs`. `PlanIssue`에 `severity: Error | Warning`을 더한다. 코드 `TerrainUnknown { reason, point }`, `HomeUnknown`, `TerrainClearance { point, clearance_m }`(오류), `HomeAmslDisagrees`(경고). 지형·AMSL이 펼쳐지므로 `AltitudeFrameUnsupported`를 지운다.
  - `POST /api/ops/v1/missions/terrain-follow/preview`(`{ plan, lane_id, home? }` → 항목별 home 상대 고도, 구간별 최저 여유, 가정한 home). home을 주지 않으면 계획의 이륙점이다. 고도 그래프(G4-14, G4-28)가 쓴다.
  - 업로드 때 기체 HOME_POSITION으로 `HomeGround`를 만드는 연결은 G4-09다.
- **검증.** 안전·계약. `unknown_sample_refuses_never_zero`, `follow_never_dips_below_ceiling`(합성 능선), `vehicle_amsl_offset_does_not_move_items`(기체 AMSL이 30 m 틀려도 결과가 같다), `home_above_ground_lowers_relative`, `same_items_for_px4_and_ardupilot`.
- **끝.** 합성 능선 위 지형 추종 측량이 어느 구간에서도 ceiling 위 여유를 지키고, 지형이 빈 곳은 거부된다.

#### G4-20 V-World 공간 자료 층 받기와 보관
- **기능.** MIS-36
- **의존.** G3-05, G2-16
- **만든다.**
  - `ops-mission/src/vworld/`(`client.rs`, `layers.rs`, `store.rs`). V-World 2D 데이터 API 2.0 `GetFeature` 클라이언트 하나다(`https://api.vworld.kr/req/data`, `crs=EPSG:4326`, `geomFilter=BOX(..)`, 쪽 1000건). 키는 G3-05 지도 키를 요청마다 읽는다. 키를 기록과 오류 문장에 싣지 않는다. 배경지도 장소 찾기(G4-07)와 도로 피함(G4-04)도 이 클라이언트를 쓴다.
  - `layers.rs`. 상수 표 `LAYERS: [VworldLayer { id, name, kind }]`, `LayerKind { AirspaceBlocking, AirspaceAdvisory, Building, Road }`.
    - 막는 공역. `LT_C_AISPRHC` 비행금지구역, `LT_C_AISRESC` 비행제한구역, `LT_C_AISCTRC` 관제권, `LT_C_AISDNGC` 위험구역.
    - 알리는 공역. `LT_C_AISALTC` 경계구역, `LT_C_AISUAC` (UA)초경량비행장치공역, `LT_C_AISATZC` 비행장교통구역, `LT_C_AISMOAC` 군작전구역, `LT_C_AISPCA` 비행금지구역 사전협의구역, `LT_C_AISFLDC` 경량항공기이착륙장, `LT_P_AISHCSTRIP` 헬기장.
    - 건물. `LT_C_SPBD` 도로명주소 건물, `LT_C_BLDGINFO` 건축물정보. 도로. `LT_C_UPISUQ151`, `LT_L_MOCTLINK`.
  - 표 `spatial_regions(id, name, bbox, created_by, created_at)`, `spatial_layer_fetches(region_id, layer, fetched_at, source_updated_at, feature_count, status)`, `spatial_features(region_id, layer, feature_id, geometry, properties_json)`. 지역 하나는 100 km² 이하다. 받기는 지역을 2 km² 이하 상자로 나눠 상자·쪽마다 받는다. 같은 `feature_id`는 한 번만 둔다. 받기 작업은 한 번에 하나이고 진행은 스트림 `Ops(SpatialFetch)`다. 취소한 층은 `partial`이다.
  - 신선도. `fetched_at`이 설정 `map.airspace.max_age_days`(기본 28)를 넘으면 `stale`이다. `source_updated_at`은 응답에서 얻을 수 있을 때만 채운다.
  - 이 설정은 G3-04 지도 절(`MapSettings`)의 칸이다. G4-20이 칸을 더하고 지도 절 주인 단위 목록에 G4-20을 올린다. 값은 관리자만 바꾸고(G3-04 `PUT`은 관리자 전용) 바꾼 일은 감사에 남는다.
  - 속성은 받은 그대로 `properties_json`에 둔다. 공역 고도 한계와 건물 높이·층수의 속성 이름은 이 PR이 실제 키로 받은 응답을 보고 `layers.rs`에 적는다. 확인하지 못한 칸은 비우고 PR 본문에 적는다.
  - `POST /api/ops/v1/spatial/regions`(관리자, 감사), `GET /spatial/regions`(층별 받은 시각과 상태), `POST /spatial/regions/{id}/refresh`, `DELETE /spatial/regions/{id}`, `GET /spatial/features?kind=&bbox=`(운용자).
- **검증.** `fetch_splits_box_under_2km2`, `paging_stops_at_total`, `dedupe_by_feature_id`, `stale_after_max_age`, `key_never_logged`, `offline_answers_from_store_with_date`(127.0.0.1 가짜 V-World). 실제 V-World 호출은 CI에서 하지 않는다.
- **끝.** 오프라인 PC가 받아 둔 지역의 공역·건물 도형을 받은 날짜와 함께 준다.

#### G4-21 공역 검사와 업로드 거부 정책
- **기능.** MIS-37
- **의존.** G4-20, G4-19
- **만든다.**
  - `ops-mission/src/airspace.rs`. `AirspaceVerdict { hits: Vec<ZoneHit>, coverage: Coverage }`, `ZoneHit { layer, kind, zone_name, feature_id, step: StepRef, point_index }`, `Coverage { Verified { oldest_fetch }, Unverified { reason: NoData | MissingLayer { layer } | Stale { layer, fetched_at } | Partial { layer } } }`. `judge(&ExpandedPath, &SpatialStore, now) -> AirspaceVerdict`. 판정은 UTM-K로 투영한 수평 교차(점이 안에 있음, 구간이 지남)다. 층 속성의 고도 한계는 G4-20이 확정하기 전까지 쓰지 않는다.
  - `validate.rs` 코드 `AirspaceProhibited`(오류), `AirspaceAdvisory`(경고), `AirspaceUnverified`(오류).
  - 업로드 정책 `AirspacePolicy::decide(verdict, permit, ack) -> Result<AirspaceRecord, AirspaceRefusal>`. 요청 칸은 `airspace_permit: Option<Permit>`, `airspace_unverified_ack: bool`이다. `Permit { number, note }`는 이 PR이 `crates/ops-api/src/permit.rs`에 정의한다. 고도 상한 승인(G4-36)과 운용 명령 고도 승인도 이 타입을 쓴다. 막는 층에 걸리면 승인 번호가 있어야, 확인 못 함이면 ack가 있어야 지난다. `AirspaceRecord`(걸린 구역, 승인 번호, ack, 자료 날짜, 행위자)는 업로드 기록과 감사로 간다. 업로드에 꽂는 일은 G4-09다.
  - 승인 번호와 ack는 운용자 누구나 넣는다(사용자 결정 2026-12-09). 관리자 권한을 요구하지 않는다. 대신 감사 기록에 행위자, 번호, 걸린 구역, 기체 sysid가 남는다.
- **검증.** 안전·계약. `prohibited_point_and_crossing_leg_found`, `advisory_does_not_block`, `missing_layer_is_unverified_never_clear`, `stale_layer_is_unverified`, `permit_and_ack_pass_with_record`, `operator_permit_accepted_and_audited`(관리자가 아닌 운용자의 승인 번호가 지나고 감사 행에 행위자와 sysid가 있다).
- **끝.** 관제권을 지나는 경로는 승인 번호 없이 정책을 지나지 못하고, 자료 없는 지역은 확인 없이 지나지 못한다.

#### G4-22 임무 안전 설정과 올리기
- **기능.** MIS-38
- **의존.** G4-01, G4-05, G2-17, G5-16, G4-21, G2-14
- **만든다.**
  - `ops-mission/src/plan.rs`의 `SafetyProfile { rtl_alt_m: Option<f64>, rally: Vec<RallyPoint>, link_loss: Option<LinkLossPrefill>, battery: Option<BatteryReserve>, fence_action: Option<FenceAction> }`. 칸마다 `#[serde(default)]`라 판 1 문서의 빈 `{}`는 모든 칸을 비운 것으로 읽는다. `LinkLossPrefill`은 화면의 미리 채움일 뿐이고 `off`와 `keep_vehicle`을 담지 못한다. `BatteryReserve { min_percent, action: Rtl | Land }`. 집결점은 10개까지다(`TooManyRallyPoints`).
  - 링크 손실 동작은 운용자가 기체마다 고른다(조정자 결정 C1). 선택은 `rtl`, `land`, `continue`(임무 계속), `off`(GCS 링크 손실 페일세이프 없음), `keep_vehicle`(기체 값을 그대로 두고 기록해 대조)이다. 업로드와 안전만 올리기 요청의 `link_loss`가 정본이다. 없으면 422 `link_loss_required`다. `off`와 `keep_vehicle`은 같은 값을 다시 적은 `confirm_link_loss`가 있어야 하고 감사에 남는다. 올린 뒤의 실제 값이 임무 끝에서 링크 손실을 끝없이 무시하게 하면 요청의 `ack_warnings`에 `mission_end_ignores_link_loss`가 있어야 지난다.
  - RC 손실은 선택이 아니다. 모든 올리기가 RC 페일세이프를 RTL로 켜고, GCS가 조종하는 모드에서만 RC 손실을 무시한다. ArduCopter 4.5, 4.6의 일시정지(BRAKE)에서도 GCS 링크 손실 동작이 나도록 `FS_OPTIONS` bit4를 끈다.
  - `src/safety/params.rs`. 펌웨어별 표 `(Firmware, 이름 유무, 선택) → [ParamWrite]`. 읽기만 하는 전제는 판마다 타입 있는 표 하나(`src/safety/table.rs`)에 둔다. 표가 없는 판은 올리지 않는다. 지렛대 시험이 코드 표와 설계 표가 이름마다 같음을 본다. 비트 마스크 파라미터는 읽고, 소유한 비트만 바꾸고, 다시 쓴다. 다른 비트는 기체 값을 그대로 둔다.
    - ArduPilot. `RTL_ALT`(cm) 또는 `RTL_ALT_M`(목록에 있는 쪽), `BATT_FS_LOW_ACT`·`BATT_LOW_MAH`(`BATT_CAPACITY`로 환산, 0이면 `battery_capacity_unknown`). RC는 `FS_THR_ENABLE`=1, `FS_OPTIONS` bit0 끔, bit2 켬이다. 링크 손실은 선택에 따라 `FS_GCS_ENABLE`(1, 5, 0), `FS_GCS_TIMEOUT`, `FS_OPTIONS` bit1(`continue`만 켬)과 bit4 끔이다. GCS sysid 255, `RTL_ALT_TYPE` 0을 전제로 읽는다.
    - PX4 1.18. `RTL_RETURN_ALT`, `COM_LOW_BAT_ACT`·`BAT_CRIT_THR`(`BAT_EMERGEN_THR`보다 크고 `BAT_LOW_THR`보다 작아야 한다). RC는 `NAV_RCL_ACT`=2, `COM_RCL_EXCEPT` bit1·bit2 켬, 나머지 정의된 비트 끔이다. 링크 손실은 선택에 따라 `NAV_DLL_ACT`(2, 3, 0), `COM_DL_LOSS_T`, `COM_DLL_EXCEPT` bit0(`continue`만 켬)이다. `COM_RC_IN_MODE`가 RC를 보지 않는 값이면 거부한다.
    - 표에는 SITL에서 읽어 확인한 이름과 값만 둔다. 표의 이름은 재부팅을 요구하지 않는다.
  - `src/safety/push.rs`와 `src/safety/mod.rs`. 두 단계다. `prepare_safety`는 읽기만 한다. 쓰기 계획, 전제 조건, 복귀 모형, 복귀 목적지 후보, 경고를 낸다. `push_safety`는 파라미터(fleet-setup 차례를 쥐고 G5-16 쓰기 함수) → 집결점(`MAV_MISSION_TYPE_RALLY`. G2-10 트랜잭션에 집결점 코덱을 더한다) → 온보드 펜스(G2-17 올리기, `fence_action`) → 모두 다시 읽어 대조다. 같은 값은 쓰지 않는다. 쓸 값이 있을 때만 쓰기마다 바로 전에 `ArmedGuard(MissionSafetyPush)`를 다시 판정한다. `crates/ops-api/src/guard.rs`에 `MissionSafetyPush`를 더한다(명세 부록 B 결정(2026-12-09 셋째)). 펌웨어 판을 모르면 올리지 않는다. 성공 결과는 증표 `SafetyPushed`이고 안의 `SafetyApplied`는 칸마다 쓴 값, 원래 값, 판정에 쓴 전제 값이다.
  - 파라미터 읽기는 이름마다 세 번까지 시도하고, 같은 기체의 준비 상태 읽기와 `VehicleTurns` 한 줄로 차례를 선다.
  - 마지막으로 성공한 안전 설정을 펌웨어 종류, 판과 함께 기체마다 저장한다(`mission_safety` 표). `verify_safety`는 그 값을 기체에서 다시 읽어 대조한다. GCS가 임무를 시작하거나 임무 모드로 바꾸거나 임무 모드에서 시동을 걸 때(`mission_start`, `set_mode` AUTO/MISSION, `continue`, 임무 모드의 `arm`) `ops-vehicle` 명령 발행이 `ops-api` 포트 `SafetyVerify`로 대조하고, 다르거나 모르면 409 `safety_unverified`로 거부한다. 패드 순서의 재개는 대조가 영구히 실패하면 멈추고 이유를 보이며, 일시 실패면 5 s마다 많아야 한 번 다시 시도한다.
  - 검사 `RtlBelowTerrain`. 경유점과 집결점에서 복귀 목적지로 가는 직선을 G4-05 경로 표본으로 보고, 복귀 고도가 ceiling 위 여유를 못 지키면 오류다. 복귀 고도를 비웠으면 prepare가 읽은 기체 값으로 본다. 펜스가 복귀를 끊을 수 있으면 받아들임이 필요한 경고 `rtl_fence_not_judged`를 낸다. 복귀선과 펜스의 판정은 G4-37이다. 복귀가 내려앉지 않고 머무는 설정은 배터리 페일세이프가 착륙시킬 때만 받아들임 경고 `rtl_hover_forever`로 지나고 아니면 거부한다. 표의 이름은 판마다 파라미터 설명 묶음(PX4 1.18은 이름 목록)과 대조한다. 업로드는 펌웨어 빌드를 기록하고 시작 전 대조가 비교한다.
  - 경로 둘. `POST /api/ops/v1/vehicles/{sysid}/mission/safety/preview`(읽기만, 쓰기 계획과 경고), `POST /api/ops/v1/vehicles/{sysid}/mission/safety`(안전만 올리기. 다른 도구가 올린 임무 앞에 쓴다. 요청에 `ack_warnings?`가 있다). 운용자 권한이다.
  - `simi-mavlink/src/profile.rs`의 `FirmwareBuild`(AUTOPILOT_VERSION의 판 전체와 git 해시)와 `fleet-setup/src/params/fetch.rs`의 `firmware_build`.
  - PX4 SITL 스택에 가상 RC를 둔다. `px4.toml`이 `COM_RC_IN_MODE` 2를 주고 e2e 하네스가 MANUAL_CONTROL을 흘린다(`parity/observer/virtual_rc.py`).
  - 업로드에 꽂는 일은 G4-09다. 고도 상한은 G4-36이다.
- **검증.** 안전·계약. `b_site_mission_safety_push`, `safety_readback_mismatch_is_error`, `equal_values_not_written`, `rtl_below_ridge_found`, `link_loss_choice_table`(두 펌웨어, 다섯 선택), `rc_failsafe_always_enforced`, `bitmask_write_keeps_other_bits`(`FS_OPTIONS`, `COM_DLL_EXCEPT`, `COM_RCL_EXCEPT`), `missing_param_refuses_before_any_write`, `link_loss_required_refused`, `link_loss_confirm_required`, `mission_end_warning_needs_ack`, `unverified_start_is_safety_unverified`, `arm_in_mission_mode_verifies_safety`, `premise_table_matches_design`, `every_premise_change_refuses`, `rtl_fence_warning_when_fence_can_act`, `px4_cone_follows_firmware_formula`, `table_names_exist_in_release_metadata`, `rtl_hover_refused_when_battery_never_lands`, `px4_landing_destination_is_lower_of_land_and_home`, `verify_refuses_other_build`, 운용 시나리오 `mission_safety_push.py`(ArduPilot·PX4. 관찰자가 읽은 파라미터, 링크 손실 값, 집결점이 프로필과 같다. PX4는 가상 RC를 멈추면 임무 중 RTL로 간다).
- **끝.** 두 펌웨어 SITL에서 안전 설정과 고른 링크 손실 값이 쓰이고 관찰자 값으로 확인된다. 같은 설정을 다시 올리면 아무것도 쓰지 않는다. Simi가 올리고 대조하지 못한 기체에서는 GCS가 임무를 시작하지 않는다.

#### G4-36 임무 고도 상한
- **기능.** 없음(부록 C-9, 계획 결정 27)
- **의존.** G4-05, G4-21, G4-22, G2-14, G3-04
- **만든다.**
  - 고도 상한(사용자 결정 2026-12-09). 고정 상한은 코드에 없다. 항우연처럼 고고도 비행 승인을 받는 고객이 있기 때문이다. 상한은 설정 `map.altitude.default_max_agl_m`(기본 150)이다. 이 칸은 G3-04 지도 절(`MapSettings`)에 있고, G4-20의 `map.airspace.max_age_days`와 같게 이 PR이 칸을 더하고 지도 절 주인 단위 목록에 G4-36을 올린다. 기본값은 관리자만 바꾼다(G3-04 `PUT`은 관리자 전용). 바꾼 일은 감사에 남는다.
  - 검사 `AboveAltitudeLimit { point, agl_m, limit_m }`(오류)는 펼친 경로의 점과 구간 표본, G4-22의 복귀 직선마다 지면 위 고도(G4-05 지형 기준)를 본다. home 상대 임무라도 표본의 지형을 모르면 409 `terrain_unknown { reason, point }`로 거부한다. 모르는 표고를 0 m로 채우지 않는다(C-7과 같은 규칙).
  - 업로드 정책 `AltitudePolicy::decide(issues, permit) -> Result<AltitudeRecord, AltitudeRefusal>`은 공역(G4-21)과 같은 모양이다. 요청 칸 `altitude_permit: Option<Permit>`(G4-21이 정의한 타입)가 있으면 지난다. 승인 번호는 운용자 누구나 넣고, `AltitudeRecord`(최고 지면 위 고도, 그때의 상한, 승인 번호, 행위자)는 업로드 기록과 감사로 간다. 월드 캡처 프로필과 재촬영 계획도 이 상한을 읽기만 한다.
  - 운용 명령의 고도 상한. 고도를 정하는 verb(takeoff, goto, change_altitude)의 `alt_m`(home 상대)이 설정 상한을 넘으면 `RejectReason::AltitudeAboveLimit { limit_m }`로 거부한다. 요청에 `altitude_permit: Option<Permit>`가 있으면 보내고 번호를 감사에 남긴다. 판정은 `ops-vehicle` 명령 검증(G2-14)이 하고, 상한 값은 조립 코드가 `ops-api` 포트 `AltitudeLimit`로 꽂는다. 명세 OPS-09의 옛 고정 범위(1~150 m)는 없다.
  - 업로드에 꽂는 일은 G4-09다.
- **검증.** 안전·계약. `altitude_above_limit_needs_permit`, `raised_limit_passes_without_permit`(상한을 400 m로 올리면 300 m 계획이 승인 번호 없이 지난다), `altitude_permit_audited`, `altitude_terrain_unknown_refuses_never_zero`, `command_altitude_above_limit_needs_permit`(goto 고도가 상한을 넘으면 승인 번호 없이 거부되고, 번호가 있으면 감사 행에 남는다).
- **끝.** 기본 상한을 넘는 계획과 명령은 승인 번호 없이 지나지 못하고, 상한을 올리면 승인 없이 지난다.

#### G4-37 복귀 경로와 펜스 판정
- **기능.** 없음(부록 C-7, G4-22 조정자 결정 2026-12-11 F2)
- **의존.** G4-22, G2-16, G2-17, G4-05
- **만든다.**
  - 왜 따로 두는가. G4-22는 복귀선이 켜진 펜스 안에 머무는지 판정하지 않고, 펜스가 복귀를 끊을 수 있으면 받아들임이 필요한 경고 `rtl_fence_not_judged`만 낸다. 판정에는 G4-22 범위 밖의 일이 셋 있다. 펌웨어마다 다른 침범 규칙(ArduCopter 원, 다각형 포함·제외, `FENCE_OPTIONS` bit1 합집합, 최저 고도와 기준 틀, 100 m 포기 거리. PX4 `GF_MAX_HOR_DIST`, `GF_MAX_VER_DIST`, 온보드 다각형·원), prepare에서 기체 펜스를 내려받아 해석하는 일, 시작 전 대조가 펜스 기하를 보는 일이다. 그래서 설계 우선(L3) 단위로 떼었다.
  - `ops-mission/src/safety/fence_rtl.rs`. G4-22 복귀 판정(`safety/rtl.rs`)의 모든 복귀선(출발점과 목적지 후보, 복귀 고도 모형)을 켜질 수 있는 펜스마다 본다. 원 펜스는 home 둘레 `FENCE_RADIUS`, 다각형은 펜스 단계면 G2-16 등록부의 기하, 아니면 기체에서 내려받아 해석한 기하다. 최저 고도 펜스는 `FENCE_ALT_MIN`(4.7은 `FENCE_ALT_MIN_TP` 틀)과 `RTL_ALT_FINAL`의 머무는 고도를 본다. PX4 `GF_MAX_VER_DIST`는 모든 후보의 복귀 고도와 비교한다. 침범 동작이 0(ArduPilot 보고만)이거나 PX4 0·1이면 보지 않는다.
  - 결과. 복귀선이 모두 펜스 안이면 `rtl_fence_not_judged` 경고를 내지 않는다. 한 직선이라도 나가면 오류 `RtlLeavesFence { point, target, fence }`이고, 오류로 막을지 받아들임 경고로 둘지는 설계가 정한다. 판정할 수 없는 경우(기체 펜스를 해석하지 못함, 알 수 없는 침범 동작)는 G4-22 경고가 남는다.
  - 시작 전 대조(`verify_safety`)가 온보드 펜스 기하의 해시를 기록과 비교한다. PX4는 펜스 기하의 대용 파라미터가 없어 G4-22에서는 비교하지 못했다(G4-22 H7). 집결점 목록도 같은 길로 비교한다(검증 1 N1).
- **검증.** 안전·계약. `rtl_line_leaving_keep_in_found`, `rtl_line_crossing_keep_out_found`, `circle_fence_radius_judged`, `fence_floor_against_final_altitude`, `px4_max_vertical_against_return_altitude`, `rtl_inside_fences_drops_warning`, `unreadable_vehicle_fence_keeps_warning`, `start_check_compares_onboard_fence`.
- **끝.** 켜진 펜스가 복귀를 끊을 수 있는 업로드는 판정되고, `rtl_fence_not_judged`는 판정할 수 없는 경우에만 남는다. 업로드 뒤 다른 도구가 바꾼 온보드 펜스는 GCS가 시작하는 임무를 막는다.

#### G4-23 월드 캡처 구조물 고리와 벽면 패스
- **기능.** MIS-39
- **의존.** G4-08, G4-20, G4-06
- **만든다.**
  - `ops-mission/src/buildings.rs`. `Building { footprint: Vec<PlanPoint>, height: StructureHeight, source: BuildingSource }`, `StructureHeight { m, basis: Measured | EstimatedFromFloors { floors } }`, `BuildingSource { WorldPackage { id }, Vworld { layer, feature_id, fetched_at }, Manual }`. `buildings_in(site, &WorldPackages, &SpatialStore) -> Vec<Building>`. 원천 순서는 월드 패키지 건물 층 → V-World 건물 층(G4-20) → 없음이다. 층수만 있으면 층 높이 3.3 m로 어림한다. `POST /api/ops/v1/missions/world-capture/buildings`(`{ site }` → 후보 건물과 원천).
  - `src/survey/structure.rs`. `StructureCapture { building: Building, rings: RingSpec { standoff_m, vertical_overlap, top_pitch_deg }, facades: Vec<FacadePass { wall: [PlanPoint; 2], standoff_m }> }`. `plan_rings`는 윤곽을 `standoff_m`만큼 부풀린 경로를 높이에 따라 여러 고리로 두고, 고리마다 고도와 짐벌 각을 벽면 GSD와 위아래 겹침 목표에 맞춘다. 기수는 건물 쪽을 본다(ROI 또는 항목 yaw, 펌웨어 지원 표를 따른다). `plan_facade`는 벽 평면에서 세로 지그재그이고 짐벌은 수평이다. 기본은 끔이다.
  - `CaptureProfile::BuildingOrbit(StructureCapture)` 변형을 G4-08의 프로필 enum에 더한다. 건물 고리는 따로 도는 칸이 아니라 월드 캡처 프로필 하나다. 다른 프로필과의 조합은 G4-33이다.
  - 여유 검사 `StructureClearance`. 고리·벽면 경로가 대상 윤곽에서 최소 거리, 이웃 건물의 윤곽과 높이, 지형 ceiling을 지키지 못하면 오류다.
  - G4-08 `CaptureQuality`의 `Roof`, `Facade` 면을 채운다. 벽면을 고리별로 표본해 GSD, 겹침, 본 사진 수를 센다.
- **검증.** 계산. `ring_gsd_meets_target_per_ring`, `ring_keeps_standoff_from_neighbour`, `building_source_order`, `estimated_height_marked`, `facade_pass_vertical_overlap`, `quality_reports_facade_gsd`.
- **끝.** 건물 둘이 있는 현장에서 자료로 찾은 건물마다 고리가 생기고, 품질 보고가 벽면 GSD를 보인다.

#### G4-24 순찰 경로
- **기능.** MIS-40
- **의존.** G4-09, G4-22
- **만든다.**
  - `ops-mission/src/patrol.rs`. `PatrolIntent { points: Vec<PatrolPoint>, repeat: Repeat, speed_mps: Option<f64> }`, `PatrolPoint { id: PointId, position, alt: PlanAltitude, dwell_s, actions: Vec<PatrolAction> }`, `PatrolAction { Photo, VideoStart, VideoStop, Gimbal { pitch_deg, yaw_deg }, Yaw { deg } }`, `Repeat { Times(u16), UntilStopped }`. `MissionIntent::Patrol`.
  - 펼치기. 점마다 경유점, 머물기(`LoiterTime`), 동작 명령이다. `Times(n)`은 풀어 쓴다. 항목 상한을 넘으면 ArduPilot은 `DO_JUMP` 반복으로 줄이고 PX4는 `TooManyItems`다. `UntilStopped`는 ArduPilot `DO_JUMP`(반복 −1)만이고 안전 설정에 배터리 동작이 있어야 한다.
  - 검사 코드 `PatrolLoopNeedsBatteryAction`, `PatrolLoopFirmwareUnsupported`, `DuplicatePatrolPointId`.
  - 펼친 결과의 `PatrolMap { seq → (point_id, lap) }`을 업로드 기록(`mission_uploads.patrol_map`)에 싣는다. 회차 기록(G6-16)이 쓴다.
- **검증.** 계산. `times_unrolled_for_px4`, `long_patrol_uses_jump_on_ardupilot`, `loop_needs_battery_action`, `patrol_map_matches_wire_seq`. 운용 시나리오 `patrol_two_laps.py`(ArduPilot. 관찰자가 점마다 MISSION_ITEM_REACHED를 두 번 본다).
- **끝.** 두 바퀴 순찰을 SITL이 끝내고, 업로드 기록의 점 짝이 관찰자가 본 도착과 맞는다.

#### G4-25 회랑 임무
- **기능.** MIS-41
- **의존.** G4-03, G4-19
- **만든다.** `ops-mission/src/survey/corridor.rs`(옛 `corridor_survey_planner.py`를 옮긴다. `plan_corridor(centerline, width_m, CameraModel 또는 passes, overlap, alt) -> SurveyLines`. 오류 `CorridorCenterlineInvalid`, `CorridorOffsetCollapsed`, `TooManyItems`). `MissionIntent::Corridor { centerline, width_m, capture, alt, path }`(측량 의도처럼 기하가 바뀐 `path`는 묵은 것이다). `POST /api/ops/v1/missions/survey/corridor`. fixture 덤프 `parity/fixtures/dump/corridor.py`와 `parity/fixtures/corridor/*.json`.
- **검증.** 계산. `corridor_matches_python`(좌표 1 mm), `corridor_rejects_collapsed_offset`, `corridor_terrain_follow`.
- **끝.** 같은 중심선과 폭에서 옛 계획기와 같은 패스가 나온다.

#### G4-26 경계·선 파일 들여오기
- **기능.** MIS-43
- **의존.** G2-16
- **만든다.**
  - `ops-mission/src/shapes/`(`kml.rs`, `kmz.rs`, `shp.rs`, `geojson.rs`, `dxf.rs`, `limits.rs`). `ImportedShape { name, kind: Polygon | Polyline | Point, points: Vec<PlanPoint>, properties }`, `ShapeImport { shapes, dropped_z: bool, crs }`. 닫힌 거부 `ImportRefusal { FileTooLarge, ArchiveTooLarge, TooManyEntries, UnsupportedFormat, CrsRequired, CrsUnsupported { crs }, TooManyFeatures, TooManyVertices { index }, InvalidGeometry { index } }`.
  - 상한은 파일 20 MiB, 압축을 푼 합 100 MiB, 압축 항목 64개, 도형 5000개, 도형마다 꼭짓점 20000개다. 압축 풀기는 읽으면서 바이트를 세고 상한에서 멈춘다.
  - `simi-geo/src/crs.rs`. EPSG 4326, 5179, 5185~5188 사이 변환. SHP는 `.prj`로, DXF와 `.prj` 없는 SHP는 요청의 `crs`로 정한다.
  - `POST /api/ops/v1/shapes/import`(multipart, 선택 칸 `crs`). 저장하지 않으므로 감사하지 않는다.
- **검증.** `each_format_reads_fixture`, `kmz_zip_bomb_stops_at_limit`, `dxf_without_crs_refused`, `shp_prj_5186_matches_pyproj`(1 cm, fixture), `too_many_vertices_refused`.
- **끝.** 다섯 형식의 시험 파일이 같은 WGS84 도형으로 들어오고, 압축 폭탄은 상한에서 멈춘다.

#### G4-27 비행 전 시뮬 리허설 요청
- **기능.** MIS-44
- **의존.** G4-09, G5-20
- **만든다.**
  - `sim-api/src/rehearsal.rs`. `RehearsalRequest { id, wire_items, safety: SafetyProfile, firmware, design_ref, world: WorldRef, home, fences, airspace_zones, wind: Option<WindA1> }`, `WorldRef { Package { id }, PublicBase { extent } }`, `RehearsalResult { outcome: Completed | Failed { event }, min_terrain_clearance_m, min_structure_clearance_m, fence_breaches, airspace_hits, landing_battery_pct, duration_s, run_id }`, trait `RehearsalPort`. feature `client`의 HTTP 클라이언트.
  - GCS가 Studio를 부른다. 짝짓기(G5-19)에서 고정한 Studio 인증서와 주소를 쓰고 GCS 신원 인증서로 상호 TLS를 맺는다. 짝짓기가 Studio 주소를 남기지 않으면 이 PR이 짝짓기 기록에 칸을 더한다.
  - `ops-mission/src/rehearsal.rs`. 표 `rehearsals(id, library_key, revision, lane_id, sysid, requested_by, requested_at, status, result_json)`. 요청은 업로드와 같은 펼치기, 지형 추종, 안전 설정 값을 만들지만 기체에 쓰지 않는다. `POST /api/ops/v1/missions/{key}/rehearsals`(`{ revision, lane_id, sysid }`), `GET /api/ops/v1/missions/{key}/rehearsals`, 진행은 스트림 `Ops(Rehearsal)`.
  - 업로드 응답과 기록에 같은 revision, 구간, 기체의 마지막 리허설 `none | passed | failed`를 싣는다. `failed`면 업로드 요청에 `rehearsal_failed_ack`가 있어야 한다.
- **검증.** 안전·계약. `rehearsal_result_recorded`(127.0.0.1 가짜 Studio), `upload_after_failed_rehearsal_needs_ack`, `no_studio_upload_says_not_rehearsed`, `studio_pin_mismatch_refused`.
- **끝.** 가짜 Studio가 돌려준 실패가 업로드 응답에 실리고, 확인 없이 올라가지 않는다.

#### G4-28 안전 설정, 공역, 지형 추종 화면
- **기능.** 없음(부록 B)
- **의존.** G4-13, G4-14, G4-19, G4-21, G4-22, G4-36
- **만든다.** `web/apps/gcs/src/plan/safety/`(안전 탭, 집결점 지도 편집), `src/plan/airspace/`(공역 지도 층, 검사 줄의 공역 이슈, 공역·고도 승인 번호와 확인 입력), 고도 그래프의 지형 기준 미리보기와 구간 여유, 설정 창 지도 절의 공역 지역 받기·목록.
- **검증.** 화면. `airspace_unverified_never_shows_clear`, `terrain_unknown_blanks_clearance`(vitest).
- **끝.** 화면에서 안전 설정을 넣고 공역 판정을 본 뒤 올린다.

#### G4-29 순찰, 회랑, 구조물 촬영, 파일 들여오기, 리허설 화면
- **기능.** 없음(부록 B)
- **의존.** G4-15, G4-16, G4-23, G4-24, G4-25, G4-26, G4-27
- **만든다.** `src/plan/patrol/`(점, 동작, 반복), `src/plan/corridor/`, `src/plan/world_capture/structures/`(후보 건물과 원천, 고리 미리보기, 품질 보고), `src/plan/import/`(파일 끌어 놓기, 좌표계 고르기, 도형을 구역·펜스·중심선·순찰 점으로 쓰기), `src/plan/upload/rehearsal/`.
- **검증.** 화면. `crs_required_asks_operator`, `rehearsal_failed_requires_ack`(vitest).
- **끝.** 화면에서 파일로 받은 선형으로 회랑을 만들고, 순찰을 리허설한 뒤 올린다.

#### G4-30 경유점 템플릿
- **기능.** MIS-45
- **의존.** G4-02 (G4-17 뒤라는 순서는 화면 보류 동안 풀었다. 기술 의존은 앞의 단위뿐이다. 2026-12-23)
- **만든다.** 표 `mission_templates(key, name, steps_json, anchor, revision, updated_by, updated_at)`. `MissionTemplate { steps: Vec<PlanStep>, anchor: PlanPoint }`. 넣기는 기준점 차이만큼 위치를 옮긴 보통 명령으로 풀려 계획 검사를 그대로 지난다. `/api/ops/v1/mission-templates`(`GET`, `POST`, `PATCH /{key}`에 `base_revision`, `DELETE /{key}`), `POST /mission-templates/{key}/instantiate`(`{ anchor }` → `Vec<PlanStep>`).
- **검증.** `instantiate_moves_positions_by_anchor`, `template_patch_conflicts`.
- **끝.** 저장한 동작 묶음이 다른 현장의 계획에 기준점만 바꿔 들어간다.

#### G4-31 여러 기체 4D 충돌 회피
- **기능.** MIS-46
- **의존.** G4-03 (G4-17 뒤라는 순서는 화면 보류 동안 풀었다. 기술 의존은 앞의 단위뿐이다. 2026-12-23)
- **만든다.** `ops-mission/src/separation_4d.rs`. `Timeline { lane, samples: Vec<(t_s, PlanPoint, alt_m)> }`(속도와 머무는 시간, 상수 가속 모델), `conflicts_4d(&[Timeline], min_h_m, min_v_m) -> Vec<Conflict4d { lanes, t_s, distance_m }>`, `suggest(&[Timeline]) -> Vec<Suggestion { StartDelay { lane, s } | AltitudeLayer { lane, alt_m } }>`. G4-03 구간 이격과 시간 이격 예외는 그대로 두고 그 뒤에 더한다. `POST /api/ops/v1/missions/separation-4d`.
- **검증.** 계산. `crossing_paths_conflict_only_when_simultaneous`, `start_delay_clears_conflict`.
- **끝.** 공간으로 겹치지만 시간으로 떨어진 두 구간이 충돌로 나오지 않는다.

#### G4-32 템플릿과 4D 이격 화면
- **기능.** 없음(부록 B)
- **의존.** G4-29, G4-30, G4-31
- **만든다.** `src/plan/templates/`(목록, 저장, 넣기), `src/plan/separation_4d/`(시간 막대와 충돌 구간, 제안 적용).
- **검증.** 화면. `template_insert_runs_plan_check`(vitest).
- **끝.** 화면에서 템플릿을 넣고 4D 충돌 제안을 적용한다.

#### G4-33 월드 캡처 프로필 조합
- **기능.** MIS-47
- **의존.** G4-08, G4-19, G4-22, G4-23, G4-36
- **만든다.**
  - `ops-mission/src/survey/profiles.rs`. `CaptureProfile`에 `CrossGrid(GridSpec)`, `QualityGuidedRevisit { request: ReshootRequestId }`(id 타입은 G4-06)를 더해 여섯 프로필(연직, 교차 격자, 다섯 방향 사선, 건물 고리, 지형 추종 조합 칸, 품질 유도 재방문)을 한 현장 계획에서 조합한다. G4-08의 `AltitudeMode`는 모든 프로필에 걸리는 조합 칸이다.
  - `compose(&[CaptureProfile], AltitudeMode) -> CapturePlan { segments: Vec<Segment { profile, items }>, sorties: Vec<SortieSplit>, quality: CaptureQuality }`. 순서는 연직 → 교차 → 사선 → 고리 → 재방문이다. 같은 자리(거리 허용 1 m, 짐벌 각 허용 5°)의 촬영점은 하나로 합친다. 배터리 어림(G4-22 `BatteryReserve`)을 넘으면 소티를 나눈다. 업로드 기록의 `CaptureManifest`에 프로필 표지가 붙는다.
  - 고도에 고정 상한을 두지 않는다. 프로필은 GSD 목표에서 고도를 계산하고, G4-36 고도 상한을 넘으면 계획 문제 `AboveAltitudeLimit`을 낸다. 승인 번호는 업로드 정책(G4-36)이 받는다.
  - 품질 보고는 프로필 합집합으로 센다. 면마다 어느 프로필이 시점을 보탰는지 적는다.
  - `QualityGuidedRevisit`는 G4-34가 승인한 요청만 받는다.
  - 다섯 방향 띠 개념은 OpenFlyScan(Apache-2.0)을 참고한다. 코드를 옮기면 NOTICE를 단다.
- **검증.** 계산. `compose_dedups_shared_points`, `cross_grid_headings_orthogonal`, `five_dir_has_four_obliques_and_nadir`, `terrain_follow_applies_to_every_profile`, `sortie_split_respects_battery`, `quality_counts_union_of_profiles`, `no_fixed_altitude_cap_in_profiles`(상한을 400 m로 올리면 300 m 촬영 계획이 문제 없이 나온다). fixture `parity/fixtures/world_capture/profiles_*.json`(합성 현장 셋).
- **끝.** 연직+사선+고리 조합이 한 계획으로 나오고, 품질 보고가 프로필별 기여를 보이며, 지형 추종이 모든 프로필에 걸린다.

#### G4-34 재촬영 요청 계약, GCS 안전 검증, 운용자 승인
- **기능.** MIS-48
- **의존.** G4-06, G4-21, G4-22, G4-23, G4-33, G4-36
- **만든다.**
  - `world-api/src/reshoot.rs`. G4-06이 둔 `ReshootRequestId` 옆에 `ReshootRequest`(핵심 데이터 모양)와 `parse`(크기 상한, 좌표 범위, 값 범위 검사). Studio와 같은 형식 시험 파일 `world-api/tests/fixtures/reshoot-minimal.json`.
  - `ops-mission/src/reshoot.rs`. `intake(request) -> ReshootPlan { mission: MissionPlan, kept: Vec<TargetId>, dropped: Vec<(TargetId, DropReason)>, issues: Vec<PlanIssue> }`. 대상마다 시점은 경유점과 짐벌·yaw로, 띠는 짧은 평행 측선으로 바꾼다. 영역만 있는 대상은 국소 연직+4방향 격자를 만든다. 그다음 업로드와 같은 검사(G4-19 지형 추종, G4-21 공역, G2-16 펜스, G4-23 구조물 여유, G4-22 안전 설정, G4-36 고도 상한, 항목 상한)를 지난다. 지나지 못한 대상은 이유와 함께 뺀다(`TerrainUnknown`, `Airspace`, `Fence`, `Clearance`, `OverBudget`, `AltitudeOutOfRange`). 대상 하나를 빼느라 다른 대상의 검사를 건너뛰지 않는다.
  - 고도. 고정 상한은 없다. G4-36 기본 상한을 넘는 대상은 빼지 않고 `NeedsAltitudeApproval`로 표시한다. 운용자가 승인할 때 승인 번호를 넣어야 그 대상이 남고, 번호는 공역 차단 풀기와 같이 감사 기록에 남는다. `AltitudeOutOfRange`는 요청 예산의 고도 범위 밖일 때만 쓴다.
  - 공역 비대칭은 의도다. 막는 공역에 걸린 대상은 재촬영 요청에서 빼고, 고도 상한과 달리 승인 번호로 되살리는 길을 두지 않는다. 분석기가 만든 제안에 공역 차단 풀기를 섞지 않기 위해서다. 그 자리를 꼭 찍어야 하면 운용자가 보통 계획을 만들어 G4-21 승인 번호로 올린다(G4-09 업로드 정책, 공역 승인 번호는 운용자 누구나 넣는다).
  - 들어오는 길은 셋이고 모두 같은 `intake`를 지난다. 현장 분석기(G6-20)는 조립 코드가 프로세스 안에서 부른다. 파일은 아래 API로, 짝지은 Studio는 8443 리스너(G5-19)로 들어온다.
  - 표 `reshoot_requests(id, world, round, received_at, source, body_json, status)`. 상태는 `Received → Planned → Approved | Rejected`이다. 승인 기록 `ReshootApproval { request, operator, at, accepted: Vec<TargetId>, altitude_permit: Option<Permit>, note }`. 승인은 운용자 권한이고 감사 기록에 sysid가 남는다. 승인된 임무는 보관함에 출처 `Reshoot { request }`로 들어간다. 업로드는 승인 기록이 있는 재촬영 임무만 받는다. 자동 업로드 경로는 없다.
  - `POST /api/ops/v1/reshoot-requests`(파일), `GET /reshoot-requests/{id}/plan`, `POST /reshoot-requests/{id}/approve`, `POST /reshoot-requests/{id}/reject`.
- **검증.** 안전·계약(독립 검토 에이전트 하나). `reshoot_never_uploads_without_approval`, `target_in_prohibited_airspace_dropped_with_reason`, `terrain_unknown_target_dropped_never_zero`, `every_kept_target_passes_upload_checks`, `region_only_target_gets_local_grid`, `approval_audited_with_sysid`, `request_fixture_parses_same_as_studio`, `above_default_ceiling_needs_approval_number`, `field_and_studio_requests_share_intake`. 127.0.0.1 가짜 V-World.
- **끝.** 관제권에 걸린 대상 하나가 섞인 요청에서 그 대상만 빠지고, 기본 상한을 넘는 대상은 승인 번호가 있어야만 남으며, 승인 전에는 어떤 업로드도 받지 않는다.

#### G4-35 비행 중 품질 분석과 같은 비행 안 재방문 (후순위)
- **기능.** 없음(부록 B)
- **의존.** G4-34, G6-18, G6-19, G6-20, G2-10. 드론 쪽 촬영 기록 스트림(부록 C 후보)
- **만든다.**
  - 촬영 중에 빈 곳을 찾아 같은 비행 안에서 재방문을 제안한다. 동반 컴퓨터의 촬영 스트림(G5 채널)과 `CaptureRecord` 실시간 판으로 `capture-quality`의 `Geometry` 단계를 돌리고 출처 `InFlight` 요청을 G4-34 `intake`에 넣는다.
  - 비행 중 임무 바꾸기는 G2-10의 비행 중 업로드 거부 규칙을 바꾸는 안전 결정이 먼저다. 그 결정 없이는 착륙 뒤 재방문만 한다. G6-20 뒤에 만든다.
- **검증.** 안전·계약. `inflight_proposal_requires_operator_approval`, `inflight_append_refused_without_safety_decision`.
- 비행 중 업로드 거부(명세 결정 2)는 바꾸지 않는다(사용자 결정 2026-12-24). 비행 중에는 분석, 제안, 승인까지만 하고 업로드는 착륙 뒤 같은 방문 안에서 한다. 비행 중 덧붙이기가 필요해지면 따로 계획 단위로 만든다.
- **끝.** SITL에서 일부러 끊은 트리거 구간이 비행 중 제안으로 나오고, 비행 중 승인한 임무가 착륙 뒤 같은 방문에서 올라가 관찰자가 그 경유점을 본다.

## G5. 카탈로그, 플릿, 배포, 설정 마법사

- **목표.** 관리자가 실제 동반 컴퓨터를 단 기체를 등록·설정하고, AI 모델과 드론 SW를 배포하고, 기체 설정을 맞춘다. Studio가 붙을 문(서비스 토큰, 짝짓기, 시뮬 기체 붙이기)이 열린다.
- **끝 조건.**
  - `px4-companion` 스택에서 페어링 → 설정 Push → AI 모델 배포 → 되돌리기 → OTA가 skip 0으로 통과한다(G5-32).
  - 명세 부록 B 적용 위치 전수 시험과 명세 부록 C 시험이 통과한다(G5-30).
  - 가짜 Studio(`parity/e2e/fake_studio.py`)가 짝짓기 → 연결 점검 → 시뮬 기체 붙이기 → 정리를 한다.
  - 시연. 기체 등록 → 설정 마법사 → AI 배포 진행 화면.
- **만드는 것.** `catalog-api`, `catalog`, `fleet-agent`, `fleet-registry`, `design-api`, `fleet-config`, `fleet-setup`, `sim-api`, `fleet-models`, `fleet-deploy`. 화면은 기체 관리, 기체 설정, AI 작업 공간, 드론 SW.
- **위험.** 가장 큰 단계다. 배포 엔진 하나가 AI와 OTA를 함께 몰기 때문에 엔진(G5-24)이 늦으면 6개 PR이 기다린다. 엔진을 등록부와 병렬로 먼저 시작한다. 실제 에이전트와의 차이는 G5-32가 아니라 각 PR의 컨테이너 시나리오로 일찍 잡는다.

#### G5-01 카탈로그 읽기와 첫 카탈로그
- **기능.** FLT-12
- **의존.** G2-04
- **만든다.** `crates/catalog-api/src/`(`PartRef { id, revision }`, `CameraSpec`, `GimbalSpec`, `PartKind`, trait `CatalogRead`), `crates/catalog/src/`(표 `catalog_parts`, `catalog_photos`. 처음 실행 때 바이너리에 넣은 옛 부품 데이터 JSON 12개와 webp 168장을 들인다. `GET /api/catalog/v1/parts?kind=`, `GET /parts/{id}`, `GET /parts/{id}/photo`). 계획 화면 측량 패널에 카메라 부품 고르기를 더한다.
- **검증.** `embedded_catalog_loads`, `part_photo_requires_session`.
- **끝.** 측량 패널에서 카메라를 카탈로그로 고른다.

#### G5-02 카탈로그 스냅샷 들여오기
- **기능.** 없음(부록 B)
- **의존.** G5-01
- **만든다.** `catalog-api/src/snapshot.rs`(`CatalogSnapshot` 형식. 판, 부품 목록, 사진, sha256. Studio가 내보내는 파일), `catalog/src/import.rs`(전부 아니면 아무것도. 같은 부품 다른 리비전은 새 리비전으로). `POST /api/catalog/v1/snapshots`(관리자).
- **검증.** 안전·계약. `snapshot_all_or_nothing`, 형식 시험 파일 `catalog-api/tests/fixtures/minimal.simicatalog`.
- **끝.** 스냅샷 파일 하나로 부품이 늘고 기존 장착 기록의 `PartRef`는 그대로다.

#### G5-03 `fleet-agent` 서명 클라이언트와 에이전트 진단
- **기능.** FLT-02, OPS-13
- **의존.** G1-05, G2-06
- **만든다.** `crates/fleet-agent/src/`(`AgentClient`. 서명 HTTP·WS, pin TLS, 응답 서명 검증 실패는 `AgentError::ResponseSignatureInvalid`, 세션). `POST /api/fleet/v1/probe`(`{ address }`, 오류 enum `unreachable | tls_pin_mismatch | not_an_agent | contract_incompatible { agent, gcs }`), `GET /api/ops/v1/vehicles/{sysid}/diagnostics`(조립 코드가 sysid → 장치를 찾아 `/health`, `/capabilities`를 읽는다. 관측값과 선언값을 나눈다. 응답 타입을 OpenAPI에 적는다).
- **검증.** 안전·계약. `probe_error_kinds`, 운용 시나리오 `agent_probe.py`(실제 컨테이너).
- **끝.** 주소로 실제 에이전트를 진단한다.

#### G5-04 기체 등록부와 기체 관리 화면
- **기능.** FLT-05
- **의존.** G5-01, G2-09
- **만든다.** `crates/fleet-registry/src/`(표 `registry_vehicles`, `devices`. `RegistryVehicle`. sysid 1..=250만, 251~255 금지. 링크 origin `registry` 연동). `GET /api/fleet/v1/vehicles`, `PATCH /vehicles/{sysid}`(이름, 색, 보이기, 메모, 현장 프로필). 운용 지도의 기체 색과 이름은 등록부에서 온다. 화면 `/gcs/vehicles`.
- **검증.** `sysid_251_255_rejected`, `registry_color_in_snapshot`.
- **끝.** 등록부에서 바꾼 이름과 색이 운용 지도에 바로 보인다.

#### G5-05 등록 후보, 페어링 등록, 장치 신원 경보
- **기능.** FLT-01, FLT-03, OPS-14
- **의존.** G5-03, G5-04
- **만든다.** `fleet-registry/src/enroll.rs`(장치 id로 멱등. 하드웨어 입력 폼 하나. sysid 회수 규칙(#435)), `fleet-agent/src/discovery.rs`(비컨 후보. DB에 숨김 표시만, 목록은 스트림 `Fleet(Candidates)`), `fleet-agent/src/identity_alert.rs`(응답 서명 실패, 암호화 키 변경). `POST /api/fleet/v1/enrollments`(`{ device_id, pairing_code, sysid, hardware }`), `GET /api/ops/v1/vehicles/{sysid}/identity-alert`, `POST .../identity-alert/ack`(body `{code}`). 준비 상태에 `identity_authentication` 검사를 조립 코드가 더한다.
- **검증.** 안전·계약. `enroll_idempotent_by_device`, `sysid_reclaim_cases`, `ack_does_not_bypass_auth`, 운용 시나리오 `enroll_px4_companion.py`.
- **끝.** 10자 페어링 코드로 실제 컨테이너 기체를 등록하고 sysid가 링크와 맞는다.

#### G5-06 기체 팀과 플릿 준비 상태
- **기능.** FLT-09, FLT-10
- **의존.** G5-04, G2-19
- **만든다.** 표 `teams`, `team_members`. `/api/fleet/v1/teams` CRUD(한 트랜잭션, 감사). `fleet-registry/src/readiness.rs`(`fleet_readiness(&[Readiness], &Registry) -> FleetReadiness`. 순수 함수). `GET /api/fleet/v1/readiness?team=`, 스트림 `Fleet(Readiness)`.
- **검증.** 계산. `fleet_readiness_matches_python`(fixture).
- **끝.** 팀 단위 준비 상태 표가 기체 상태 변화를 따라간다.

#### G5-07 페어링 해제와 등록 삭제
- **기능.** FLT-04, FLT-06
- **의존.** G5-05
- **만든다.** `DELETE /api/fleet/v1/devices/{id}/pairing`, `DELETE /api/fleet/v1/vehicles/{sysid}`. 둘 다 `ArmedGuard`(`Unpair`, `RegistryDelete`)와 한 트랜잭션(장치, 링크 origin, 장착 기록 닫기, 감사).
- **검증.** `b_site_unpair`, `b_site_registry_delete`, `delete_is_atomic`(중간 실패 주입). 링크 끊김·본 적 없음은 `confirm_required` 뒤 기체 이름으로 진행하고, 시동·stale은 재확인으로도 거부된다(명세 부록 B 결정(2026-12-09 둘째)).
- **끝.** 시동 기체는 해제·삭제가 거부되고 지상 기체는 흔적 없이 지워진다. 꺼진 기체와 한 번도 켜지 않은 기체는 기체 이름을 쳐서 지울 수 있다.

#### G5-08 탑재 장비, 장착·탈거, 장착 이력, 기체 이력
- **기능.** FLT-13, FLT-14, FLT-15, FLT-37
- **의존.** G5-04, G3-07
- **만든다.** 표 `payload_units(id, part, serial, notes)`, `mounts`(핵심 데이터 모양의 `Mount`). `/api/fleet/v1/payload-units` CRUD, `POST /vehicles/{sysid}/mounts`(구성요소 0 거부), `POST /mounts/{id}/unmount`, `GET /vehicles/{sysid}/mounts?at=`(시각 기준 장착 상태 함수), `GET /vehicles/{sysid}/history`(감사 기록을 그 기체로 거른다. 파라미터 쓰기, 보정, 팀 변경, 기체 한 대 설정 적용과 승인도 감사에 남긴다).
- **검증.** `mounts_at_time`, `history_includes_param_writes`.
- **끝.** 기체 상세 이력 탭에 등록부터 장착까지 시간 순으로 보인다.

#### G5-09 collect 허브, 채널 패널, 방금 찍은 사진
- **기능.** OPS-05, FLT-27
- **의존.** G5-05, G1-03
- **만든다.** `fleet-agent/src/collect_hub.rs`(기체당 동반 collect stream 하나를 열어 여러 구독자에게 나눈다), 조립 `/api/ops/v1/vehicles/{sysid}/channels/stream`(구독 `{ channels: [{ channel, max_hz }] }`), `GET /api/ops/v1/vehicles/{sysid}/captures`(최대 200, 오류 enum), `GET .../captures/{name}`. 화면 인스펙터 채널 탭, 촬영 카드.
- **검증.** 운용 시나리오 `channels_and_captures.py`, `hub_one_upstream_per_vehicle`.
- **끝.** 두 창이 같은 채널을 구독해도 동반 컴퓨터 연결은 하나다.

#### G5-10 `design-api`와 기체 설계 연결
- **기능.** FLT-16
- **의존.** G5-04
- **만든다.** `crates/design-api/src/`(`VehicleDesign` 형식. 판, 기체 분류, 질량, 프레임, 모터·프로펠러·배터리 `PartRef`, 장착 위치 `stations`, 파라미터 기준값. `VehicleDesignRef { id, revision, content_hash }`, `read_design`, `verify`), `fleet-registry/src/design_link.rs`(설계 파일을 들여 사본과 참조를 함께 저장). `POST /api/fleet/v1/designs`(파일), `PUT /vehicles/{sysid}/design`. 장착 위치 고르기가 설계의 `stations`를 쓴다.
- **검증.** 안전·계약. `design_import_verifies_hash`, 형식 시험 파일 `design-api/tests/fixtures/quad_x.simidesign`(Studio가 같은 파일을 쓴다).
- **끝.** 설계 파일을 연결한 기체의 장착 위치가 설계에서 온다.

#### G5-11 현장 프로필, RTK 프로필, NTRIP 시험
- **기능.** FLT-17, FLT-18, FLT-19
- **의존.** G5-04
- **만든다.** `crates/fleet-config/src/profiles.rs`(표 `site_profiles`, `rtk_profiles`. RTK 암호는 `gcs-secrets.json`. 지울 때 쓰는 기체를 보여 준다), `crates/fleet-setup/src/ntrip.rs`(GCS에서 캐스터에 붙어 첫 RTCM까지. 결과에 "GCS에서" 표시). `/api/fleet/v1/site-profiles`, `/rtk-profiles` CRUD, `POST /rtk-profiles/{id}/test`.
- **검증.** `rtk_password_not_in_db`, `ntrip_test_reports_first_rtcm`(가짜 캐스터).
- **끝.** RTK 절에서 프로필을 만들고 시험한다.

#### G5-12 기체 설정 상태, 적용, 승인
- **기능.** FLT-21, FLT-22
- **의존.** G5-11, G5-05
- **만든다.** `fleet-config/src/desired.rs`(원하는 설정 문서, `ConfigDigest`는 `simi-wire`), `src/push.rs`(확인 미리보기 → Push. 시동 중이면 `ai.`·`payload.camera.` 키만 바뀔 때만 허용. 작업은 스트림 `Fleet(ConfigJob)`. 오류 enum), `src/approval.rs`(승인, 감사). `GET /api/fleet/v1/vehicles/{sysid}/config`, `POST .../config/preview`, `POST .../config/push`, `POST .../config/approve`.
- **검증.** 안전·계약. `b_site_config_push`, `b_airborne_keys_exception` 연동, 운용 시나리오 `config_push.py`(실제 에이전트 digest 일치).
- **끝.** 실제 컨테이너의 설정 digest가 GCS 계산과 같다.

#### G5-13 공용 실행 모델, 프로필 일괄 적용, MAVLink 서명
- **기능.** FLT-20, FLT-23, FLT-24
- **의존.** G5-12
- **만든다.** `fleet-config/src/run.rs`(미리보기 → `plan_id` → 차례로 → 첫 실패에서 멈춤. 표 `runs`, `run_steps`. 스트림 `Fleet(Run)`), `src/fan_out.rs`, `src/signing.rs`(서명 단계 순수 함수 `next_stage(state) -> Stage`. 키링은 `simi-mavlink/src/keyring.rs`. 현장 단위 강제는 같은 실행 모델. 강제 풀기 `ArmedGuard(SigningRelax)`, 키 교체 `ArmedGuard(SigningRotate)`는 거부, 키 교체 자동 재개 `ArmedGuard(SigningRotateResume)`는 미룸), `ops-link/src/beacon.rs`의 서명 비컨 검증(현재·대기 키 HMAC, 마지막 수락보다 큰 타임스탬프, unsigned·bad_signature·replay 기록. 명세 A-25 결정), `crates/ops-api/src/guard.rs`에 `SigningRelax`, `SigningRotate`, `SigningRotateResume`. `POST /api/fleet/v1/runs/preview`, `POST /runs`, `POST /runs/{id}/stop`, `GET /runs/{id}`.
- **검증.** 안전·계약. `b_site_profile_fan_out`, `b_site_signing_stage`, `b_site_signing_enforce`, `b_site_signing_relax`, `b_site_signing_rotate`, `b_site_signing_rotate_resume`, `a25_signed_vehicle_unsigned_beacon_dropped`, `run_stops_on_first_failure`, 운용 시나리오 `signing_enforce.py`(ArduPilot SITL).
- **끝.** 현장 3대에 서명을 단계로 켜고 강제한 뒤 서명 없는 링크가 거부된다.

#### G5-14 연결 설정 마법사와 동반 컴퓨터 프로비저닝
- **기능.** FLT-25, FLT-26
- **의존.** G5-13
- **만든다.** `fleet-setup/src/connection_wizard.rs`(미리보기만 만든다. 적용은 G5-12 Push), `fleet-agent/src/provisioning.rs`(켤 서비스 목록을 에이전트 capabilities에서). `POST /api/fleet/v1/vehicles/{sysid}/connection-wizard/preview`, `POST .../provisioning`.
- **검증.** `b_site_companion_provisioning`, 운용 시나리오 `provisioning.py`.
- **끝.** 마법사 미리보기를 Push해 링크가 바뀐다.

#### G5-15 파라미터 목록과 설명
- **기능.** FLT-28, FLT-29
- **의존.** G2-15
- **만든다.** `fleet-setup/src/params/fetch.rs`(기체 actor 작업. 진행은 스트림 `Ops(ParamFetch)`. 전체 목록), `src/params/metadata.rs`(옛 메타데이터 6.7 MB를 zstd로 바이너리에 넣는다. 펌웨어·판별 선택). `GET /api/fleet/v1/vehicles/{sysid}/params`, `POST .../params/fetch`, `GET /api/fleet/v1/param-metadata/{firmware}`.
- **검증.** `metadata_embedded_size_under_2mib`, 운용 시나리오 `param_fetch.py`(ArduPilot·PX4 개수가 관찰자와 같다).
- **끝.** 기체 설정 화면에 묶음별 파라미터와 설명이 뜬다.

#### G5-16 파라미터 쓰기와 ESC 보정
- **기능.** FLT-30, FLT-33
- **의존.** G5-15
- **만든다.** `fleet-setup/src/params/write.rs`(`ArmedGuard(ParamWrite)`. 비행 중 허용 목록은 없다. 범위 밖은 확인 요구. 묶음 쓰기는 `plan_digest`와 되돌리기. 감사), `src/esc.rs`(프로펠러 제거 확인 → 절차. `ArmedGuard(EscCalibration)`). `PUT /api/fleet/v1/vehicles/{sysid}/params`, `POST .../params/batch`, `POST .../params/batch/{id}/revert`, `POST .../esc-calibration`.
- **검증.** 안전·계약. `b_site_param_write`, `b_site_esc_calibration`, `batch_revert_restores`.
- **끝.** 묶음 쓰기 뒤 되돌리기가 관찰자 값으로 확인된다.

#### G5-17 센서·조종기 보정과 재부팅
- **기능.** FLT-31, FLT-32
- **의존.** G5-15
- **만든다.** `fleet-setup/src/calibration.rs`(기체 actor 세션. 가속도, 자이로, 지자기, 수평, 조종기. 진행은 스트림 `Ops(Calibration)`), `src/reboot.rs`(확인 필요). `POST /api/fleet/v1/vehicles/{sysid}/calibrations`, `POST .../calibrations/{id}/cancel`, `POST .../rc-calibration/apply`, `POST .../reboot`.
- **검증.** `b_site_calibration_start`, `b_site_calibration_rc_apply`, `b_site_autopilot_reboot`, 운용 시나리오 `calibration_ardupilot.py`.
- **끝.** SITL에서 보정 세션이 끝까지 진행 이벤트를 낸다.

#### G5-18 설정 마법사, 기준 설정 복제, 설계 대비 비교
- **기능.** FLT-34, FLT-35, FLT-36
- **의존.** G5-16, G5-10
- **만든다.** `fleet-setup/src/wizard.rs`(옛 두 마법사를 하나로. 미리보기 → 적용. 기준 기체 설정 20 KB를 바이너리에), `src/baseline.rs`, `src/compare.rs`(설계의 파라미터 기준값과 현재 값 차이), `src/proposal.rs`(`design-api::ParamProposal` 파일을 현재 FC 값과 나란히 보이고 고른 항목만 파라미터 쓰기 경로로 쓴다. 시동 차단은 G5-16과 같다). `POST /api/fleet/v1/vehicles/{sysid}/setup-wizard/preview`, `/apply`, `POST .../baseline/apply`, `GET .../param-compare`, `POST .../param-proposal/preview`, `/apply`. 화면 기체 설정 탭.
- **검증.** 계산, 안전·계약. `wizard_matches_python`(fixture), `b_site_setup_wizard_apply`, `b_site_baseline_apply`, 운용 시나리오 `vehicle_setup.py`(옛 `test_vehicle_setup` 옮김).
- **끝.** 새 SITL 기체를 마법사만으로 비행 가능하게 맞춘다.

#### G5-19 서비스 토큰과 Studio 짝짓기
- **기능.** PLT-09
- **의존.** G2-03, G1-05, G4-34
- **만든다.**
  - `accounts/src/service_token.rs`(표 `service_tokens(id, name, hash, scope, expires_at, created_by, revoked_at)`. 범위는 `sim_attach`와 `reshoot_request` 둘. 해시만 저장. 감사 주체는 "서비스: <이름>").
  - `apps/simi-gcs/src/assembly/studio_link.rs`. TLS 전용 리스너 8443(GCS 신원 인증서). 관리자가 `POST /api/platform/v1/studio-link/code`로 일회 코드(10분)를 띄운다. 코드는 기체 짝짓기와 같은 10자 Crockford base32(50비트, `simi-identity` `PairingCode`)다. 화면에는 `XXXXX-XXXXX` 두 묶음으로 보이고, 입력은 대소문자와 구분선을 가리지 않으며 O는 0, I와 L은 1로 읽는다. 가로챈 증명으로 코드를 오프라인에서 찾는 공격은 코드 공간 2^50과 추측마다 드는 scrypt가 막는다. mDNS `_simi-gcs._tcp`로 광고(지문 TXT). Studio가 `POST /api/studio-link/v1/pair`(코드, Studio 인증서)를 부르면 서로 지문을 고정하고 서비스 토큰을 준다. 신원은 IP가 아니라 지문으로 저장. mDNS가 막히면 주소 직접 입력.
  - 연결 점검 `POST /api/studio-link/v1/check`(`{ slot }` → GCS가 47100+4n에서 HEARTBEAT를 받았는지, 동반 47101+4n 응답, 영상 47102+4n RTSP 응답. 결과 코드와 힌트 `client_isolation | windows_public_profile | firewall_rule_missing`, GCS PC의 현재 네트워크 프로필(공용·개인·도메인), 손실·지연·처리량 기준선). 시계 왕복 `GET /api/studio-link/v1/time`.
  - 재촬영 요청 받기 `POST /api/studio-link/v1/reshoot-requests`(범위 `reshoot_request`). 몸체는 G4-34 `intake`로 넘긴다.
  - 화면 보안 절에 토큰 목록·폐기, 짝짓기 코드.
- **검증.** 안전·계약. `token_scope_limits_routes`, `token_hash_only`, `pair_pins_both_sides`, `check_reports_heartbeat_port`(가짜 Studio), `a_code_carries_at_least_50_bits`, `a_captured_proof_has_no_small_search_space`.
- **끝.** 가짜 Studio가 코드로 짝짓고 토큰으로 점검을 부른다.

#### G5-20 `sim-api`와 시뮬 기체 받아들이기
- **기능.** FLT-07, OPS-28
- **의존.** G5-19, G5-05
- **만든다.**
  - `crates/sim-api/src/`(연산 타입과 `SimHostPort` trait, feature `client`의 HTTP 클라이언트. Studio가 같은 crate로 부른다).
  - `apps/simi-gcs/src/assembly/sim_host.rs`(8443, `sim_attach` 범위). `POST /api/sim/v1/attachments`(`{ studio_instance_id, run_id, slot, vehicle_name, sim_pc_addr, design_ref }`) 순서. sysid 배정(살아 있는 링크와 충돌 검사) → 링크 열기(origin `sim`, UDP 47100+4n) → 동반 페어링(47101+4n) → 시뮬 카메라 장착 등록 → 영상 시작 명령 → relay 경로 등록(G6-14 전에는 `RelayPathPort` 빈 구현) → 등록부 origin `Sim`. 단계마다 되돌리기를 가진다. `DELETE /api/sim/v1/attachments/{id}`는 멱등 정리. `GET /attachments/{id}`.
  - 스냅샷 `origin: Sim { studio, run_id }`. 화면은 목록을 실물·시뮬로 나누고 섞어 고르면 명령 확인에 경고. 시뮬 기체는 기록에 `origin: sim`.
- **검증.** 안전·계약. `attach_rolls_back_on_step_failure`(단계마다 실패 주입), `detach_idempotent`, `sysid_conflict_with_live_link`, 운용 시나리오 `fake_studio_attach.py`(PX4 SITL을 시뮬 PC 대신 붙인다).
- **끝.** 가짜 Studio가 붙인 기체가 운용 지도에 시뮬 표시로 뜨고 정리 뒤 흔적이 없다.

#### G5-21 `fleet-models`, 모델 올리기와 목록
- **기능.** DEP-01, DEP-02
- **의존.** G2-04
- **만든다.** `crates/fleet-models/src/`(표 `models` 하나. 행 하나가 서로 다른 파일 하나다. 파일은 `var/model-artifacts/blobs/<sha256>`). `POST /api/fleet/v1/models`(multipart. `file`과 선택 칸 `name`, `version`, `labels`, `notes`), `GET /models`, `GET /models/{sha256}`. 화면 `/gcs/ai/models`.
  - 모델은 회사가 사내에서 시험한 뒤에만 올린다(사용자 결정, 2026-12-08). 그래서 검사는 최소다. 관리자만 올리고 운용자는 읽는다. 크기 상한은 `gcs-config.json`의 `model_upload_max_bytes`(기본 4 GiB)이고 넘으면 413이다. 파일은 `tmp/`에 임시 이름으로 흘려 쓰며 sha256을 세고, 다 받으면 `blobs/<sha256>`로 이름을 바꾼다. 같은 sha256을 다시 올리면 새 행 없이 있던 모델을 200으로 돌려준다. 올리기마다 감사 행이 남는다. 시작할 때 `tmp/`를 비운다.
  - 받는 형식은 표 하나(`format.rs`)다. `.onnx`, `.pt`·`.pth`(PyTorch), `.engine`·`.plan`(TensorRT), `.tflite`, `.blob`(OpenVINO), `.dxmodel`이다. 모르는 확장자는 422 `unsupported_model_file`이다. 서명 바이트가 있는 형식은 앞 바이트를 맞춰 보고 다르면 422 `model_format_mismatch`다.
  - 행마다 형식, sha256, 크기, 정리한 원래 파일 이름, 올린 사람, 양식의 이름·버전·라벨·메모를 둔다. `drone_runtime_supported`는 형식에서 정한다. 지금 드론은 onnxruntime(TensorRT EP 포함)으로 ONNX를 돌리므로 ONNX와 `.dxmodel`만 참이다.
  - ONNX는 IR 판, opset, producer, 주 그래프 입출력을 서버 안에서 읽어 보여 준다. 텐서 데이터는 건너뛴다. 읽지 못하면 올리기는 그대로 받고 메타데이터 없음으로 표시한다. `.dxmodel`은 `zip` crate로 `manifest.json`과 `labels.txt`만 읽어 보여 준다.
- **검증.** `each_format_uploads`, `unknown_extensions_and_wrong_contents_are_refused`, `operators_read_but_do_not_upload`, `a_second_upload_of_the_same_file_answers_the_first`, `onnx_inputs_outputs_and_opset_are_shown`, `a_dxmodel_manifest_and_labels_are_shown`, `a_model_over_the_cap_is_refused_and_leaves_nothing`.
- **끝.** ONNX 하나와 PyTorch 파일 하나를 올려 형식, 크기, ONNX 입출력과 함께 목록에 뜬다.

#### G5-22 호환성, 승인·철회·검증 기록, 보관·삭제
- **기능.** DEP-03, DEP-04, DEP-05
- **의존.** G5-21, G5-05
- **만든다.** `fleet-models/src/compat.rs`(기체 사실 포트는 필수 의존. `POST /models/{sha256}/compatibility/refresh`), `src/approval.rs`(승인은 검증 기록을 요구. 기록 형식은 `record-api`의 모델 검증 기록. 이 PR이 `record-api` crate를 먼저 만들고 G6-11이 아카이브 형식을 더한다), `src/archive.rs`. `POST /models/{sha256}/approve|revoke`, `POST .../validation-records`(Studio 서명 기록 파일), `POST .../archive`, `DELETE ...`.
- **검증.** 안전·계약. `approval_requires_record`, `validation_record_signature_checked`.
- **끝.** Studio 형식 검증 기록 파일을 들여 모델을 승인한다.

#### G5-23 모델 패키지 내려받기, AI 기준, 신뢰 키
- **기능.** DEP-06, PLT-28, PLT-29
- **의존.** G5-22
- **만든다.** `GET /api/fleet/v1/models/{sha256}/file`(세션 GET 하나. 티켓 장부 없음), `fleet-models/src/settings.rs`(AI 성능 기준, 모델 저장 위치), `src/trust.rs`(AI 모델 서명 신뢰 키 목록). 화면 AI 도우미가 아닌 설정 «보안»과 AI 작업 공간 설정.
- **검증.** `package_requires_session`, `untrusted_signature_rejected`.
- **끝.** 브라우저에서 패키지를 받고 신뢰 키를 바꾸면 검사가 바뀐다.

#### G5-24 배포 공통 엔진과 전송 리스너
- **기능.** DEP-15, DEP-23
- **의존.** G5-05, G1-02
- **만든다.** `crates/fleet-deploy/src/`(핵심 데이터 모양의 `Rollout`, `JobState`, `Ticket`, `JobKindSpec`. 표 `rollouts`, `jobs`, `job_events`, `tickets`. `ArmedGuard`는 생성자 인자로 받는 필수 의존. 전략 4개, 동시 수, 실패 상한, 예약), `src/transfer.rs`(8010 TLS 리스너 하나가 세 경로를 같은 관문으로. 티켓은 sha256만 저장. 시뮬 호스트 주소도 받는다). `GET /api/fleet/v1/transfer/status`.
- **검증.** 안전·계약. `engine_vectors`(release·AI 벡터 바이트 일치), `ticket_secret_never_stored`, `failure_cap_halts_rollout`, `state_machine_exhaustive`(proptest).
- **끝.** 가짜 종류 하나로 엔진이 job을 끝까지 몬다.

#### G5-25 작업 프로필, 관심 영역 미리보기, 기체별 할당
- **기능.** DEP-07, DEP-08, DEP-09
- **의존.** G5-24
- **만든다.** `fleet-config/src/work_profile.rs`(타입 있는 프로필 본문, 리비전), 조립 `assembly/roi_preview.rs`(영상과 프로필 ROI를 합친 미리보기. 영상 경로가 없으면 정지 사진), 할당은 기체 한 대짜리 `AiProfile` job(60 s 안에 관측되지 않으면 `profile_not_applied`). `/api/fleet/v1/work-profiles` CRUD, `GET .../roi-preview`, `PUT /vehicles/{sysid}/work-profile`.
- **검증.** `b_site_ai_profile_apply`, `profile_not_applied_after_60s`.
- **끝.** 실제 컨테이너에 프로필을 할당하고 관측으로 적용을 확인한다.

#### G5-26 배포 마법사, 초안, AI 배포
- **기능.** DEP-10, DEP-11
- **의존.** G5-25, G5-22
- **만든다.** `fleet-deploy/src/kinds/ai_model.rs`(`JobKindSpec`), 마법사 미리보기 `POST /api/fleet/v1/rollouts/preview`(거르기 순서는 옛 것), `POST /rollouts`, 초안 `/api/fleet/v1/drafts?kind=` CRUD. 시동 기체도 모델을 내려받고 준비해 둔다. 돌고 있는 모델의 활성화·교체·되돌리기는 `ArmedGuard(AiActivate)`를 지나 시동 기체는 `HeldArmed`, 시동 모름은 `armed_state_unknown`으로 보류하고 착륙 뒤 활성화한다(명세 부록 B 결정 1). `crates/ops-api/src/guard.rs`에서 `AiRollout`을 `AiActivate`로 바꾼다. 화면 `/gcs/ai/deploy`.
- **검증.** 안전·계약. `b_site_ai_activate`, 운용 시나리오 `ai_deploy.py`.
- **끝.** 실제 컨테이너에 모델이 설치되어 `Committed`가 된다.

#### G5-27 작업 목록, job 제어, 되돌리기, 상태 변경 구독
- **기능.** DEP-12, DEP-13, DEP-14, DEP-25
- **의존.** G5-26
- **만든다.** `GET /api/fleet/v1/rollouts`(AI·OTA 통합), `POST /rollouts/{id}/pause|resume|cancel`, `GET /jobs/{id}`, `POST /jobs/{id}/cancel|abandon`, 되돌리기는 기체 한 대짜리 `AiRollback` job. 스트림 `Deploy(Rollout)`, `Deploy(Job)`, `Deploy(VehicleAi)`. 화면 작업 목록.
- **검증.** `abandon_records_reason`, 운용 시나리오 `ai_rollback.py`.
- **끝.** 화면에서 배포를 멈추고 한 대를 되돌린다.

#### G5-28 편대·기체 AI 상태, 로그, 켜기·끄기, 탐지 스트림
- **기능.** DEP-16, DEP-17, DEP-18, DEP-19, OPS-23
- **의존.** G5-27, G5-09
- **만든다.** `fleet-deploy/src/ai_status.rs`(편대 요약 순수 함수, fixture), `GET /api/fleet/v1/ai/status`, `GET /vehicles/{sysid}/ai`(기체 AI 자원 하나), `GET .../ai/logs`, `POST .../ai/enable|disable`. 조립 `/api/ops/v1/vehicles/{sysid}/detections/stream`(collect 허브). 운용 화면 AI 칩은 조립 응답.
- **검증.** 계산. `fleet_ai_summary_matches_python`, 운용 시나리오 `detections_stream.py`.
- **끝.** 운용 화면에 탐지 상자가 뜨고 AI를 끄면 사라진다.

#### G5-29 드론 SW 라이브러리, 판 현황, 원격 업데이트, 신뢰 키
- **기능.** DEP-20, DEP-21, DEP-22, PLT-30
- **의존.** G5-27
- **만든다.** `fleet-deploy/src/software_library.rs`(표 `drone_releases`, 파일 `var/drone-releases/`. 시뮬 이미지는 받지 않는다. 서명은 `simi_wire::release::verify_release`), `src/kinds/software.rs`(OTA. 시작은 전부 아니면 아무것도. 기체 차례마다 `ArmedGuard(Ota)`를 다시 본다), `src/trust.rs`(드론 SW 신뢰 키). `POST /api/fleet/v1/software`, `GET /software`, `GET /software/compat`(기체 판과 계약 호환), `POST /rollouts`(`kind: software`).
- **검증.** 안전·계약. `b_site_ota`, `ota_start_all_or_nothing`, 운용 시나리오 `ota.py`.
- **끝.** 실제 컨테이너가 새 판으로 올라가고 계약 호환 표가 바뀐다.

#### G5-30 명세 부록 B 전수 시험과 업로드 관문
- **기능.** 없음(부록 B)
- **의존.** G5-29, G5-18, G4-09
- **만든다.** `apps/simi-gcs/tests/appendix_b_sites.rs`(`GuardSite`의 모든 값에 `b_site_*` 시험. 호출부 검사는 `xtask guard-sites`가 `ArmedGuard::check` 호출의 site 인자를 모아 enum과 맞춘다), `apps/simi-gcs/src/assembly/upload_gate.rs`(명세 부록 C. 측량 카메라와 장착 카메라 불일치, 촬영 미지원, PX4 `TRIG_MODE`·`TRIG_INTERFACE`를 실시간으로 읽어 읽지 못함·미설정. 동반 컴퓨터를 다시 묻지 못하면 묵은 관측으로 통과시키지 않고 `capture_capability_unknown`으로 거부(명세 C-2 결정). 카메라를 모르면 막지 않는다), `tests/appendix_c.rs`.
- **검증.** 안전·계약. 시험 이름 전부. 독립 검토.
- **끝.** 명세 부록 B·C 표의 모든 줄에 통과하는 시험이 있다.

#### G5-31 임무 비행 시간·배터리 판정
- **기능.** MIS-33
- **의존.** G5-10, G4-09
- **만든다.** `ops-mission/src/endurance.rs`(`estimate(&OrderedMission, &VehicleDesign, wind: Option) -> Endurance { flight_s, reserve_pct, basis }`. 경고만). `POST /api/ops/v1/missions/endurance`. 계획 화면 경고 띠.
- **검증.** 계산. `endurance_hover_case`(설계 시험 파일로 손계산한 값 5% 안).
- **끝.** 설계가 연결된 기체로 계획하면 예상 시간과 경고가 보인다.

#### G5-32 실제 동반 컴퓨터 시나리오 묶음과 시연
- **기능.** 없음(부록 B)
- **의존.** G5-30
- **만든다.** `parity/e2e/scenarios/fleet_full.py`(페어링 → 설정 Push → AI 배포 → 되돌리기 → OTA를 한 기체에 이어서), `docs/demo/g5.md`.
- **검증.** 운용. G5 시나리오 전부 skip 0.
- **끝.** G5 끝 조건 전부.

## G6. 비행 기록, 소티 회수, 판정, 검토, 영상

- **목표.** 착륙한 기체의 기록을 받아 검토 화면에서 보고, 촬영을 판정하고, 아카이브로 내보낸다. 운용 화면에 실시간 영상이 나온다.
- **끝 조건.**
  - `px4-companion` 스택에서 비행 → 착륙 → 자동 받기 → 판정 → 아카이브 내보내기·다시 들여오기가 skip 0.
  - 판정 fixture가 섹션 값 1e-6 안에서 같다.
  - 소티 50건 항적을 1 s 안에 그린다(`bench_tracks_50`).
  - 시험 RTSP 원천 영상이 WHEP로 화면에 뜨고, GCS를 죽이면 MediaMTX도 죽는다.
  - 트리거 띠 하나를 끊은 SITL 월드 캡처 소티가 착륙한 뒤, GPU 없는 기계에서 시간 예산 안에 그 띠가 재촬영 요청으로 나오고 승인하면 같은 세션에서 업로드된다(`field_reshoot_same_visit`).
  - 시연. 비행 → 검토 → 3D 다시 보기 → 판정 → 재점검 임무. 월드 캡처 착륙 → 현장 분석 → 재촬영 승인.
- **만드는 것.** `ops-records` 확장, `record-api` 확장, `capture-quality`, `apps/simi-predictor`, `cli-sandbox`, `ops-video`. 화면은 검토 전부, 3D 다시 보기, 운용 영상 카드.
- **위험.** 회수는 기체의 원본을 지우는 일(해제)과 이어진다. 색인과 작업을 한 트랜잭션에 두고 해시가 맞을 때만 해제를 허용한다.

#### G6-01 소티 색인, 파생 캐시, 기체 소티 목록
- **기능.** REC-16
- **의존.** G5-05, G1-03
- **만든다.** `ops-records/src/index.rs`(표 `sorties`(핵심 데이터 모양의 `SortieIndexRow`), `sortie_files`), `src/cache.rs`(`var/sortie-cache.db`. 백업 제외. 아카이브에서 다시 만든다. 파생 데이터 채우기는 `ArmedGuard(BackgroundDefer, AllVehicles)`가 막는 동안 미룬다), `crates/ops-api/src/guard.rs`에 `BackgroundDefer`(명세 부록 B 결정 3), 동반 목록 읽기는 `ops-records`의 `CompanionSortiesPort`를 조립 코드가 `fleet-agent`로 구현(오류 enum, 16 MiB 상한). `GET /api/ops/v1/vehicles/{sysid}/sorties`(받기 상태 포함).
- **검증.** `listing_cap_enforced`, `cache_rebuildable_from_archive`, `b_site_background_defer`.
- **끝.** 실제 컨테이너의 소티 목록과 받기 상태를 본다.

#### G6-02 받기 시작, 받기 작업, 보관소 용량
- **기능.** REC-17, REC-18
- **의존.** G6-01
- **만든다.** `ops-records/src/retrieval.rs`(표 `retrieval_jobs`. 작업과 색인을 한 트랜잭션. 스트림 `Records(RetrievalProgress)`, `Records(RetrievalState)`. `ArmedGuard(FlightLogRetrieval, GroundRetrieval)`. 운용자도 시작할 수 있다). `POST /api/ops/v1/vehicles/{sysid}/retrievals`, `GET /api/ops/v1/retrievals`, `POST /retrievals/{id}/cancel`, `GET /api/ops/v1/archive/usage`.
- **검증.** 안전·계약. `b_site_flight_log_retrieval`, `b_ground_retrieval_policy_table`, `job_and_index_atomic`, 운용 시나리오 `retrieval.py`.
- **끝.** 화면 없이 API로 소티를 받고 해시가 맞는다.

#### G6-03 착륙 뒤 자동 받기, 원본 해제, FC 로그 양보
- **기능.** REC-19, REC-20, REC-21
- **의존.** G6-02, G2-15
- **만든다.** `ops-records/src/auto.rs`(기체 actor `broadcast`의 disarm 이벤트로 시작), `src/release.rs`(관리자. 해시가 맞은 소티만 기체 원본 해제), `src/yield_port.rs`(FC 로그 받기 양보. G2-15의 arm 대기와 같은 포트). `POST /api/ops/v1/sorties/{device_id}/{sortie_id}/release`(`ArmedGuard(SortieRelease, Maintenance)`), `POST /api/ops/v1/vehicles/{sysid}/flight-log/yield`. `crates/ops-api/src/guard.rs`(`SortieRelease` 한 줄).
- **검증.** `release_requires_verified_hash`, `b_site_sortie_release`, 운용 시나리오 `auto_retrieval_after_landing.py`.
- **끝.** 착륙하면 받기가 저절로 시작되고 끝나면 해제할 수 있다.

#### G6-04 소티 목록, 달력, 항적, 함께 보기, 시뮬 구분
- **기능.** REC-01, REC-02, REC-03, REC-04, REC-05
- **의존.** G6-01
- **만든다.** `ops-records/src/query.rs`(서버 질의. `total`과 cursor. 봉투 `ok | unavailable`. `origin: real | sim` 거르기), `src/tracks.rs`(항적을 캐시에 미리 1000점으로 줄여 둔다). `GET /api/ops/v1/sorties?from=&to=&sysid=&origin=&cursor=`, `GET /sorties/calendar?month=`, `GET /sorties/tracks?keys=`, `GET /sorties/{key}?with=`(함께 보기).
- **검증.** `bench_tracks_50`, `query_cursor_stable`.
- **끝.** 한 달 달력과 50건 항적이 빨리 뜬다.

#### G6-05 소티 상세, 비행한 계획, 시계열, 지형 여유, 비효율 구간
- **기능.** REC-06, REC-07, REC-08, REC-09, REC-10
- **의존.** G6-04, G4-05
- **만든다.** `GET /api/ops/v1/sorties/{key}`(닫힌 enum 칸, 계획 카드에 계보), `GET .../flown-plan`, `GET .../channels/{name}`(캐시의 채널 사본), `GET .../terrain-clearance`(프로필과 격자를 합쳐 캐시. 월드 패키지 원천 먼저), `GET .../inefficiency`.
- **검증.** 계산. `terrain_clearance_matches_python`, `inefficiency_matches_python`.
- **끝.** 상세 API가 옛 화면의 모든 칸을 채운다.

#### G6-06 소티 파일 내려받기와 재생
- **기능.** REC-11
- **의존.** G6-05
- **만든다.** `ops-records/src/files.rs`(파일 티켓. sha256만 저장. fragmented MP4 range 응답). `POST /api/ops/v1/sorties/{key}/files/{name}/ticket`, `GET /api/ops/v1/files/{ticket}`.
- **검증.** `range_request_partial_content`, `ticket_expires`.
- **끝.** 브라우저 video 태그가 소티 영상을 앞뒤로 넘긴다.

#### G6-07 검토 화면
- **기능.** 없음(부록 B)
- **의존.** G6-06
- **만든다.** `web/apps/gcs/src/review/`(경로 `/gcs/review`, `/gcs/review/:deviceId/:sortieId`. 목록·달력·지도 항적·함께 보기·상세·시계열·지형 여유·비효율 표시·파일 재생. 시뮬 소티 구분 표시).
- **검증.** 화면. 옛 검토 화면 시험 중 표시 시험을 옮긴다.
- **끝.** G6-04~06 API를 화면에서 모두 쓴다.

#### G6-08 3D 다시 보기
- **기능.** REC-12
- **의존.** G6-07
- **만든다.** `web/apps/gcs/src/review/replay/`(`@simi/scene3d` replay 부품. 긴 기록은 가상화. 시각 기준 `time_basis`가 추정이면 배지).
- **검증.** 화면. `replay_estimate_badge`(vitest).
- **끝.** 한 시간 소티를 끊김 없이 다시 본다.

#### G6-09 촬영 판정, 여러 소티 판정, 재점검 임무
- **기능.** REC-13, REC-14, REC-15
- **의존.** G6-05, G4-02, G6-18(G6-09c의 입력 어댑터)
- **만든다.** 여섯 PR로 나눈다. 옛 판정 엔진(`backend/flight_records`)의 판정 파일만 9,741줄이고 GEOS·GDAL 의미에 기대서 PR 하나로는 `judgment_matches_python`을 채우지 못한다. 처음 나눈 G6-09b도 장부만 약 1,700줄이어서 다시 셋으로 나눴다. 설계는 `designs/G6-09.md` 하나이고 G6-09c 앞에 쓴다. 순서는 a → b → b2 → b3 → c → d다.
  - G6-09a 판정 기하(계산). `ops-records/src/judgment/geometry.rs`. `LocalMetricFrame`, 카메라 지면 투영, `PrincipalAxisGrid`(GDAL 화소 중심 래스터화와 같은 셀), `plan_lines`와 판정 범위, 겹침 셈. 시험 `geometry_matches_python`, `group_refusal_kinds`.
  - G6-09b 판정 장부(계산). `ops-records/src/judgment/`의 `vocabulary.rs`(닫힌 낱말), `thresholds.rs`(규칙 표, 축척 등급, 필수 점검, 표 지문), `cell_layers.rs`(관측 수, 겹침, 줄·사진 지표, GSD), `ledger.rs`(`VerdictLedger` → `ClosedLedger` → `ZonedLedger`, 구역 잇기는 OpenCV 타원 구조 요소와 표지 순서를 따른다). 시험 `vocabulary_matches_python`, `thresholds_match_python`, `cell_layers_match_python`, `ledger_matches_python`. 기대값은 옛 코드를 돌린 `parity/fixtures/records/judgment_ledger.json`이다.
  - G6-09b2 지면 위 사진(계산). 지면 표면, 사진 지면 투영, 사진 쓸모, 촬영 겹침. 시험 `ground_photos_match_python`.
  - G6-09b3 판정 조립과 응답 타입(계산). 장부와 지면 위 사진을 판정 하나로 묶고 응답 타입을 만든다. 옛 엔진의 입력 가운데 Simi가 아직 만들지 않는 것(사진 지표, 탐지, 영상 표본, 빠른 재구성, 번짐)은 판정에서 빼지 않고 항목마다 `unavailable { input }`으로 답한다. 재점검 경로 계획기와 경로 시간은 포트로 받는다. 시험 `judgment_matches_python`(1e-6)은 그 입력을 쓰지 않는 옛 골든 시나리오 전부로 돌리고, 포트에는 옛 엔진이 받았던 답을 되돌려 준다.
  - G6-09c 판정 서비스(설계). `ops-records/src/judgment/service.rs`(rayon과 세마포어. 입력 지문을 키로 캐시. 받기 끝에 미리 계산하고 스트림 `Records(SortieJudgmentReady)`. 미리 계산은 `ArmedGuard(BackgroundDefer, AllVehicles)`가 막는 동안 미룬다. 여러 소티는 거부 enum. 묶음 상한은 설계가 정한다), `CaptureRecord`(G6-18)에서 엔진 입력을 만드는 어댑터. `GET /api/ops/v1/sorties/{key}/judgment`, `POST /sorties/judgments`(여러 건).
  - G6-09d 재점검 임무. `src/reinspect.rs`(판정의 미달 구간으로 임무를 바로 만들어 보관함에 저장. 도우미를 거치지 않는다. 계보 간선 `reinspects`를 같은 트랜잭션에 쓴다). `POST /sorties/{key}/reinspection-mission`.
- **검증.** 계산. `judgment_matches_python`(1e-6), `group_refusal_kinds`.
- 월드 캡처 소티는 이 판정이 아니라 현장 분석기(G6-20)가 `capture-quality`로 분석하고, 재방문은 G4-34 경로를 지난다. 이 PR의 재점검 임무는 측량용으로 남는다.
- **끝.** 판정 미달 구간에서 만든 재점검 임무가 계획 화면에서 열린다.

#### G6-10 소티 삭제, 보관본 점검, 캐시 다시 만들기, 보존 정책
- **기능.** REC-22, REC-24, PLT-24
- **의존.** G6-02
- **만든다.** 두 PR로 나눈다. 설계는 `designs/G6-10.md` 하나다.
  - G6-10a. `DELETE /api/ops/v1/sorties/{key}`(사유 필수, 원본을 해제했거나 해제했을 수 있으면 `confirm_last_copy`), `POST /sorties/delete`(여러 건), `GET /sorties/deletion-candidates`, `POST /api/ops/v1/archive/check`(`ok | files_missing | hash_mismatch`와 고아 파일, 시작마다 빠른 점검), `GET /archive/check`, `POST /archive/check/cancel`, `POST /archive/orphans/remove`(마지막 점검이 보인 경로만), `POST /archive/cache/rebuild`, `GET /archive/cache`. 지운 기록은 `sortie_deletions`(마이그레이션 0008)에 남는다. 스트림 `records`에 `sortie_deleted`, `archive_check`, `cache_fill`. GCS 이벤트 `archive_problems_found`. 받기 커밋은 증거가 있는 세대 디렉터리만 지우고, `var/sorties/.restored`가 있으면 자동으로 세대 디렉터리를 지우지 않는다.
  - G6-10b. `assembly/platform/retention.rs`(보존 정책, 영역별 파일 사용량, 정리 작업, 디스크 부족 알림). 설정 «백업·보존» 절(`retention`의 `flight_events_days`, `audit_events_days`, `disk_low_below_gib`). `GET /api/platform/v1/retention`, `POST /retention/run`. 실행 기록은 `retention_runs`(마이그레이션 0003)에 남는다. 정리는 0에서 24시간 사이의 백업이 있고 행 id가 그 백업의 워터마크 이하일 때만 지운다. 묶음마다 감사 행 `platform.retention_batch`를 같은 트랜잭션에 쓴다. 보관 중인 소티의 비행 구간 안 사건은 남기고, 각 표의 가장 새 행도 남긴다. G8-01 전에는 백업이 없으므로 늘 미룬다. GCS 이벤트 `storage_low`, `storage_recovered`.
- **검증.** `check_finds_orphans`, `rebuild_equals_original_cache`, `retention_respects_unretrieved`.
- **끝.** 파일 하나를 지우면 점검이 찾고 캐시를 지워도 다시 만든다.

#### G6-11 소티 아카이브 내보내기·들여오기
- **기능.** REC-23
- **의존.** G6-10, G5-22
- **만든다.** `record-api/src/archive.rs`(`ArchiveManifest`. zip 안에 `sortie.json`, `events.jsonl`, `channels/*.jsonl`, 고른 미디어, GCS 사건, 비행한 계획, 카메라 사양 사본, origin, sha256 목록, 형식 판), `ops-records/src/archive_io.rs`(들여오기는 멱등). `POST /api/ops/v1/sorties/export`(`{ keys, media }`), `POST /sorties/import`.
- 사진별 촬영 기록 `captures.jsonl`과 보정 파일 `calibration/*.json`은 G6-18이 더하고 형식 판을 올린다.
- **검증.** 안전·계약. `archive_roundtrip_identical`, `import_idempotent`, 형식 시험 파일 `record-api/tests/fixtures/minimal.simisortie`(Studio가 같은 파일을 쓴다).
- **끝.** 내보낸 아카이브를 다른 GCS에 들이면 같은 상세와 판정이 나온다.

#### G6-12 데이터 계보와 사건 보기
- **기능.** REC-26
- **의존.** G6-11
- **만든다.** 표 `lineage_parents(child, parent, relation)`, 재귀 CTE 조회. `GET /api/ops/v1/lineage/{kind}/{id}`. 사건 보기 화면(떨어진 수 표시)은 G2-12 API를 쓴다.
- **검증.** `lineage_recursive_depth_10`.
- **끝.** 재점검 임무 → 원래 소티 → 원래 계획이 한 화면에 이어진다.

#### G6-13 `ops-video` MediaMTX 감독, 인증 훅, 스트림 목록, 영상 시험
- **기능.** OPS-21, OPS-22, PLT-14
- **의존.** G3-04
- **만든다.** `crates/cli-sandbox/src/`(argv 허용목록, Windows Job Object(메모리·시간 상한, 부모 종료 시 함께 종료), Unix는 rlimit), `crates/ops-video/src/`
  - `supervisor.rs`. `cli-sandbox`로 MediaMTX를 Job Object 아래 자식으로 띄운다. 죽으면 다시 띄우고 횟수를 사건으로 남긴다. 판은 `deploy/windows/mediamtx.version`과 sha256.
  - `config.rs`. `mediamtx.yml`을 Rust 타입에서 만든다. `authMethod: http`, 인증 훅 경로는 상수 하나를 설정 생성과 라우터가 같이 쓴다. `webrtcAllowOrigins`는 GCS 출처 하나. API는 127.0.0.1:9997.
  - `auth_hook.rs`. `POST /api/ops/v1/internal/media-auth`(localhost만).
  - `streams.rs`. 2 s마다 MediaMTX API를 읽어 차이만 스트림 `Ops(VideoStream)`. WHEP URL은 서버가 정한다. 영상 없음 사유는 닫힌 enum. `GET /api/ops/v1/vehicles/{sysid}/video`.
  - 영상 서버 연결 시험 `POST /api/platform/v1/video/test`.
- **검증.** `config_origin_not_wildcard`, `child_dies_with_parent`(windows-only), `auth_hook_path_shared_constant`, 운용 시나리오 `video_test_source.py`(video 스택).
- **끝.** 시험 원천이 MediaMTX를 거쳐 스트림 목록에 뜬다.

#### G6-14 운용 영상 카드와 시뮬 영상 경로
- **기능.** 없음(부록 B)
- **의존.** G6-13, G5-20
- **만든다.** `web/apps/gcs/src/ops/video/`(WHEP 재생, 영상 없음 사유 문구, 끌 수 있는 카드), `ops-video/src/relay.rs`(`RelayPathPort` 구현. 시뮬 기체 붙이기가 `rtsp://<sim_pc>:47102+4n`을 경로로 등록하고 정리 때 지운다. 기본 720p, 처리량 경고).
- **검증.** 화면, 운용 시나리오 `fake_studio_video.py`.
- **끝.** 운용 화면에서 실기체·시뮬 기체 영상이 같은 카드로 뜬다.

#### G6-15 G6 시나리오 묶음과 시연
- **기능.** 없음(부록 B)
- **의존.** G6-14, G6-12, G6-17
- **만든다.** `parity/e2e/scenarios/records_full.py`(비행 → 자동 받기 → 판정 → 내보내기 → 들여오기), `review_ui_smoke.py`, `docs/demo/g6.md`.
- **검증.** 운용. G6 시나리오 전부 skip 0.
- **끝.** G6 끝 조건 전부.

#### G6-16 순찰 회차 기록과 비교
- **기능.** MIS-42
- **의존.** G6-05, G4-24
- **만든다.** `ops-records/src/patrol_runs.rs`. `PatrolRun { route_key, upload_id, sortie_key, started_at, duration_s, visits: Vec<PointVisit>, missed: Vec<(PointId, u16)> }`, `PointVisit { point_id, lap, reached_at, photos: Vec<PhotoRef> }`. 다녀감은 소티의 MISSION_ITEM_REACHED와 업로드 기록의 `PatrolMap`으로 판정한다. 사진은 촬영 시각이 그 점에 머문 구간 안인 것을 짝짓는다. `GET /api/ops/v1/patrols/{route_key}/runs`, `GET /patrols/{route_key}/runs/{id}`, `GET /patrols/{route_key}/compare?a=&b=`(점 id별 사진 짝).
- **검증.** `visits_from_item_reached`, `photos_paired_by_point_id`, `missed_points_listed`, 운용 시나리오 `patrol_runs_compare.py`(`px4-companion` 스택. 두 회차를 날고 비교 응답이 점마다 사진 둘을 준다).
- **끝.** 같은 경로의 두 회차가 점 id로 짝지어지고 빠진 점이 보인다.

#### G6-17 순찰 이력 화면
- **기능.** 없음(부록 B)
- **의존.** G6-16, G6-07
- **만든다.** `web/apps/gcs/src/review/patrols/`(경로별 회차 목록, 회차 상세, 두 회차 사진 나란히 보기).
- **검증.** 화면. `missed_point_marked`(vitest).
- **끝.** 화면에서 두 회차의 같은 점 사진을 나란히 본다.

#### G6-18 사진별 촬영 기록, 보정, 시각 동기, 신뢰도
- **기능.** REC-28
- **의존.** G6-02, G6-11, G5-01, G4-08
- **만든다.**
  - `record-api/src/capture.rs`. `CaptureRecord`(핵심 데이터 모양). 카메라는 `part_id`와 `revision` 값만 싣는다. `record-api`는 `catalog-api`에 기대지 않는다. 위치 고도는 타원체고다.
  - `ops-records/src/capture_join.rs`. 동반 컴퓨터 촬영 기록(G5 채널의 captures), EXIF, 텔레메트리(GLOBAL_POSITION_INT, GPS_RAW_INT의 fix, ATTITUDE, GIMBAL_DEVICE_ATTITUDE_STATUS, 있으면 CAMERA_FEEDBACK), 카탈로그 카메라 사양(G5-01)을 사진 시각에 보간해 붙인다. 카메라 사양은 `catalog-api`의 부품 조회 trait로 읽는다. `catalog-api`는 형식과 trait만 가진 포트 crate라 따로 포트를 두지 않는다. 이 PR이 `parity/crate_graph.toml`의 `ops-records` 허용 의존에 `catalog-api`를 더한다. `record-api`는 여전히 `catalog-api`에 기대지 않는다. 시각 원천은 `GnssPps > CompanionNtp > SystemTimeAnchor > ExifClock` 순이다. SYSTEM_TIME 시계 기준을 맡은 단위가 없었다. 이 단위가 GCS 쪽 기준(`SystemTimeAnchor`, 왕복 지연의 절반을 오차로)을 만든다.
  - 신뢰도는 표로 정한다. 위치는 fix 종류와 sigma, 시각은 sigma_ms와 속도로 바꾼 위치 오차, 사진은 셔터·속도로 어림한 흐림 px와 노출이다. 표는 데이터 파일이고 바꾸면 형식 판이 오른다.
  - 아카이브(G6-11)에 소티마다 `captures.jsonl`과 `calibration/*.json`을 더하고 형식 판을 올린다.
- **검증.** 안전·계약(아카이브 형식). `capture_join_interpolates_pose`, `time_source_priority`, `rtk_float_lowers_pose_confidence`, `blur_estimate_from_shutter_and_speed`, `captures_round_trip_in_archive`, 형식 시험 파일 `record-api/tests/fixtures/minimal.simisortie`의 `captures.jsonl`.
- **끝.** SITL 월드 캡처 소티의 아카이브에 사진마다 기록이 있고, RTK float 구간의 사진이 낮은 위치 신뢰도로 나온다.

#### G6-19 `capture-quality` 공용 crate. 품질 지도와 재촬영 계획
- **기능.** 없음(부록 B)
- **의존.** G6-18, G4-34, G4-33
- **만든다.**
  - 새 crate `crates/capture-quality`. 의존은 `world-api`, `record-api`, `simi-geo`만 둔다. `parity/crate_graph.toml`에 행을 더하고 `ops-records`의 허용 의존에 `capture-quality`와 `world-api`를 더한다. Studio가 태그로 가져오는 crate 목록에 있다.
  - `assess`. `Geometry` 단계는 실제 촬영 위치와 자세로 발자국을 지형(`GroundModel`. GCS는 G4-05 지형, Studio는 DTM)에 투영해 셀마다 시점 수, 시점 각 분포, 스테레오 각 8~60° 쌍 수, 입사각, GSD를 센다. 신뢰도 낮은 사진은 세지 않는다. `PreviewSfm` 단계는 희소 점의 재투영 오차, 트랙 수, 기선/깊이 비로 어림한 삼각측량 불확실도, 정합되지 못한 사진을 더한다. `Predictor` 점수가 있으면 셀 점수에 섞는다. 가중치는 데이터 파일 `weights@1.toml`이다.
  - `plan_reshoot`. 대상마다 국소 연직+4방향 격자나 짧은 평행 띠 후보를 만들고, 새 시점 3장 이상과 스테레오 각 8~60°를 만족하는 후보만 남긴다. 예산(사진 수, 경로, 시간, 고도 범위) 안에서 점수 이득/비용으로 탐욕적 띠 묶음 고르기를 한다. 고도 상한 판정은 G4-34가 한다.
  - `trait QualityPredictor`만 이 crate에 둔다. 구현은 G6-21의 보조 프로세스다.
  - COLMAP 4.x 희소 모델(`cameras.bin`, `images.bin`, `points3D.bin`) 읽기와 형식 시험 파일 `capture-quality/tests/fixtures/colmap_sparse_min/`.
  - Preview 매개변수 표 `preview@1.toml`(긴 변 px, 이웃 매칭 수, 시간 예산). Studio 처리 모드(S2-17)의 Preview가 같은 표를 가리킨다.
  - 고르기 방식은 OpenFlyScan(Apache-2.0)을 참고한다. 코드를 옮기면 NOTICE를 단다.
- **검증.** 계산. `geometry_stage_finds_missing_trigger_strip`, `low_confidence_images_not_counted`, `stereo_angle_window_applied`, `sfm_stage_flags_unregistered_images`, `predictor_scores_blend_into_cells`, `selection_respects_every_budget`, `targets_get_three_views_in_angle_window`, `colmap_sparse_fixture_reads`, `same_input_same_request`(GCS와 Studio가 같은 입력에 같은 요청을 낸다). `cargo xtask graph`가 의존 셋 밖 화살표를 막는다.
- **끝.** 띠 하나를 뺀 합성 소티에서 `Geometry`와 `PreviewSfm` 단계가 모두 그 자리를 상위 대상으로 내고, 예산을 지킨 `ReshootRequest`가 나온다.

#### G6-20 현장 GCS 착륙 뒤 분석 실행기
- **기능.** REC-29
- **의존.** G6-03, G6-19, G4-34, G4-05, G6-13
- **만든다.**
  - `ops-records/src/field_analysis.rs`. 자동 받기(G6-03)가 끝난 소티의 사진과 `CaptureRecord`, 업로드 기록의 `CaptureManifest`(촬영 목표), G4-05 지형, 기계 자원(CPU 코어, RAM, GPU와 VRAM)을 받는다. 작업 상태는 `Queued → Geometry → PreviewSfm → Predictor → Planned`이고, 단계를 건너뛰면 `Planned { stages }`에 실제로 돈 단계만 적는다. `Geometry` 결과는 늘 먼저 나온다. 결과 없이 멈추지 않는다. 분석 기록(단계, 걸린 시간, 최대 RAM·VRAM, 줄인 해상도)은 소티 색인에 남는다.
  - Preview 정합. 판 고정한 COLMAP 4.x 실행 파일을 자식 프로세스(`cli-sandbox`, G6-13이 만든다)로 부른다. 이 PR이 `parity/crate_graph.toml`의 `ops-records` 허용 의존에 `cli-sandbox`를 더한다(특징 추출, 촬영 위치로 이웃을 좁힌 spatial 매칭, global mapper). 설치본은 CUDA 판과 CPU 판을 둘 다 싣고 시작 때 GPU를 감지해 고른다.
  - 기준 기계는 현장 팀의 RTX 4060 노트북 GPU 8 GB, RAM 32 GB 노트북이다(사용자 2026-12-09). 이 기계에서 예측기(G6-21)가 켜진 채로 돌고 시간 예산을 잰다. 긴 변 1600 px. GPU 없는 기계는 예외 경로다. CPU 판 COLMAP, 긴 변 1000 px, 매칭 이웃 수를 줄이고 예측기를 건너뛴다. 설치 문서와 시스템 점검(`CheckCode`)에 이 표를 싣는다.
  - 시간 예산 기본값은 소티당 10분이다(배터리 교체 시간에 맞춘 제안 값, 설정 가능). 처음 20장으로 처리율을 재서 예산을 넘을 것 같으면 `Geometry`가 짚은 셀과 그 이웃의 사진만 정합한다. 그래도 넘으면 `Geometry`만으로 계획하고 그 사실을 기록과 API 응답에 적는다.
  - 자원 보호. 자동 실행은 `ArmedGuard(BackgroundDefer)`가 막는 동안 미룬다. 다른 기체가 날고 있을 때 운용자가 직접 시작하면 낮은 우선순위, 코어 절반, GPU 미사용으로 돌고 그 결정이 감사 기록에 남는다. `crates/ops-api/src/guard.rs`에 `FieldAnalysis`를 더한다(명세 부록 B).
  - 요청은 출처 `GcsField`로 G4-34 `intake`에 들어가 승인 대기에 선다. 조립 코드가 `ops-records`의 `ReshootSink` 포트를 `ops-mission`의 `intake`로 구현한다. `ops-records`는 `ops-mission`에 기대지 않는다.
  - `POST /api/ops/v1/sorties/{key}/field-analysis`(다시 돌리기, 같은 현장 여러 소티 묶음), `GET .../field-analysis`(상태와 `QualityMap`), 스트림 `Records(FieldAnalysisProgress)`.
- **검증.** 계산과 안전·계약. `cpu_only_analysis_completes_within_budget`(GPU 없는 CI 기계, 120장 축소 소티), `falls_back_to_geometry_when_over_budget`, `geometry_result_available_before_sfm`, `auto_run_deferred_while_armed`, `manual_run_while_armed_is_throttled_and_audited`, `b_site_field_analysis`, `field_request_waits_for_operator_approval`. SITL e2e `field_reshoot_same_visit`(착륙 → 분석 → 요청 → 승인 → 업로드 → 두 번째 소티).
- **끝.** 트리거 띠 하나를 끊은 SITL 소티가 착륙한 뒤, GPU 없는 기계에서 시간 예산 안에 그 띠가 재촬영 요청으로 나오고, G4-34 검사를 지나 승인 대기에 서며, 승인하면 같은 세션에서 업로드된다.

#### G6-21 OpenFlyScan Pi3X 품질 예측기 (둘째 단계)
- **기능.** 없음(부록 B)
- **의존.** G6-19, G6-20
- **만든다.**
  - 덮기는 충분해 보여도 재구성이 나빠질 자리를 OpenFlyScan 예측기로 짚는다. 둘째 단계다. 기하 단계가 어느 기계에서나 몇십 초에 끝나고 가장 흔한 실패(트리거 누락, 겹침 부족)를 잡기 때문이다. GPU 기계에서만 기하 단계 뒤에 켜고, 없으면 건너뛴다.
  - 보조 실행 파일 `apps/simi-predictor`(Rust, ONNX Runtime). OpenFlyScan 예측기와 Pi3X 백본을 ONNX로 내보낸 모델을 읽어 돈다. 서버 프로세스 밖에서 돌아 크래시를 가둔다. 설치본에 Python이 없다는 결정(계획에서 정한 것 12, 30)을 지킨다.
  - ONNX 내보내기가 이 단위의 첫 PR이다(위험을 앞에 둔다). Pi3X 연산이 ONNX로 내보내지지 않으면 이 단위를 멈추고 결정 12, 30을 다시 여는 결정 변경을 기록한다(계획 PR). 그 결정이 나기 전에는 어떤 Python도 설치본에 싣지 않는다. 그동안 현장 분석은 기하와 Preview 단계만으로 돈다.
  - GPU 감지. VRAM이 모자라면 해상도를 줄이고, 그래도 안 되면 단계를 건너뛰고 기록한다. CPU에서는 돌리지 않는다. Pi3 계열 fp16 가중치는 약 2 GB로 어림한다(추정, 첫 PR에서 잰다).
  - Studio는 같은 ONNX 모델과 같은 보조 실행 파일을 컨테이너에서 쓴다(S2-31).
  - 라이선스(정보). OpenFlyScan 코드 Apache-2.0, Pi3X 가중치 CC BY-NC 4.0. 납품 전에 검토한다.
- **검증.** 계산과 시뮬 PC. `onnx_export_matches_pytorch_scores`(같은 입력에서 점수 차가 허용 안), `predictor_skipped_without_gpu`, `predictor_reduces_resolution_on_low_vram`, `predictor_gain_on_heldout_rounds`(`public_pistachio_oblique`에서 띠 하나 뺀 판. 기하만 쓴 요청과 비교한 이득을 기록한다. 합격 기준이 아니라 측정). 이득이 없으면 설정에서 끈다.
- **끝.** RTX 4060 노트북에서 같은 소티의 요청에 `Predictor` 단계가 실리고 시간 예산 안에 끝나며, GPU 없는 기계에서는 기하 단계만으로 같은 형식의 요청이 나온다.

## G7. 도우미, 음성, 데스크톱 셸

- **목표.** 운용자가 도우미에게 묻고, 도우미가 근거와 함께 답하고, 바꾸는 일은 승인 카드로만 한다. 데스크톱 셸이 CLI 위임을 받는다.
- **끝 조건.**
  - 모든 라우트가 도우미 분류를 가진다(컴파일 시험, G2-02).
  - 승인 카드가 명세 부록 B 위치를 그대로 지난다(`b_site_assistant_card_execute`).
  - 파이프 벡터 `assistant_bridge_vectors.json`이 통과한다.
  - 시연. 음성 질문 → 근거 있는 답 → 승인 카드로 측량 임무 저장.
- **만드는 것.** `assistant`, `apps/simi-gcs-shell`. 화면은 도우미 패널, 음성.
- **위험.** 도우미 도구가 영역 API를 우회하면 안전 규칙이 새어 나간다. 도구는 HTTP 라우트만 부르고 같은 인증·감사·`ArmedGuard`를 지난다.

#### G7-01 도우미 턴, 근거 대조, 공급자
- **기능.** PLT-31, PLT-32
- **의존.** G3-04
- **만든다.** `crates/assistant/src/`(턴 `POST /api/assistant/v1/turns`, 날짜 근거 행 대조, 공급자 상태 `GET /providers`, 작업별 모델 설정. 공급자 키는 `gcs-secrets.json`). 화면 도우미 패널.
- **검증.** `evidence_rows_required_for_dates`, `provider_down_reports_status`(가짜 공급자).
- **끝.** 가짜 공급자로 한 턴이 근거 행과 함께 돌아온다.

#### G7-02 도구 통로(MCP)와 도구 등록부
- **기능.** PLT-33
- **의존.** G7-01
- **만든다.** `assistant/src/tools.rs`(`RouteSpec.assistant`에서 도구 목록을 만든다. `Read`는 바로, `Proposal`은 카드로, `Forbidden`은 목록에 없다), MCP 서버 `/api/assistant/v1/mcp`.
- **검증.** `forbidden_routes_absent`, `tool_calls_go_through_http_stack`.
- **끝.** 도우미가 기체 상태와 임무 목록을 도구로 읽는다.

#### G7-03 승인 카드
- **기능.** PLT-34
- **의존.** G7-02
- **만든다.** 표 `assistant_cards(id, user_id, requests_json, basis_hash, state)`. `POST /api/assistant/v1/cards/{id}/approve`(승인 때 근거 상태가 바뀌었으면 409 `card_stale`. 실행은 카드 안 각 요청을 원래 라우트로. 시뮬 시작·정지 카드는 없다).
- **검증.** 안전·계약. `b_site_assistant_card_execute`, `card_stale_on_changed_basis`.
- **끝.** 시동 기체에 대한 파라미터 쓰기 카드가 승인해도 거부된다.

#### G7-04 데스크톱 셸과 CLI 위임
- **기능.** PLT-37
- **의존.** G7-02, G6-13
- **만든다.** `apps/simi-gcs-shell/`(Tauri. 서비스 기동 순서에서 PG 단계 없음, 트레이, named pipe 서버, CLI 허용목록은 `cli-sandbox`를 같이 쓴다. 옛 `assistant_bridge_*`, `assistant_cli_*`, `assistant_pipe_server` 동작을 옮긴다).
- **검증.** 안전·계약. `pipe_vectors`(assistant_bridge_vectors.json), `cli_allowlist_rejects_unlisted`(windows-only).
- **끝.** 도우미가 허용된 CLI를 셸에 위임해 결과를 받는다.

#### G7-05 음성 입력과 읽어 주기
- **기능.** PLT-35
- **의존.** G7-01
- **만든다.** `assistant/src/voice/`(ct2rs Whisper 계열 모델, 모델 파일 `var/speech-model/`, 읽어 주기). `POST /api/assistant/v1/speech/transcribe`, `POST /speech/synthesize`.
- **검증.** `transcribe_fixture_korean`(녹음 파일 10개 단어 오류율 기준).
- **끝.** 마이크로 물은 한국어 질문이 텍스트로 바뀐다.

#### G7-06 비행 보고서 만들기
- **기능.** PLT-36
- **의존.** G7-02, G6-09
- **만든다.** `assistant/src/report.rs`(소티 상세·판정을 도구로 읽어 보고서 문서를 만든다). `POST /api/assistant/v1/flight-reports`.
- **검증.** `report_cites_sortie_values`.
- **끝.** 소티 하나의 보고서가 판정 값과 함께 나온다.

#### G7-07 측량 도우미와 외부 AI 이미지 동의
- **기능.** MIS-14, MIS-16
- **의존.** G7-03, G4-04
- **만든다.** `assistant/src/survey.rs`(대화로 측량 조건을 모아 G4 계획기를 도구로 부르고 결과를 카드로), 동의 기록 `user_preferences.external_image_consent`(지도 이미지를 외부 공급자에 보내기 전 동의).
- **검증.** `no_image_sent_without_consent`.
- **끝.** 대화로 만든 측량 계획을 카드로 보관함에 저장한다.

## G8. 설치기, 업그레이드, 백업·복원

- **목표.** 깨끗한 Windows PC에 설치하고, Simi 판 사이를 안전하게 올리고, 백업을 다른 PC에 복원한다.
- **끝 조건.**
  - 깨끗한 Windows 11 VM에 설치 → 첫 실행 → SITL 운용(`install_clean_vm` 작업).
  - 판 N → N+1 업그레이드, exe 교체 중 실패를 주입하면 사본과 옛 exe로 돌아간다.
  - 백업을 다른 VM에 복원해 같은 기체·임무·소티가 보인다.
  - 범위와 끝 정의의 9개 항목 전부.
- **만드는 것.** 조립 코드 `assembly/platform/backup.rs`, `restore.rs`, `deploy/windows/` 설치기, 업그레이드기.
- **위험.** 업그레이드가 비행 중에 서비스를 멈추면 안 된다. `ArmedGuard(Upgrade)`를 설치기와 서버 양쪽에서 본다.

#### G8-01 정기 백업과 즉시 백업
- **기능.** PLT-20
- **의존.** G6-10
- **만든다.** `assembly/platform/backup.rs`(`VACUUM INTO` + 키 + secrets + 설정. 소티 아카이브는 선택. `ArmedGuard(BackupRun)`이면 미룬다). `POST /api/platform/v1/backups`, `GET /backups`, 일정 설정.
- **검증.** `b_site_backup_run`, `backup_opens_standalone`.
- **끝.** 정기 백업 파일 하나로 DB와 키가 모두 돌아온다.

#### G8-02 백업 내보내기와 AI 모델 파일 복원
- **기능.** PLT-21, PLT-22
- **의존.** G8-01
- **만든다.** 내보내기(AES-GCM·scrypt 형식은 옛 것 그대로, 아카이브 목록과 원본 선택), USB 경로 쓰기, 모델 파일 복원(`var/model-artifacts/`로 서명 검사 뒤). `POST /api/platform/v1/backups/{id}/export`, `POST /api/platform/v1/model-files/restore`.
- **검증.** `export_format_matches_python_vector`, `model_restore_checks_signature`.
- **끝.** USB에 쓴 백업을 다른 PC가 읽는다.

#### G8-03 백업에서 복원
- **기능.** PLT-23
- **의존.** G8-02
- **만든다.** `assembly/platform/restore.rs`(검사 → 다음 시작 때 적용할 표시 → `ArmedGuard(RestoreRestart)` → 자기 재시작). `POST /api/platform/v1/restore`.
- **검증.** `b_site_restore_restart`, `restore_roundtrip`(두 번째 인스턴스에서).
- **끝.** 복원 뒤 같은 기체·임무·소티가 보인다.

#### G8-04 Windows 설치기와 설치 관문
- **기능.** PLT-43
- **의존.** G7-04, G6-13, G6-20, G6-21
- **만든다.** `deploy/windows/installer/`(MSI. `simi-gcs.exe` 서비스, 셸, MediaMTX 고정 판, 현장 분석용 COLMAP 4.x 실행 파일(CUDA 판과 CPU 판), ONNX Runtime, `simi-predictor.exe`와 예측기 ONNX 모델. Python은 넣지 않는다. 방화벽 규칙 MAVLink 14600~14849·비컨 14549·8000·8010·8443·MediaMTX, 설치 토큰 생성, 파일 락으로 두 번째 설치 거부), 서명, `release_manifest.json`.
- **검증.** `windows-only` 작업 `install_clean_vm`.
- **끝.** 깨끗한 VM에서 설치하고 첫 실행 마법사가 뜬다.

#### G8-05 데스크톱 셸 종료 확인
- **기능.** PLT-42
- **의존.** G8-04
- **만든다.** 셸 종료 시 `GET /api/platform/v1/quit-check`(`ArmedGuard(ShellQuit)`. 응답이 없으면 막는 쪽으로). 셸 종료 대화.
- **검증.** `b_site_shell_quit`, `quit_blocks_when_server_unreachable`.
- **끝.** 시동 기체가 있으면 셸이 확인을 받는다.

#### G8-06 Simi 판 사이 업그레이드
- **기능.** 없음(부록 B)
- **의존.** G8-04, G8-01
- **만든다.** `deploy/windows/upgrader/`(시동이나 시동 모름 기체가 있으면 거부(`ArmedGuard(Upgrade)`), 서비스 정지, `VACUUM INTO` 사본, exe 교체, 시작 때 자동 마이그레이션, 실패면 사본과 옛 exe로 되돌림), `GET /api/platform/v1/upgrade-check`.
- **검증.** `b_site_upgrade`, `upgrade_rollback_on_migration_failure`(windows-only, 실패 주입).
- **끝.** 판 N에서 N+1로 올리고, 실패를 주입하면 N으로 돌아간다.

#### G8-08 배포 쪽 빠진 연산
- **기능.** 없음(부록 B)
- **의존.** G5-22, G5-26, G5-27, G5-29
- **만든다.** G8-07 기능 지도가 찾은, 합친 단위가 빠뜨린 옛 연산 일곱 개(명세가 그대로 두는 동작이다). `GET /api/fleet/v1/models/{sha256}/revoke-preview`(철회하면 영향받는 기체와 배포), `POST /api/fleet/v1/rollouts/{rollout_id}/remaining-draft`(끝난 배포의 남은 기체로 초안), `POST /api/fleet/v1/rollouts/{rollout_id}/vehicles/{sysid}/retry`(실패한 기체 하나 다시), `POST /api/fleet/v1/jobs/{job_id}/activate`(설치를 마친 job을 활성화로), `GET /api/fleet/v1/rollouts/{rollout_id}/rollback-preview`와 `POST /api/fleet/v1/rollouts/{rollout_id}/rollback`(배포 단위 되돌리기), `DELETE /api/fleet/v1/software/{version}`(쓰는 기체나 진행 중 배포가 있으면 거부). `parity/feature_map/dep.tsv`의 그 일곱 칸. 생성 클라이언트.
- **검증.** 부록 B 불변식(무장·상태 모름 기체에는 활성화도 되돌리기도 보내지 않는다, `ArmedGuard`), 라우트마다 성공과 거부 한 쌍.
- **끝.** dep.tsv의 일곱 칸이 새 연산으로 채워지고, 시동 기체가 있으면 활성화와 되돌리기가 막은 기체를 이름 대며 거부된다.

#### G8-09 플랫폼·기록 쪽 빠진 연산
- **기능.** 없음(부록 B)
- **의존.** G8-02, G6-02
- **만든다.** G8-07 기능 지도가 찾은 빠진 옛 연산 세 개. `GET /api/platform/v1/removable-drives`(백업 내보내기의 `drive`가 고르는 목록과 같은 출처), `GET /api/platform/v1/model-files?drive=`(복원 전에 드라이브의 모델 파일을 보인다), `POST /api/ops/v1/retrievals/{id}/pause`(부분 파일을 남기고 멈춘다. 다시 받기는 지금의 `POST /api/ops/v1/vehicles/{sysid}/retrievals`). `parity/feature_map/plt.tsv`·`rec.tsv`의 그 세 칸. 생성 클라이언트.
- **검증.** `removable_drives_match_export`, `model_files_listed_before_restore`, `retrieval_pause_then_resume_keeps_partial`.
- **끝.** 세 칸이 새 연산으로 채워진다.

#### G8-10 오류 의미 덮기 시험
- **기능.** 없음(부록 B)
- **의존.** G0-06
- **만든다.** `apps/simi-gcs/tests/error_semantics.rs::error_semantics_covered`(각 영역 오류 enum의 `situations()` 합과 처분 목록이 `parity/error_semantics/table.tsv`를 다 덮는다). 빠진 영역의 `situations()`와 덮이지 않은 상황. 처분 목록을 설명하는 `parity/error_semantics/README.md` 한 문장. Studio 기능, `폐기` 기능, 명세가 없앤 연산의 오류 상황은 시험의 처분 목록(`apps/simi-gcs/tests/error_semantics/dispositions.rs`)에 적고 검사기가 그 명세 줄을 확인한다. 2026-12-28
- **검증.** `error_semantics_covered`.
- **끝.** 범위와 끝 정의 5번이 시험으로 선다.

#### G8-07 끝 확인
- **기능.** 없음(부록 B)
- **의존.** G8-03, G8-05, G8-06, G8-08, G8-09, G8-10(기능 지도 빈 칸 0과 범위와 끝 5번이 이 셋에 걸린다. 명세가 없앤 옛 연산, 곧 DEP-01 다시 검사와 PLT-23 단계 조회·버리기는 기능 지도에 `폐기`로 적고 검사기가 그 명세 줄을 확인한다. 2026-12-27)
- **만든다.** `parity/e2e/scenarios/release_full.py`(설치 → 첫 실행 → 운용 → 백업 → 복원), `docs/demo/g8.md`, 범위와 끝 정의 9개 항목의 확인 기록.
- **검증.** 운용. 전체 시나리오 skip 0, `check_feature_map.py --new` 빈 칸 0, `check_plan_coverage.py` 문제 0.
- **끝.** 범위와 끝 정의 전부.

## 부록 A. 기능 덮기

- 명세 색인의 제품 GCS, GCS·Studio, 없음 기능 207개 전부다. GCS·Studio 기능은 GCS 쪽 구현 PR을 적는다. Studio는 공용 crate를 태그로 가져온다.
- 폐기 10개는 만들지 않는다. 대신하는 동작이 있으면 아래 폐기 메모에 적었다.

| ID | 기능 | 단계 | PR |
| --- | --- | --- | --- |
| OPS-01 | 기체 상태 스트림 | G2 | G2-13 |
| OPS-02 | 기체 상태 조회 | G2 | G2-13 |
| OPS-03 | 텔레메트리 원천 병합과 신선도 | G2 | G2-11 |
| OPS-04 | 기체 메시지 로그 | G2 | G2-12 |
| OPS-05 | 채널 실시간 패널 | G5 | G5-09 |
| OPS-06 | 기체 명령 | G2 | G2-15 |
| OPS-07 | 명령 가능 여부 미리보기 | G2 | G2-14 |
| OPS-08 | 비상 조작 | G2 | G2-22 |
| OPS-09 | 지도에서 이동·지정 착륙 | G2 | G2-18 |
| OPS-10 | 짐벌 지향과 조작 | G2 | G2-15 |
| OPS-11 | 경보 | G2 | G2-19 |
| OPS-12 | 기체 준비 상태 | G2 | G2-19 |
| OPS-13 | 장치 진단 | G5 | G5-03 |
| OPS-14 | 장치 신원 경보 | G5 | G5-05 |
| OPS-15 | 펜스 등록부 | G2 | G2-16 |
| OPS-16 | GCS 침범 판정 | G2 | G2-16 |
| OPS-17 | 온보드 펜스 올리기·확인·지우기 | G2 | G2-17 |
| OPS-18 | MAVLink 링크 관리 | G2 | G2-09 |
| OPS-19 | 비컨 발견 목록 조회 | 폐기 | 폐기 |
| OPS-20 | 스트림 요청 주기 | G2 | G2-09 |
| OPS-21 | 영상 스트림 목록 | G6 | G6-13 |
| OPS-22 | 영상 서버 인증 훅 | G6 | G6-13 |
| OPS-23 | 기내 AI 탐지 스트림 | G5 | G5-28 |
| OPS-24 | 표적 정보 패널(픽셀 지정·추적) | 폐기 | 폐기 |
| OPS-25 | 실시간 운용 지도 | G2 | G2-21 |
| OPS-26 | 기체 목록과 인스펙터 | G2 | G2-21 |
| OPS-27 | 임무 진행 표시 | G4 | G4-16 |
| OPS-28 | 시뮬 기체 표시 | G5 | G5-20 |
| MIS-01 | 계획 문서 | G4 | G4-01 |
| MIS-02 | 명령 편집 | G4 | G4-13 |
| MIS-03 | 지도 그리기·수정 | G4 | G4-13 |
| MIS-04 | 계획 검사 | G4 | G4-01 |
| MIS-05 | 펌웨어별 임무 능력 | G4 | G4-01 |
| MIS-06 | 고도 그래프 | G4 | G4-14 |
| MIS-07 | 3D 보기 | G4 | G4-14 |
| MIS-08 | 계획 화면 지오펜스 편집 | G4 | G4-13 |
| MIS-09 | 면적 측량 계획 | G4 | G4-03 |
| MIS-10 | 분담 측량 | G4 | G4-03 |
| MIS-11 | 구간 이격 검사 | G4 | G4-03 |
| MIS-12 | 자동 측량 생성 | G4 | G4-04 |
| MIS-34 | 월드 캡처 임무 | G4 | G4-08 |
| MIS-39 | 월드 캡처 구조물 촬영 | G4 | G4-23 |
| MIS-13 | 도로 피함 구역 | G4 | G4-04 |
| MIS-14 | 측량 도우미 대화 | G7 | G7-07 |
| MIS-15 | 지도로 찾기 | G4 | G4-07 |
| MIS-16 | 외부 AI 이미지 전송 동의 | G7 | G7-07 |
| MIS-17 | AI 연결 관리 (자동 측량 경로) | 폐기 | 폐기 |
| MIS-18 | 임무 보관함 저장·수정 | G4 | G4-02 |
| MIS-19 | 보관함 정리 | G4 | G4-02 |
| MIS-20 | 임무 이력 보기·되돌리기 | G4 | G4-02 |
| MIS-21 | 파일 내보내기·가져오기 | G4 | G4-02 |
| MIS-22 | 기체 임무 업로드 | G4 | G4-09 |
| MIS-23 | 올린 임무 조회 | G4 | G4-09 |
| MIS-24 | 기체 임무 대조·읽어 오기 | G4 | G4-10 |
| MIS-25 | 기체 임무 지우기 | G4 | G4-11 |
| MIS-26 | 임무 재개 | G4 | G4-12 |
| MIS-27 | 지형 표고 조회 | G4 | G4-05 |
| MIS-28 | 지형 표면 격자 | G4 | G4-05 |
| MIS-29 | 지형·월드 패키지 들여오기 | G4 | G4-06 |
| MIS-30 | 배경지도 상태와 타일 | G4 | G4-07 |
| MIS-31 | 지도 내려받기 | G4 | G4-07 |
| MIS-32 | 내려받은 지역 관리 | G4 | G4-07 |
| MIS-33 | 임무 비행 시간·배터리 판정 | G5 | G5-31 |
| MIS-35 | 지형 추종 고도 | G4 | G4-19 |
| MIS-36 | 공역 자료 받아 두기 | G4 | G4-20 |
| MIS-37 | 공역 검사와 업로드 거부 | G4 | G4-21 |
| MIS-38 | 임무 안전 설정 | G4 | G4-22 |
| MIS-40 | 순찰 경로 | G4 | G4-24 |
| MIS-41 | 회랑 임무 | G4 | G4-25 |
| MIS-42 | 순찰 회차 기록과 비교 | G6 | G6-16 |
| MIS-43 | 경계·선 파일 들여오기 | G4 | G4-26 |
| MIS-44 | 비행 전 시뮬 리허설 | G4 | G4-27 |
| MIS-45 | 경유점 템플릿 | G4 | G4-30 |
| MIS-46 | 여러 기체 4D 충돌 회피 | G4 | G4-31 |
| MIS-47 | 월드 캡처 프로필 조합 | G4 | G4-33 |
| MIS-48 | 재촬영 요청과 운용자 승인 | G4 | G4-34 |
| REC-01 | 소티 목록 | G6 | G6-04 |
| REC-02 | 달력 집계 | G6 | G6-04 |
| REC-03 | 지도 항적 여러 건 | G6 | G6-04 |
| REC-04 | 여러 소티 함께 보기 | G6 | G6-04 |
| REC-05 | 시뮬 소티 구분 | G6 | G6-04 |
| REC-06 | 소티 상세 | G6 | G6-05 |
| REC-07 | 비행한 계획 | G6 | G6-05 |
| REC-08 | 항적 시계열 | G6 | G6-05 |
| REC-09 | 소티 지형 여유 | G6 | G6-05 |
| REC-10 | 비효율 구간 | G6 | G6-05 |
| REC-11 | 소티 파일 내려받기와 재생 | G6 | G6-06 |
| REC-12 | 3D 다시 보기 화면 | G6 | G6-08 |
| REC-13 | 소티 촬영 판정 | G6 | G6-09 |
| REC-14 | 여러 소티 함께 판정 | G6 | G6-09 |
| REC-15 | 재점검 임무 만들기 | G6 | G6-09 |
| REC-16 | 기체 소티 목록과 받기 상태 | G6 | G6-01 |
| REC-17 | 받기 시작 | G6 | G6-02 |
| REC-18 | 받기 작업 관리와 보관소 용량 | G6 | G6-02 |
| REC-19 | 착륙 뒤 자동 받기 | G6 | G6-03 |
| REC-20 | 기체 원본 해제 | G6 | G6-03 |
| REC-21 | FC 로그 받기 양보 | G6 | G6-03 |
| REC-22 | 소티 삭제 | G6 | G6-10 |
| REC-23 | 소티 아카이브 내보내기·들여오기 | G6 | G6-11 |
| REC-24 | 보관본 점검과 파생 캐시 다시 만들기 | G6 | G6-10 |
| REC-25 | GCS 사건 기록 | G2 | G2-12 |
| REC-26 | 데이터 계보 | G6 | G6-12 |
| REC-27 | 작업 감사 기록 (별도 저널) | 폐기 | 폐기 |
| REC-28 | 사진별 촬영 기록과 신뢰도 | G6 | G6-18 |
| REC-29 | 현장 착륙 뒤 품질 분석 | G6 | G6-20 |
| FLT-01 | 등록 후보 찾기 | G5 | G5-05 |
| FLT-02 | 주소로 에이전트 진단 | G5 | G5-03 |
| FLT-03 | 페어링 코드로 기체 등록 | G5 | G5-05 |
| FLT-04 | 페어링 해제 | G5 | G5-07 |
| FLT-05 | 기체 등록부 목록·수정 | G5 | G5-04 |
| FLT-06 | 기체 등록 삭제 | G5 | G5-07 |
| FLT-07 | Studio 시뮬 기체 받아들이기 | G5 | G5-20 |
| FLT-08 | 등록부 브라우저 저장 모드 | 폐기 | 폐기 |
| FLT-09 | 기체 팀 | G5 | G5-06 |
| FLT-10 | 플릿 준비 상태 | G5 | G5-06 |
| FLT-11 | 다기체 이착륙 순서 | G2 | G2-18 |
| FLT-12 | 탑재 장비 모델 조회 | G5 | G5-01 |
| FLT-13 | 탑재 장비 개체 관리 | G5 | G5-08 |
| FLT-14 | 장착·탈거 | G5 | G5-08 |
| FLT-15 | 장착 이력 조회 | G5 | G5-08 |
| FLT-16 | 기체 설계 연결 | G5 | G5-10 |
| FLT-17 | 현장 프로필 | G5 | G5-11 |
| FLT-18 | RTK 프로필 | G5 | G5-11 |
| FLT-19 | NTRIP 연결 시험 | G5 | G5-11 |
| FLT-20 | 프로필 일괄 적용 | G5 | G5-13 |
| FLT-21 | 기체 설정 상태와 적용 | G5 | G5-12 |
| FLT-22 | 설정 적용 승인 | G5 | G5-12 |
| FLT-23 | 기체 MAVLink 서명 | G5 | G5-13 |
| FLT-24 | 현장 단위 서명 강제 | G5 | G5-13 |
| FLT-25 | 연결 설정 마법사 | G5 | G5-14 |
| FLT-26 | 동반 컴퓨터 프로비저닝 | G5 | G5-14 |
| FLT-27 | 방금 찍은 사진 | G5 | G5-09 |
| FLT-28 | 파라미터 목록과 다시 받기 | G5 | G5-15 |
| FLT-29 | 파라미터 설명과 묶음 화면 | G5 | G5-15 |
| FLT-30 | 파라미터 쓰기 | G5 | G5-16 |
| FLT-31 | 센서·조종기 보정 | G5 | G5-17 |
| FLT-32 | 오토파일럿 재부팅 | G5 | G5-17 |
| FLT-33 | ESC 보정 | G5 | G5-16 |
| FLT-34 | 설정 마법사 | G5 | G5-18 |
| FLT-35 | 기준 기체 설정 복제 | G5 | G5-18 |
| FLT-36 | 설계 대비 파라미터 비교 | G5 | G5-18 |
| FLT-37 | 기체 이력 | G5 | G5-08 |
| DEP-01 | 모델 올리기와 등록 검사 | G5 | G5-21 |
| DEP-02 | 모델 목록과 버전 상세 | G5 | G5-21 |
| DEP-03 | 기체 호환성 판정 | G5 | G5-22 |
| DEP-04 | 모델 승인·철회·검증 기록 | G5 | G5-22 |
| DEP-05 | 모델 보관·삭제 | G5 | G5-22 |
| DEP-06 | 모델 패키지 내려받기 | G5 | G5-23 |
| DEP-07 | 작업 프로필 편집과 리비전 | G5 | G5-25 |
| DEP-08 | 관심 영역 미리보기 영상 | G5 | G5-25 |
| DEP-09 | 기체별 프로필 할당 | G5 | G5-25 |
| DEP-10 | 배포 마법사(미리보기와 실행) | G5 | G5-26 |
| DEP-11 | 배포 초안 | G5 | G5-26 |
| DEP-12 | 작업 목록과 진행 제어 | G5 | G5-27 |
| DEP-13 | job 조회와 개별 제어 | G5 | G5-27 |
| DEP-14 | 되돌리기 | G5 | G5-27 |
| DEP-15 | 전송 리스너와 받기 경로 | G5 | G5-24 |
| DEP-16 | 편대 AI 상태와 요약 | G5 | G5-28 |
| DEP-17 | 기체 AI 상세와 관측 | G5 | G5-28 |
| DEP-18 | 기체 AI 로그 | G5 | G5-28 |
| DEP-19 | AI 켜기·끄기 | G5 | G5-28 |
| DEP-20 | 드론 SW 라이브러리 | G5 | G5-29 |
| DEP-21 | 기체 SW 판과 계약 호환 현황 | G5 | G5-29 |
| DEP-22 | 드론 SW 원격 업데이트 | G5 | G5-29 |
| DEP-23 | 배포 공통 엔진(AI·OTA) | G5 | G5-24 |
| DEP-24 | 배포·모델 데이터 이관 | 폐기 | 폐기 |
| DEP-25 | 배포·AI 상태 변경 구독 | G5 | G5-27 |
| PLT-01 | 로그인·로그아웃·세션 | G2 | G2-03 |
| PLT-02 | 첫 관리자 만들기 | G2 | G2-03 |
| PLT-03 | 가입 신청과 관리자 승인 | G3 | G3-01 |
| PLT-04 | 사용자 관리(역할·비밀번호 재설정·삭제) | G3 | G3-01 |
| PLT-05 | 내 비밀번호 변경과 강제 변경 | G3 | G3-02 |
| PLT-06 | 계정 화면 설정(언어·테마·배경지도·시작 위치) | G3 | G3-03 |
| PLT-07 | 운용 도메인 선택 | 폐기 | 폐기 |
| PLT-08 | 서버 CLI 비밀번호 재설정 | G3 | G3-02 |
| PLT-09 | Studio 연동 서비스 토큰 | G5 | G5-19 |
| PLT-10 | 첫 실행 마법사 진행과 적용 | G3 | G3-06 |
| PLT-11 | GCS 설정 문서 읽기·저장·미리보기 | G3 | G3-04 |
| PLT-12 | 시스템 점검 | G3 | G3-05 |
| PLT-13 | 네트워크 어댑터 목록 | G3 | G3-05 |
| PLT-14 | 영상 서버 연결 시험 | G6 | G6-13 |
| PLT-15 | 설치 토큰 위치와 보안 확인 | G3 | G3-05 |
| PLT-16 | 온라인 지도(VWorld) 키 | G3 | G3-05 |
| PLT-17 | 외부 저장소(PG) 연결·스키마 올리기 | 폐기 | 폐기 |
| PLT-18 | 기존 PG 설치본 이관 | 폐기 | 폐기 |
| PLT-19 | 설정 화면 틀과 분류 | G3 | G3-04 |
| PLT-20 | 정기 백업과 즉시 백업 | G8 | G8-01 |
| PLT-21 | 백업 내보내기(다운로드·USB) | G8 | G8-02 |
| PLT-22 | AI 모델 파일 복원(USB) | G8 | G8-02 |
| PLT-23 | 백업에서 복원 | G8 | G8-03 |
| PLT-24 | 데이터 보존 정책과 정리 | G6 | G6-10 |
| PLT-25 | 감사 기록 조회 | G3 | G3-07 |
| PLT-26 | GCS 상태(생존·준비·상세) | G3 | G3-07 |
| PLT-27 | 지표 수집 | G3 | G3-07 |
| PLT-28 | AI 성능 기준과 모델 저장 위치 | G5 | G5-23 |
| PLT-29 | AI 모델 서명 신뢰 키 | G5 | G5-23 |
| PLT-30 | 드론 SW 서명 신뢰 키 | G5 | G5-29 |
| PLT-31 | 도우미 대화 한 턴 | G7 | G7-01 |
| PLT-32 | 도우미 공급자와 작업별 모델 | G7 | G7-01 |
| PLT-33 | 도우미 도구 통로(MCP)와 도구 등록부 | G7 | G7-02 |
| PLT-34 | 승인 카드 | G7 | G7-03 |
| PLT-35 | 음성 입력과 읽어 주기 | G7 | G7-05 |
| PLT-36 | 비행 보고서 만들기 | G7 | G7-06 |
| PLT-37 | 도우미 CLI 실행 위임 | G7 | G7-04 |
| PLT-38 | 알림함과 토스트 | G3 | G3-08 |
| PLT-39 | 알림 선호 | G3 | G3-08 |
| PLT-40 | API 오류 표시와 재시도 | G2 | G2-20 |
| PLT-41 | 같은 화면 중복 열림 감지 | G3 | G3-08 |
| PLT-42 | 데스크톱 셸 종료 확인 | G8 | G8-05 |
| PLT-43 | 설치·업그레이드 관문 | G8 | G8-04 |
| STU-35 | 시뮬 기체 만들기 마법사 | 폐기 | 폐기 |

### 폐기 메모

| ID | 대신하는 것 |
| --- | --- |
| OPS-19 | 비컨 후보는 플릿 스트림 `Fleet(Candidates)`로만 보인다(G5-05) |
| OPS-24 | 없음. 표적 정보 패널은 만들지 않는다 |
| MIS-17 | 없음. 자동 측량은 외부 AI 연결 없이 서버 계획기로 한다(G4-04) |
| REC-27 | 감사는 `simi-http` 라우트 등록의 `audit` 칸과 두 단계 기록이 맡는다(G2-02) |
| FLT-08 | 등록부는 서버 DB 하나다(G5-04) |
| DEP-24 | 새 제품이라 옮길 데이터가 없다 |
| PLT-07 | 없음. 운용 도메인 선택은 없다 |
| PLT-17 | 저장소는 내장 SQLite 하나다(G2-01) |
| PLT-18 | 새 제품이라 옮길 설치본이 없다 |
| STU-35 | 시뮬 기체는 Studio가 `sim-api`로 붙인다(G5-20) |

## 부록 B. 기능이 없는 PR

- 도구, 공용 crate, 화면만 있는 PR, 시나리오 묶음이다. 화면만 있는 PR의 기능은 서버 PR 줄에 적었다.

| PR | 이유 |
| --- | --- |
| G0-01, G0-02, G0-03, G0-04, G0-05, G0-06, G0-07, G0-08, G0-09 | 기반 도구와 화면 패키지 |
| G1-01, G1-02, G1-03, G1-04, G1-05 | 드론 계약 crate |
| G2-01, G2-02, G2-04, G2-05, G2-06, G2-07, G2-08, G2-10 | 공용 crate, 앱 골격, 링크·코덱 |
| G2-23, G2-24 | 화면(OPS-04, OPS-11, OPS-12, OPS-15, OPS-17의 화면) |
| G2-25, G4-17, G5-32, G6-15 | 단계 시나리오 묶음과 시연 |
| G4-15 | 화면(MIS-09~13, MIS-18~21, MIS-34의 화면) |
| G4-18 | 기체 종류를 멀티로터로 좁힘(OPS-06의 기체 종류 규칙, 사용자 결정 2026-12-09) |
| G4-28 | 화면(MIS-35~38의 화면) |
| G4-36 | 임무 고도 상한(명세 부록 C-9, 계획 결정 27) |
| G4-37 | 복귀 경로와 펜스 판정(명세 부록 C-7, G4-22 조정자 결정 2026-12-11 F2) |
| G4-29 | 화면(MIS-39~41, MIS-43, MIS-44의 화면) |
| G4-32 | 화면(MIS-45, MIS-46의 화면) |
| G6-17 | 화면(MIS-42의 화면) |
| G4-35 | 비행 중 재방문(MIS-48의 비행 중 경로, 후순위) |
| G6-19 | `capture-quality` 공용 crate(REC-29의 계산, Studio 계약) |
| G6-21 | Pi3X 품질 예측기(REC-29의 둘째 단계) |
| G5-02 | 카탈로그 스냅샷 형식과 들여오기(Studio 계약) |
| G5-30 | 명세 부록 B 전수 시험과 명세 부록 C 업로드 관문 |
| G6-07 | 화면(REC-01~11의 화면) |
| G6-14 | 화면(OPS-21의 화면)과 시뮬 영상 경로(Studio 계약) |
| G8-06 | Simi 판 사이 업그레이드(PLT-43의 업그레이드 쪽) |
| G8-08 | 배포 쪽 빠진 옛 연산(DEP-04, DEP-11~14, DEP-20의 나머지 연산, G8-07 기능 지도) |
| G8-09 | 플랫폼·기록 쪽 빠진 옛 연산(PLT-21, PLT-22, REC-18의 나머지 연산, G8-07 기능 지도) |
| G8-10 | 오류 의미 덮기 시험(범위와 끝 5번) |
| G8-07 | 끝 확인 |

## 부록 C. 드론 쪽에 필요한 일

- GCS는 지금 `dx-sky_drone`으로 만들고 시험한다. 아래는 드론 SW가 바뀌어야 깔끔해지는 일과, 그때까지 GCS가 하는 일이다. `simi-drone` 계획이 이 표를 입력으로 받는다.

| 번호 | 드론 쪽에 필요한 일 | 그때까지 GCS가 하는 일 | 관련 PR |
| --- | --- | --- | --- |
| C-1 | wire 계약을 새 이름과 정규 형식으로 정리한다. 서명 머리 `dxsky-v1`, 설정 digest의 pydantic dump 모양 의존, Python repr float 표기가 대상이다 | 바이트 그대로 지킨다. `simi-drone`을 만들 때 계약 벡터를 새로 쓰고 GCS와 함께 바꾼다. 두 판을 함께 받는 기간은 두지 않는다 | G1-01, G1-02 |
| C-2 | 에이전트가 시뮬로 돌고 있음을 스스로 알린다 | 시뮬 여부는 붙이기 요청(`sim-api`)과 등록부 origin으로만 정한다 | G5-20 |
| C-3 | 작업 프로필 적용을 응답으로 확인한다 | 60 s 동안 관측 사실을 보고 없으면 `profile_not_applied` | G5-25 |
| C-4 | OTA를 여러 기체에 트랜잭션으로 시작하는 준비 단계(받기만 하고 대기)를 둔다 | GCS가 모든 기체의 받기 가능 여부를 먼저 확인한 뒤에만 시작한다 | G5-29 |
| C-5 | 촬영 트리거 설정을 capabilities에 싣는다 | PX4 `TRIG_MODE`·`TRIG_INTERFACE`를 업로드 때 실시간으로 읽는다. 읽지 못하면 `capture_trigger_unreadable` | G5-30 |
| C-6 | 소티 목록에 페이지를 둔다 | 목록 응답 16 MiB 상한을 넘으면 `listing_too_large`로 거부한다 | G6-01 |
| C-7 | FC 로그 받기 양보를 명시적 응답으로 준다 | ArduPilot 시동 전 2 s까지 기다리고 다시 검증한다(명세 부록 A-23) | G2-15, G6-03 |
| C-8 | 시뮬 카메라 영상 시작을 계약 연산으로 둔다 | 붙이기 때 지금 동반 영상·relay 서비스 명령을 쓰고 GCS가 RTSP를 당겨 온다 | G5-20, G6-14 |
| C-9 | 기록 받기 중 시동이 걸리면 멈춤 상태를 알린다 | `GroundRetrieval` 정책으로 GCS가 판단하고 진행 이벤트로 보인다 | G6-02 |
| C-10 | 드론 SW 패키지 받기를 세션이 아닌 장치 서명으로 한다 | 전송 리스너(8010)의 티켓을 그대로 쓴다. 쿠키 하나 원칙은 화면 쪽에만 적용한다 | G5-24 |
