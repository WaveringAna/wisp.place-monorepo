import { describe, expect, test } from 'bun:test'
import { PRIVATE_REASONS } from '../apps/labeler/src/reasons'
import { LABELER_DID, LABELER_SERVICE, labelerServiceRecord } from '../apps/labeler/src/service-record'
import { planLabelerService } from './publish-labeler-service'
import { publish } from './publish-permission-sets'

const THEN = '2026-10-16T21:19:59.211Z'
const NOW = '2027-01-02T00:00:00.000Z'

describe('labeler service record', () => {
	test('defines every label that needs a name, and never names a private reason', () => {
		const { policies } = labelerServiceRecord(NOW)
		expect(policies.labelValues).toEqual(['!takedown', '!hide', 'phishing', 'malware', 'spam', 'mass-created'])
		expect(policies.labelValueDefinitions.map((definition) => definition.identifier).sort()).toEqual(
			policies.labelValues.filter((value) => !value.startsWith('!')).sort(),
		)
		const published = JSON.stringify(policies)
		for (const reason of PRIVATE_REASONS) expect(published).not.toContain(reason)
		expect(published).not.toMatch(/ncii|csam|intimate|child|ozone/i)
	})

	test('keeps its first date, and is left alone when nothing changed', () => {
		const older = { ...labelerServiceRecord(THEN), subjectTypes: ['account'] }
		const plan = planLabelerService({ cid: 'bafyold', value: older }, NOW)
		expect(plan).toMatchObject({ action: 'update', swapRecord: 'bafyold', record: { createdAt: THEN } })
		expect(planLabelerService({ cid: 'bafyold', value: plan.record }, NOW).action).toBe('unchanged')
		expect(planLabelerService(null, NOW)).toMatchObject({ action: 'create', record: { createdAt: NOW } })
	})

	test('is put into the moderation account over the version it was compared with', async () => {
		const sent: unknown[] = []
		const fetch = async (_url: string, init?: RequestInit) => {
			sent.push(JSON.parse(String(init?.body)))
			return Response.json({ did: LABELER_DID, accessJwt: 'token' })
		}
		const plan = planLabelerService({ cid: 'bafyold', value: {} }, NOW)
		const home = { repo: LABELER_DID, collection: LABELER_SERVICE }
		await publish('https://pds.example', 'password', [plan], fetch, home)
		expect(sent).toEqual([
			{ identifier: LABELER_DID, password: 'password' },
			{ ...home, rkey: 'self', record: plan.record, swapRecord: 'bafyold' },
		])
	})
})
