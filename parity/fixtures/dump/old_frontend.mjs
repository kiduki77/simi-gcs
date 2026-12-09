// Runs the old GCS frontend's plan code on cases read from stdin and writes its answers to stdout.
// Called by mission_plan.py; the old repo path is argv[2]. Input and output are one JSON object each.
//
// expand:   { plan, laneId, vehicle } -> { block, mission | rejected, origins }
//           block is plan_upload.uploadBlockReason, the upload dialog's gate. mission is what
//           plan_upload.buildOrderedMission builds, origins the command id each step came from.
// qgc:      { plan, laneId, geofences } -> { file | rejected }
//           file is the QGC .plan text qgc_plan_export.exportQgcPlan writes, parsed back as QGC reads it.
// validate: { plan, vehicle } -> { issues, jumpTargets, lanes }
//           issues is mission_command_validation.planCommandIssues, jumpTargets what each do_jump
//           number points at in each lane's flight order (plan_segments.commandIndexOfNumber), and
//           lanes each lane's expansion as above.
//
// A survey whose planFingerprint is "@match" gets the fingerprint of its own parameters
// (plan_survey.surveyPlanFingerprint), as a survey the server just planned has.

import { register } from 'node:module'
import { pathToFileURL } from 'node:url'

const old = process.argv[2]
const src = `${old}/frontend/src`
globalThis.__GCS_SOFTWARE_VERSION__ = 'fixture-dump'
register('./old_frontend_hooks.mjs', import.meta.url, { data: { src } })

const load = (path) => import(pathToFileURL(`${src}/${path}`).href)
const upload = await load('plan/plan_upload.ts')
const validation = await load('plan/mission_command_validation.ts')
const lanes = await load('plan/plan_lanes.ts')
const segments = await load('plan/plan_segments.ts')
const survey = await load('plan/plan_survey.ts')
const qgc = await load('plan/qgc_plan_export.ts')

function withFingerprints(plan) {
  const fill = (command) =>
    command.planFingerprint === '@match'
      ? { ...command, planFingerprint: survey.surveyPlanFingerprint(command) }
      : command
  return {
    ...plan,
    commonStart: plan.commonStart.map(fill),
    lanes: plan.lanes.map((lane) => ({ ...lane, commands: lane.commands.map(fill) })),
    commonEnd: plan.commonEnd.map(fill),
  }
}

function rejection(error) {
  if (!(error instanceof upload.UploadRejectedError)) throw error
  return error.spec.key
}

function stepCount(commands, vehicle) {
  if (commands.length === 0) return 0
  // Jump targets are remapped against the full list; a prefix only needs the count.
  const flat = commands.map((command) => (command.kind === 'do_jump' ? { ...command, kind: 'clear_roi' } : command))
  return upload.buildMissionSteps({ commands: flat, vehicle }).length
}

function laneMission(plan, laneId, vehicle) {
  const commands = lanes.resolvePlanCommands(plan, laneId)
  let mission
  try {
    mission = upload.buildOrderedMission({
      vehicleId: 'fixture',
      missionId: 'fixture',
      commands,
      vehicle,
      createdAtIso: '2026-01-01T00:00:00.000Z',
    })
  } catch (error) {
    return { rejected: rejection(error) }
  }
  const origins = []
  for (const [index, command] of commands.entries()) {
    const span = stepCount(commands.slice(0, index + 1), vehicle) - stepCount(commands.slice(0, index), vehicle)
    for (let i = 0; i < span; i += 1) origins.push(command.id)
  }
  return { mission, origins }
}

function expand({ plan, laneId, vehicle }) {
  plan = withFingerprints(plan)
  const block = upload.uploadBlockReason(lanes.resolvePlanCommands(plan, laneId), vehicle)
  return { block: block === null ? null : block.key, ...laneMission(plan, laneId, vehicle) }
}

function validate({ plan, vehicle }) {
  plan = withFingerprints(plan)
  const issues = validation.planCommandIssues(plan).map((issue) => ({
    commandId: issue.commandId,
    key: issue.message.key,
    params: issue.message.params ?? null,
  }))
  const jumpTargets = {}
  const expanded = {}
  for (const laneId of plan.lanes.length === 0 ? [null] : plan.lanes.map((lane) => lane.id)) {
    expanded[laneId ?? ''] = laneMission(plan, laneId, vehicle)
    const commands = lanes.resolvePlanCommands(plan, laneId)
    const targets = {}
    for (const command of commands) {
      if (command.kind !== 'do_jump') continue
      const index = segments.commandIndexOfNumber(commands, command.jumpTargetNumber)
      targets[command.id] = index === null ? null : commands[index].id
    }
    jumpTargets[laneId ?? ''] = targets
  }
  return { issues, jumpTargets, lanes: expanded }
}

function qgcExport({ plan, laneId, geofences }) {
  plan = withFingerprints(plan)
  try {
    const text = qgc.exportQgcPlan({ commands: lanes.resolvePlanCommands(plan, laneId), geofences })
    return { file: JSON.parse(text) }
  } catch (error) {
    return { rejected: rejection(error) }
  }
}

let input = ''
for await (const chunk of process.stdin) input += chunk
const cases = JSON.parse(input)
process.stdout.write(
  JSON.stringify({
    expand: cases.expand.map(expand),
    validate: cases.validate.map(validate),
    qgc: (cases.qgc ?? []).map(qgcExport),
  }),
)
