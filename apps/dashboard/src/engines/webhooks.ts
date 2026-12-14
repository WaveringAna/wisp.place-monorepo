import type { Nsid } from '@atcute/lexicons'
import {
	isWebhookOwnerAtCapacity,
	MAX_WEBHOOKS_PER_OWNER,
	validateWebhookCreateInput,
	type WebhookCreateInput,
} from '@wispplace/atproto-utils/webhook-policy'
import { type AccountClients, ok } from '../api/clients'
import { listRecordsUpTo } from '../api/list-records'
import { nextTid } from '../api/tid'
import { refusalText, WEBHOOK_COLLECTION } from '../model/webhooks'

const COLLECTION = WEBHOOK_COLLECTION as Nsid

/** The webhook would be refused by wisp's intake, so it is not written. */
export class WebhookRefusedError extends Error {
	override name = 'WebhookRefusedError'
}

/** The account holds as many webhooks as wisp will run for one owner. */
export class WebhookLimitError extends Error {
	override name = 'WebhookLimitError'
	constructor() {
		super(`an account can have ${MAX_WEBHOOKS_PER_OWNER} webhooks`)
	}
}

export interface WebhookWriteOptions {
	/** Plain http to a loopback endpoint, for a dashboard served from loopback during development. */
	allowLoopbackDev: boolean
	rkey?: string
}

/**
 * The account's webhook records, at most one more than the cap: enough to tell whether it is full.
 * The cap is counted here rather than by a server, so two tabs writing at once can both get through;
 * wisp's intake still bounds what it runs.
 */
export const listWebhookRecords = (clients: AccountClients, max = MAX_WEBHOOKS_PER_OWNER + 1) =>
	listRecordsUpTo(clients, WEBHOOK_COLLECTION, max)

/**
 * Writes one webhook record to the account's own repo, after the checks the old webhook route made:
 * the record is the canonical one wisp's intake accepts, and the account is not already full. A
 * record written over its own key is not counted twice.
 */
export async function putWebhook(
	clients: AccountClients,
	input: WebhookCreateInput,
	{ allowLoopbackDev, rkey = nextTid() }: WebhookWriteOptions,
): Promise<{ rkey: string; uri: string }> {
	const validated = validateWebhookCreateInput(input, { allowLoopbackDev })
	if (!validated.ok) throw new WebhookRefusedError(refusalText(validated.kind))
	const existing = await listWebhookRecords(clients)
	const replacing = existing.some((record) => record.uri.endsWith(`/${COLLECTION}/${rkey}`))
	if (!replacing && isWebhookOwnerAtCapacity(existing.length)) throw new WebhookLimitError()
	const { uri } = await ok(
		clients.pds.post('com.atproto.repo.putRecord', {
			input: { repo: clients.did, collection: COLLECTION, rkey, record: { ...validated.record } },
		}),
	)
	return { rkey, uri }
}

export async function deleteWebhook({ did, pds }: AccountClients, rkey: string): Promise<void> {
	await ok(pds.post('com.atproto.repo.deleteRecord', { input: { repo: did, collection: COLLECTION, rkey } }))
}
