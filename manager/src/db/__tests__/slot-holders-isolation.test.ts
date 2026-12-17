import BetterSqlite3 from 'better-sqlite3'
import type Database from 'better-sqlite3'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import { eq } from 'drizzle-orm'
import { ensureProject, loadModelSlice, persistTransition, type NewJobContent } from '../model-bridge.ts'
import { closeDb, openDb, type Db } from '../client.ts'
import { jobs as jobsTable, runners as runnersTable } from '../schema.ts'
import { createReducer } from '../../core/model/reducer.ts'
import { defaultPickRunner } from '../../core/model/picker.ts'

const NOW = 1_800_000_000_000
const CONFIG = {
  mounts: [],
  dockerArgs: {},
  env: {},
  sync: { exclude: [] },
  image: { source: 'registry' as const, image: 'fixture:1' },
  relay: { enabled: false, role: 'client' as const },
  tags: [],
}
const CONTENT: NewJobContent = {
  command: ['true'],
  artifacts: [],
  imageTag: 'fixture:1',
  config: CONFIG,
  syncRulesHash: 'sha256:test',
  jobSecret: 'test-secret',
}

let sqlite: Database.Database
let db: Db

beforeEach(() => {
  const opened = openDb(':memory:')
  sqlite = opened.sqlite
  db = opened.db
  ensureProject(db, 'prj_1', 'p1', NOW)
  ensureProject(db, 'prj_2', 'p2', NOW)
  for (const id of ['run_1', 'run_2']) {
    db.insert(runnersTable)
      .values({
        id,
        name: id,
        hostname: id,
        httpUrl: `http://${id}`,
        workspaceRoot: '/srv/forge',
        state: 'active',
        epoch: 1,
        maxConcurrent: 1,
        lastHeartbeatAt: NOW,
        createdAt: NOW,
      })
      .run()
  }
})

afterEach(() => closeDb(sqlite))

function seedJob(id: string, projectId: string, project: string, status: string, runnerId: string, extra: Record<string, unknown> = {}) {
  db.insert(jobsTable)
    .values({
      id,
      projectId,
      project,
      command: ['true'],
      artifacts: [],
      imageTag: 'fixture:1',
      config: CONFIG,
      syncRulesHash: 'sha256:test',
      status: status as never,
      runnerId,
      leaseExpiresAt: status === 'leased' ? 0 : null,
      runnerEpoch: status === 'assigned' || status === 'running' ? 1 : null,
      executionId: status === 'assigned' || status === 'running' ? `exe_${id}` : null,
      jobSecret: 'test-secret',
      createdAt: NOW,
      ...extra,
    })
    .run()
}

function readJob(id: string) {
  return db.select().from(jobsTable).where(eq(jobsTable.id, id)).get()
}

describe('global slot holders stay outside reducer jobs slices', () => {
  test('every scoped selector keeps foreign holder out of model.jobs but exposes it to picker', () => {
    seedJob('job_foreign', 'prj_2', 'p2', 'leased', 'run_1')
    seedJob('job_target', 'prj_1', 'p1', 'waiting', 'run_2')

    const selectors = [
      { kind: 'byProject', projectId: 'prj_1', project: 'p1' } as const,
      { kind: 'byJobId', jobId: 'job_target' } as const,
      { kind: 'byRunnerId', runnerId: 'run_2' } as const,
    ]
    for (const selector of selectors) {
      const model = loadModelSlice(db, selector, NOW + 1, undefined)
      expect(model.jobs.has('job_foreign'), `${selector.kind} 不得把 foreign holder 放进 reducer jobs`).toBe(false)
      expect(model.slotHolders?.some((job) => job.id === 'job_foreign'), `${selector.kind} 必须给 picker foreign holder`).toBe(true)
    }
  })

  test('own job snapshot is copied so an in-place jobs mutation cannot write through slotHolders', () => {
    seedJob('job_own', 'prj_1', 'p1', 'leased', 'run_1')

    const model = loadModelSlice(db, { kind: 'byProject', projectId: 'prj_1', project: 'p1' }, NOW, undefined)
    const own = model.jobs.get('job_own')!
    const snapshot = model.slotHolders?.find((job) => job.id === 'job_own')!

    expect(snapshot).not.toBe(own)
    own.status = 'failed'
    expect(snapshot.status).toBe('leased')
  })

  test('a Submit transition does not mutate a foreign leased job in memory', () => {
    seedJob('job_foreign', 'prj_2', 'p2', 'leased', 'run_1')

    const before = loadModelSlice(db, { kind: 'byProject', projectId: 'prj_1', project: 'p1' }, NOW, undefined)
    const result = createReducer({ pickRunner: defaultPickRunner })(before, {
      type: 'Submit',
      jobId: 'job_new',
      projectId: 'prj_1',
      project: 'p1',
      tags: [],
    })

    expect(result.accepted).toBe(true)
    expect(result.model.jobs.has('job_foreign')).toBe(false)
    expect(result.model.slotHolders?.find((job) => job.id === 'job_foreign')?.status).toBe('leased')
    expect(result.model.jobs.get('job_new')?.runnerId).toBe('run_2')
  })

  test('persistTransition leaves a foreign leased job unchanged in the database', () => {
    seedJob('job_foreign', 'prj_2', 'p2', 'leased', 'run_1')

    const before = loadModelSlice(db, { kind: 'byProject', projectId: 'prj_1', project: 'p1' }, NOW, undefined)
    const beforeForeign = readJob('job_foreign')
    const result = createReducer({ pickRunner: defaultPickRunner })(before, {
      type: 'Submit',
      jobId: 'job_new',
      projectId: 'prj_1',
      project: 'p1',
      tags: [],
    })

    persistTransition(db, before, result, { newJobContent: new Map([['job_new', CONTENT]]) })

    expect(readJob('job_foreign')).toEqual(beforeForeign)
    expect(readJob('job_new')).toBeDefined()
  })

  test('a heartbeat for another runner does not mark a foreign assigned job uncertain', () => {
    seedJob('job_foreign', 'prj_2', 'p2', 'assigned', 'run_2')

    const before = loadModelSlice(db, { kind: 'byRunnerId', runnerId: 'run_1' }, NOW, undefined)
    const beforeForeign = readJob('job_foreign')
    const result = createReducer({ pickRunner: defaultPickRunner })(before, {
      type: 'Heartbeat',
      runnerId: 'run_1',
      epoch: 1,
      activeJobs: [],
    })

    expect(result.accepted).toBe(true)
    persistTransition(db, before, result)
    expect(readJob('job_foreign')).toEqual(beforeForeign)
  })
})
