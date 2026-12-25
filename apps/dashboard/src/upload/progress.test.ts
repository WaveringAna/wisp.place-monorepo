import { describe, expect, test } from 'bun:test'
import type { DeployProgress } from '@wispplace/site-records'
import { idleUpload, RECENT_FILES, rolloutText, type UploadOutcome, type UploadState, uploadReducer } from './progress'

const file = (label: string, status: 'started' | 'uploaded' | 'reused', total = 3): DeployProgress => ({
	type: 'file',
	status,
	index: 0,
	total,
	label,
})

const after = (...events: DeployProgress[]): UploadState =>
	events.reduce(
		(state, progress) => uploadReducer(state, { type: 'progress', progress }),
		uploadReducer(idleUpload, { type: 'start', title: 'deploy zine', status: 'reading files' }),
	)

describe('upload progress', () => {
	test('counts a file once it is uploaded or found unchanged, not when it starts', () => {
		const state = after(
			file('index.html', 'started'),
			file('a.css', 'started'),
			file('index.html', 'uploaded'),
			file('a.css', 'reused'),
		)
		expect(state.status).toBe('uploading 2/3')
		expect(state.recent).toEqual([
			{ name: 'index.html', status: 'uploaded' },
			{ name: 'a.css', status: 'reused' },
		])
	})

	test('keeps a tail of the files touched, newest last', () => {
		const names = Array.from({ length: RECENT_FILES + 3 }, (_, index) => `f${index}.txt`)
		const state = after(...names.map((name) => file(name, 'uploaded', names.length)))
		expect(state.recent.map((entry) => entry.name)).toEqual(names.slice(-RECENT_FILES))
	})

	test('a second pass over the files starts its count again', () => {
		const state = after(
			file('index.html', 'started', 1),
			file('index.html', 'uploaded', 1),
			{ type: 'phase', phase: 'fallback', totalFiles: 1 },
			file('index.html', 'started', 1),
		)
		expect(state.status).toBe('uploading 0/1')
	})

	test('ends with what happened, and stops running either way', () => {
		const started = after()
		const done = uploadReducer(started, {
			type: 'done',
			outcome: { fileCount: 3, uploadedCount: 1, reusedCount: 2, skipped: [], skippedCount: 0, destination: null },
		})
		expect([done.running, done.outcome?.reusedCount]).toEqual([false, 2])
		const failed = uploadReducer(started, { type: 'fail', error: 'stopped', pdsSizeLimit: false })
		expect([failed.running, failed.error]).toEqual([false, 'stopped'])
	})
})

describe('after the upload', () => {
	const outcome: UploadOutcome = {
		fileCount: 3,
		uploadedCount: 3,
		reusedCount: 0,
		skipped: [],
		skippedCount: 0,
		destination: 'zine.example',
	}
	const ana = { did: 'did:plc:ana', uri: 'at://did:plc:ana/place.wisp.fs/zine', cid: 'c1' } as const
	const neko = { did: 'did:plc:neko', uri: 'at://did:plc:neko/place.wisp.fs/zine', cid: 'c1' } as const
	const uploaded = (manifest?: UploadOutcome['manifest']) =>
		uploadReducer(after(), { type: 'done', outcome: { ...outcome, manifest } })

	test('a public deploy is uploaded but not yet live; a private upload has nothing to wait for', () => {
		expect(uploaded(ana)).toMatchObject({ running: false, rollout: { status: 'waiting' } })
		expect(uploaded().rollout).toBeNull()
	})

	test('no rollout news takes back that the upload succeeded', () => {
		for (const rollout of [
			{ status: 'unconfirmed', why: 'timeout' },
			{ status: 'rejected', reason: 'too_many_files' },
		] as const) {
			const state = uploadReducer(uploaded(ana), { type: 'rollout', manifest: ana, rollout })
			expect(state).toMatchObject({ rollout, error: null, outcome: { fileCount: 3 } })
		}
	})

	test('ignores news of any deploy but the one shown', () => {
		const live = { type: 'rollout', manifest: ana, rollout: { status: 'live' } } as const
		// Another account's site of the same name, an older version of this one, and an upload that has just begun.
		const others = [uploaded(neko), uploaded({ ...ana, cid: 'c2' }), after()]
		for (const state of others) expect(uploadReducer(state, live)).toBe(state)
	})

	test('says it is live only when it is', () => {
		expect(rolloutText({ status: 'live' })).toBe('live everywhere')
		expect(rolloutText({ status: 'rejected', reason: 'siteTooLarge' })).toContain('site too large')
		expect(rolloutText({ status: 'processing', filesCompleted: 3, filesTotal: 12 })).toContain('3/12')
		expect(rolloutText({ status: 'propagating', edgesLeft: 1 })).toContain('1 server to go')
		expect(rolloutText({ status: 'rejected', reason: 'too_many_files' })).toContain('too many files')
		expect(rolloutText({ status: 'unconfirmed', why: 'timeout' })).toStartWith('not confirmed live yet')
		expect(rolloutText({ status: 'unconfirmed', why: 'signIn' })).toContain('sign in again')
	})
})
