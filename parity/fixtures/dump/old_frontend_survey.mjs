// Runs the old GCS frontend's separation input on plans read from stdin and writes the legs to stdout.
// Called by survey.py; the old repo path is argv[2]. Input is a list of old-shape plans, output a list of
// plan_separation.buildLegPaths results, one per plan.

import { register } from 'node:module'
import { pathToFileURL } from 'node:url'

const old = process.argv[2]
const src = `${old}/frontend/src`
globalThis.__GCS_SOFTWARE_VERSION__ = 'fixture-dump'
register('./old_frontend_hooks.mjs', import.meta.url, { data: { src } })

const separation = await import(pathToFileURL(`${src}/plan/plan_separation.ts`).href)

let input = ''
for await (const chunk of process.stdin) input += chunk
const plans = JSON.parse(input)
process.stdout.write(JSON.stringify(plans.map((plan) => separation.buildLegPaths(plan))))
