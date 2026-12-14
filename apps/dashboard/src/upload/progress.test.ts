import { describe, expect, test } from 'bun:test'
import type { DeployProgress } from '@wispplace/site-records'
import { idleUpload, RECENT_FILES, type UploadState, uploadReducer } from './progress'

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
