import { describe, expect, test } from 'bun:test'
import type { Did } from '@atcute/lexicons'
import {
	buildScope,
	canUseLocalLoopbackWebhookHttp,
	type Delivery,
	eventsFilter,
	scopePath,
	toWebhook,
	visibleDeliveries,
} from './webhooks'

const DID: Did = 'did:plc:ttdrpj45ibqunmfhdsb4zdwq'

const delivery = (overrides: Partial<Delivery>): Delivery => ({
	did: DID,
	rkey: 'w',
	url: 'https://hooks.example/a',
	eventKind: 'create',
	eventDid: 'did:plc:x',
	eventCollection: 'app.bsky.feed.post',
	eventRkey: 'r',
	deliveredAt: '2026-10-03T12:00:00.000Z',
	status: 'ok',
	...overrides,
})

const list = [
	delivery({ eventRkey: '1', deliveredAt: '2026-10-03T10:00:00.000Z', status: 'failed' }),
	delivery({ eventRkey: '2', deliveredAt: '2026-10-03T12:00:00.000Z', eventCollection: 'place.wisp.fs' }),
	delivery({ eventRkey: '3', deliveredAt: '2026-10-03T11:00:00.000Z', url: 'https://other.example/b' }),
]

describe('visibleDeliveries', () => {
	const base = { query: '', status: 'all', column: 'deliveredAt', direction: 'descending' } as const

	test('filters by status and by collection or endpoint text', () => {
		expect(visibleDeliveries(list, { ...base, status: 'failed' }).map((d) => d.eventRkey)).toEqual(['1'])
		expect(visibleDeliveries(list, { ...base, query: 'WISP' }).map((d) => d.eventRkey)).toEqual(['2'])
		expect(visibleDeliveries(list, { ...base, query: 'other.example' }).map((d) => d.eventRkey)).toEqual(['3'])
	})

	test('counts any status other than ok as failed', () => {
		const odd = [...list, delivery({ eventRkey: '4', status: 'timeout' })]
		expect(visibleDeliveries(odd, { ...base, status: 'failed' }).map((d) => d.eventRkey)).toEqual(['4', '1'])
		expect(visibleDeliveries(odd, { ...base, status: 'ok' }).map((d) => d.eventRkey)).toEqual(['2', '3'])
	})

	test('sorts by the chosen column without touching the input', () => {
		expect(visibleDeliveries(list, base).map((d) => d.eventRkey)).toEqual(['2', '3', '1'])
		expect(visibleDeliveries(list, { ...base, direction: 'ascending' }).map((d) => d.eventRkey)).toEqual([
			'1',
			'3',
			'2',
		])
		expect(list.map((d) => d.eventRkey)).toEqual(['1', '2', '3'])
	})
})

describe('webhook url policy', () => {
	test('allows http only for a local loopback development page', () => {
		expect(canUseLocalLoopbackWebhookHttp('http://localhost:8000/editor')).toBe(true)
		expect(canUseLocalLoopbackWebhookHttp('http://127.0.0.1:8000/editor')).toBe(true)
		expect(canUseLocalLoopbackWebhookHttp('https://wisp.place/editor')).toBe(false)
		expect(canUseLocalLoopbackWebhookHttp('http://wisp.place/editor')).toBe(false)
		expect(canUseLocalLoopbackWebhookHttp('not a url')).toBe(false)
	})
})

describe('webhook scopes', () => {
	const draft = { did: DID, app: null, path: '', other: 'all', collection: '', rkey: '' } as const

	test('build from the acting account and the app picked, empty until complete', () => {
		expect(buildScope(draft)).toBe('')
		expect(buildScope({ ...draft, app: 'bluesky', path: 'app.bsky.*' })).toBe(`at://${DID}/app.bsky.*`)
		expect(buildScope({ ...draft, app: 'other' })).toBe(`at://${DID}`)
		expect(buildScope({ ...draft, app: 'other', other: 'collection' })).toBe('')
		expect(buildScope({ ...draft, app: 'other', other: 'record', collection: 'a.b.c', rkey: ' k ' })).toBe(
			`at://${DID}/a.b.c/k`,
		)
	})

	test('are shown by what follows the did', () => {
		expect(scopePath(`at://${DID}`)).toBe('all records')
		expect(scopePath(`at://${DID}/place.wisp.fs`)).toBe('place.wisp.fs')
	})

	test('leave events out when every event is wanted', () => {
		expect(eventsFilter(['create', 'update', 'delete'])).toBeUndefined()
		expect(eventsFilter(['delete'])).toEqual(['delete'])
	})
})

describe('toWebhook', () => {
	test('reads a listed record under its account, defaulting what the record leaves out', () => {
		expect(toWebhook(DID, { uri: `at://${DID}/place.wisp.v2.wh/3abc`, value: { url: 'https://x.example' } })).toEqual({
			did: DID,
			rkey: '3abc',
			key: `${DID}:3abc`,
			url: 'https://x.example',
			scope: '',
			backlinks: false,
			backlinksOnly: false,
			events: [],
			enabled: true,
		})
	})

	test('keeps a record written elsewhere listable, whatever its shape', () => {
		const odd = toWebhook(DID, { uri: `at://${DID}/place.wisp.v2.wh/x`, value: { events: 'all', enabled: 0 } })
		expect(odd).toMatchObject({ events: [], enabled: true, url: '' })
	})
})
