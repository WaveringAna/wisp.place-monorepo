import { describe, expect, test } from 'bun:test'
import { resolveServiceIdentity, serviceAudiences } from './service-did'

describe('resolveServiceIdentity', () => {
	test('defaults to the production DID and its XRPC service entry', () => {
		expect(resolveServiceIdentity({})).toEqual({ did: 'did:web:wisp.place', serviceIds: ['#wisp_xrpc'] })
		expect(resolveServiceIdentity({ LOCAL_DEV: 'true' }).did).toBe('did:web:localhost')
	})

	test('reads SERVICE_DID and keeps only distinct #fragments of SERVICE_IDS', () => {
		expect(resolveServiceIdentity({ SERVICE_DID: 'did:web:localhost%3A8000', SERVICE_IDS: ' #a, b,#a,,#c ' })).toEqual({
			did: 'did:web:localhost%3A8000',
			serviceIds: ['#a', '#c'],
		})
		expect(resolveServiceIdentity({ SERVICE_IDS: 'no-hash' }).serviceIds).toEqual(['#wisp_xrpc'])
	})

	test('refuses a SERVICE_DID that cannot address an atproto service', () => {
		for (const SERVICE_DID of ['', 'wisp.place', 'did:key:z6Mk', 'did:web:'])
			expect(() => resolveServiceIdentity({ SERVICE_DID })).toThrow('SERVICE_DID')
	})
})

test('service audiences are the bare DID and each published service entry', () => {
	expect(serviceAudiences({ did: 'did:web:wisp.place', serviceIds: ['#wisp_xrpc', '#other'] })).toEqual([
		'did:web:wisp.place',
		'did:web:wisp.place#wisp_xrpc',
		'did:web:wisp.place#other',
	])
})
