import { describe, expect, test } from 'bun:test'
import type { Did } from '@atcute/lexicons'
import { clientsFor, ok } from '../api/clients'
import { createFakeNetwork } from '../testing/fake-network'
import { deliveriesQuery, secretsQuery, webhooksQuery } from './webhooks'

const ANA: Did = 'did:plc:ttdrpj45ibqunmfhdsb4zdwq'
const NEKO: Did = 'did:plc:7qxjl4ctcyqs6ht2iyo5a6ej'

function world() {
	const network = createFakeNetwork(
		[
			{ did: ANA, handle: 'ana.test', signedIn: true },
			{ did: NEKO, handle: 'neko.test', signedIn: true },
		],
		{ latency: 0 },
	)
	const clients = (did: Did) => clientsFor(did, network.handlerFor(did), 'did:web:wisp.place')
	return { network, ana: clients(ANA), neko: clients(NEKO) }
}

describe('webhook lists, one account at a time', () => {
	test('each account lists its own webhook records, filed under its own key', async () => {
		const { network, ana, neko } = world()
		network.seedRecord(ANA, 'place.wisp.v2.wh', 'a', { url: 'https://a.example', scope: { aturi: `at://${ANA}` } })
		network.seedRecord(NEKO, 'place.wisp.v2.wh', 'n', { url: 'https://n.example' })
		const query = webhooksQuery(ana)
		expect(query.queryKey).toEqual(['account', ANA, 'webhooks'])
		expect((await query.queryFn()).map((hook) => [hook.did, hook.rkey, hook.url])).toEqual([
			[ANA, 'a', 'https://a.example'],
		])
		expect((await webhooksQuery(neko).queryFn()).map((hook) => hook.key)).toEqual([`${NEKO}:n`])
	})

	test("a secret's token is shown once, and never listed; another account cannot see or rotate it", async () => {
		const { ana, neko } = world()
		const created = await ok(ana.wisp.post('place.wisp.v2.secret.create', { input: { name: 'deploy' } }))
		expect(created.token).toBeTruthy()
		const listed = await secretsQuery(ana).queryFn()
		expect(listed).toEqual([{ did: ANA, key: `${ANA}:deploy`, name: 'deploy', createdAt: created.createdAt }])
		expect(JSON.stringify(listed)).not.toContain(created.token)
		expect(await secretsQuery(neko).queryFn()).toEqual([])
		await expect(
			ok(neko.wisp.post('place.wisp.v2.secret.rotate', { input: { name: 'deploy' } })),
		).rejects.toMatchObject({
			status: 404,
		})
		const rotated = await ok(ana.wisp.post('place.wisp.v2.secret.rotate', { input: { name: 'deploy' } }))
		expect(rotated.token).not.toBe(created.token)
		expect((await secretsQuery(ana).queryFn())[0]?.lastRotatedAt).toBe(rotated.rotatedAt)
	})

	test('deliveries come back newest first, marked with their account', async () => {
		const { network, ana } = world()
		const row = {
			rkey: 'a',
			url: 'https://a.example',
			eventKind: 'create' as const,
			eventDid: ANA,
			eventCollection: 'app.bsky.feed.post',
			eventRkey: 'r',
			status: 'ok' as const,
		}
		network.state.deliveries.set(ANA, [
			{ ...row, eventRkey: 'old', deliveredAt: 1_000 },
			{ ...row, eventRkey: 'new', deliveredAt: 2_000 },
		])
		const listed = await deliveriesQuery(ana).queryFn()
		expect(listed.map((delivery) => [delivery.did, delivery.eventRkey])).toEqual([
			[ANA, 'new'],
			[ANA, 'old'],
		])
	})
})
