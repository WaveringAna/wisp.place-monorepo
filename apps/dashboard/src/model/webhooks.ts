import type { Did } from '@atcute/lexicons'
import type { WebhookCreateValidationResult } from '@wispplace/atproto-utils/webhook-policy'
import type { PlaceWispV2SecretList, PlaceWispV2WebhookListDeliveries } from '@wispplace/lexicons/atcute'

export const WEBHOOK_COLLECTION = 'place.wisp.v2.wh'

export type WebhookEvent = 'create' | 'update' | 'delete'

export interface Webhook {
	did: Did
	rkey: string
	/** Unique across accounts: the React key, and what an action on a row names. */
	key: string
	url: string
	scope: string
	backlinks: boolean
	backlinksOnly: boolean
	events: string[]
	enabled: boolean
	secretId?: string
}

interface WebhookRecordValue {
	scope?: { aturi?: unknown; backlinks?: unknown; backlinksOnly?: unknown }
	url?: unknown
	events?: unknown
	enabled?: unknown
	secretId?: unknown
}

export const webhookKey = (did: string, rkey: string) => `${did}:${rkey}`

const text = (value: unknown) => (typeof value === 'string' ? value : undefined)

/** A `place.wisp.v2.wh` record as listed, read leniently: a record written elsewhere still gets a row. */
export function toWebhook(did: Did, { uri, value }: { uri: string; value: unknown }): Webhook {
	const record = (typeof value === 'object' && value !== null ? value : {}) as WebhookRecordValue
	const rkey = uri.split('/').pop() ?? ''
	return {
		did,
		rkey,
		key: webhookKey(did, rkey),
		url: text(record.url) ?? '',
		scope: text(record.scope?.aturi) ?? '',
		backlinks: record.scope?.backlinks === true,
		backlinksOnly: record.scope?.backlinksOnly === true,
		events: Array.isArray(record.events) ? record.events.filter((event) => typeof event === 'string') : [],
		enabled: record.enabled !== false,
		...(text(record.secretId) ? { secretId: text(record.secretId) } : {}),
	}
}

/** The part of a scope after the DID, which is what tells webhooks apart. */
export const scopePath = (aturi: string) => aturi.replace(/^at:\/\/[^/]+\/?/, '') || 'all records'

export const WEBHOOK_APPS = [
	{ id: 'bluesky', label: 'bluesky', path: 'app.bsky.*' },
	{ id: 'tangled', label: 'tangled', path: 'sh.tangled.*' },
	{ id: 'leaflet', label: 'leaflet', path: 'pub.leaflet.*' },
	{ id: 'wisp', label: 'wisp', path: 'place.wisp.*' },
	{ id: 'blento', label: 'blento', path: 'blue.blento.*' },
	{ id: 'other', label: 'other', path: '' },
] as const

export type WebhookApp = (typeof WEBHOOK_APPS)[number]['id']
export type OtherScope = 'all' | 'collection' | 'record'

export interface ScopeDraft {
	did: string
	app: WebhookApp | null
	path: string
	other: OtherScope
	collection: string
	rkey: string
}

/** Builds the scope AT-URI, or '' while the draft is still incomplete. */
export function buildScope({ did, app, path, other, collection, rkey }: ScopeDraft): string {
	if (!did || !app) return ''
	if (app !== 'other') return path.trim() ? `at://${did}/${path.trim()}` : `at://${did}`
	if (other === 'all') return `at://${did}`
	if (!collection.trim()) return ''
	if (other === 'collection') return `at://${did}/${collection.trim()}`
	return rkey.trim() ? `at://${did}/${collection.trim()}/${rkey.trim()}` : ''
}

export const ALL_WEBHOOK_EVENTS: readonly WebhookEvent[] = ['create', 'update', 'delete']

/** The record leaves `events` out for "every event". */
export const eventsFilter = (events: readonly WebhookEvent[]): WebhookEvent[] | undefined =>
	events.length === ALL_WEBHOOK_EVENTS.length ? undefined : [...events]

export const isLoopbackWebhookHost = (hostname: string): boolean => {
	const normalized = hostname.toLowerCase().replace(/^\[|\]$/g, '')
	return (
		normalized === 'localhost' ||
		normalized.endsWith('.localhost') ||
		normalized === '127.0.0.1' ||
		normalized === '::1'
	)
}

/** Plain http endpoints are for local development: only a dashboard served over http from loopback may write one. */
export const canUseLocalLoopbackWebhookHttp = (pageUrl: string): boolean => {
	try {
		const page = new URL(pageUrl)
		return page.protocol === 'http:' && isLoopbackWebhookHost(page.hostname)
	} catch {
		return false
	}
}

type Refusal = Extract<WebhookCreateValidationResult, { ok: false }>['kind']

const REFUSALS: Partial<Record<Refusal, string>> = {
	url: 'the endpoint must be an https url',
	scope: 'that is not something a webhook can watch',
	events: 'pick at least one event',
	secret_id: 'that signing secret name is not valid',
}

/** What to tell the person when the record would be refused; the endpoint itself is never echoed. */
export const refusalText = (kind: Refusal): string => REFUSALS[kind] ?? 'the webhook could not be made from that'

export type Delivery = PlaceWispV2WebhookListDeliveries.Delivery & { did: Did }

export type SortColumn = 'status' | 'eventKind' | 'eventCollection' | 'url' | 'deliveredAt'
export type SortDirection = 'ascending' | 'descending'
export type StatusFilter = 'all' | 'ok' | 'failed'

export interface DeliveryView {
	query: string
	status: StatusFilter
	column: SortColumn
	direction: SortDirection
}

/** Anything the service recorded other than a success is a failure, whatever it called it. */
export const deliveryFailed = (delivery: Pick<Delivery, 'status'>) => delivery.status !== 'ok'

export function visibleDeliveries<T extends Delivery>(deliveries: readonly T[], view: DeliveryView): T[] {
	const query = view.query.trim().toLowerCase()
	const sign = view.direction === 'ascending' ? 1 : -1
	return deliveries
		.filter((delivery) => view.status === 'all' || (view.status === 'ok') !== deliveryFailed(delivery))
		.filter(
			(delivery) =>
				!query || delivery.eventCollection.toLowerCase().includes(query) || delivery.url.toLowerCase().includes(query),
		)
		.sort((a, b) => sign * a[view.column].localeCompare(b[view.column]))
}

export type Secret = PlaceWispV2SecretList.SecretMeta & { did: Did; key: string }

export const toSecret = (did: Did, meta: PlaceWispV2SecretList.SecretMeta): Secret => ({
	...meta,
	did,
	key: `${did}:${meta.name}`,
})
