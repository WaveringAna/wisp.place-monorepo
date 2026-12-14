import { describe, expect, test } from 'bun:test'
import type { Did } from '@atcute/lexicons'
import { MAX_WEBHOOKS_PER_OWNER } from '@wispplace/atproto-utils/webhook-policy'
import { clientsFor } from '../api/clients'
import { createFakeNetwork } from '../testing/fake-network'
import { deleteWebhook, putWebhook, WebhookLimitError, WebhookRefusedError } from './webhooks'

// Webhook scopes name canonical DIDs only, so these accounts have real-looking ones.
const ANA: Did = 'did:plc:ttdrpj45ibqunmfhdsb4zdwq'
const NEKO: Did = 'did:plc:7qxjl4ctcyqs6ht2iyo5a6ej'
const WH = 'place.wisp.v2.wh'

function world() {
	const network = createFakeNetwork(
		[
			{ did: ANA, handle: 'ana.test', signedIn: true },
			{ did: NEKO, handle: 'neko.test', signedIn: true },
		],
		{ latency: 0 },
	)
	const clients = (did: Did) => clientsFor(did, network.handlerFor(did), 'did:web:wisp.place')
	const hooks = (did: Did) => network.state.repos.get(did)?.get(WH) ?? new Map()
	return { network, ana: clients(ANA), neko: clients(NEKO), hooks }
}

const input = { scopeAturi: `at://${ANA}`, url: 'https://hooks.example/a', enabled: true }
const dev = { allowLoopbackDev: false }

describe('writing a webhook', () => {
	test("goes to the acting account's own repo as the canonical record", async () => {
		const { ana, hooks } = world()
		const { rkey } = await putWebhook(ana, { ...input, events: ['create'], secretId: 'deploy' }, dev)
		const stored = hooks(ANA).get(rkey)?.value
		expect(stored).toMatchObject({
			$type: WH,
			scope: { aturi: `at://${ANA}` },
			url: 'https://hooks.example/a',
			events: ['create'],
			secretId: 'deploy',
			enabled: true,
		})
		expect(hooks(NEKO).size).toBe(0)
		expect(rkey).toMatch(/^[2-7a-z]{13}$/)
	})

	test('a record wisp would refuse is never written, and the refusal does not echo the url', async () => {
		const { ana, hooks } = world()
		for (const refused of [
			{ ...input, url: 'http://hooks.example/a' },
			{ ...input, url: 'https://user:pw@hooks.example/a' },
			{ ...input, scopeAturi: 'at://ana.test' },
			{ ...input, secretId: 'not/a/name' },
			{ ...input, secret: 'inline', secretId: 'both' },
		]) {
			const failure = await putWebhook(ana, refused, dev).catch((error: unknown) => error)
			expect(failure).toBeInstanceOf(WebhookRefusedError)
			expect((failure as Error).message).not.toContain('hooks.example')
		}
		expect(hooks(ANA).size).toBe(0)
	})

	test('plain http reaches only a loopback endpoint, and only when allowed', async () => {
		const { ana } = world()
		const loopback = { ...input, url: 'http://127.0.0.1:9876/hook' }
		await expect(putWebhook(ana, loopback, dev)).rejects.toBeInstanceOf(WebhookRefusedError)
		await expect(putWebhook(ana, loopback, { allowLoopbackDev: true })).resolves.toBeDefined()
	})

	test(`stops at ${MAX_WEBHOOKS_PER_OWNER} per account, but a full account can still rewrite one of its own`, async () => {
		const { network, ana, neko, hooks } = world()
		for (let index = 0; index < MAX_WEBHOOKS_PER_OWNER; index++)
			network.seedRecord(ANA, WH, `hook-${index}`, { $type: WH, url: 'https://hooks.example', createdAt: '' })

		await expect(putWebhook(ana, input, dev)).rejects.toBeInstanceOf(WebhookLimitError)
		expect(hooks(ANA).size).toBe(MAX_WEBHOOKS_PER_OWNER)
		await putWebhook(ana, input, { ...dev, rkey: 'hook-3' })
		expect(hooks(ANA).get('hook-3')?.value).toMatchObject({ scope: { aturi: `at://${ANA}` } })
		// The cap is each account's own.
		await expect(putWebhook(neko, { ...input, scopeAturi: `at://${NEKO}` }, dev)).resolves.toBeDefined()
	})

	test("deleting removes only that account's record", async () => {
		const { network, ana, hooks } = world()
		network.seedRecord(ANA, WH, 'same', { $type: WH })
		network.seedRecord(NEKO, WH, 'same', { $type: WH })
		await deleteWebhook(ana, 'same')
		expect(hooks(ANA).has('same')).toBe(false)
		expect(hooks(NEKO).has('same')).toBe(true)
	})
})
