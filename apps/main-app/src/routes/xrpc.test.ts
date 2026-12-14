import { describe, expect, test } from 'bun:test'
import { logsDuring } from '../lib/collected-logs'
import { createXrpcServiceJwtVerifier } from './xrpc-auth'
import { bearer, CALLER, call, deps, jwt, requestLogs, SERVICE_DID } from './xrpc-test-kit'

const wispStatus = {
	registration: {
		registered: true as const,
		type: 'wisp' as const,
		domain: 'bunny.wisp.place',
		did: CALLER,
		rkey: 'blog',
	},
	customDomain: null,
}

describe('XRPC router', () => {
	test('answers a query from its params', async () => {
		const asked: string[] = []
		const routeDeps = deps({
			eventualRead: {
				...deps().eventualRead,
				getDomainStatus: async (domain: string) => {
					asked.push(domain)
					return wispStatus
				},
			},
		})
		const response = await call(routeDeps, '/xrpc/place.wisp.v2.domain.getStatus?domain=Bunny.wisp.place')
		expect(response.status).toBe(200)
		expect(await response.json()).toEqual({
			domain: 'bunny.wisp.place',
			kind: 'wisp',
			status: 'verified',
			verified: true,
			siteRkey: 'blog',
		})
		expect(asked).toEqual(['bunny.wisp.place'])
	})

	test('reaches the same method through an alias NSID and a trailing slash', async () => {
		const routeDeps = deps({ eventualRead: { ...deps().eventualRead, getDomainStatus: async () => wispStatus } })
		for (const path of [
			'/xrpc/place.wisp.v2.domain.get-status?domain=bunny.wisp.place',
			'/xrpc/place.wisp.v2.domain.getstatus/?domain=bunny.wisp.place',
		]) {
			const response = await call(routeDeps, path)
			expect(response.status).toBe(200)
			expect(((await response.json()) as { status: string }).status).toBe('verified')
		}
	})

	test('rejects params the lexicon forbids before the handler runs', async () => {
		const response = await call(deps(), '/xrpc/place.wisp.v2.domain.getStatus?domain=ab')
		expect(response.status).toBe(400)
		expect(((await response.json()) as { error: string }).error).toBe('InvalidRequest')
	})

	test('answers an authenticated query as the JWT issuer', async () => {
		const routeDeps = deps({
			eventualRead: {
				...deps().eventualRead,
				getSitesWithDomainsForDid: async (did: string) => {
					expect(did).toBe(CALLER)
					return [
						{
							did: CALLER,
							rkey: 'blog',
							display_name: 'Blog',
							created_at: 1_700_000_000,
							updated_at: 1_700_000_000,
							record_cid: 'bafy',
							domains: [{ type: 'wisp' as const, domain: 'bunny.wisp.place' }],
						},
					]
				},
			},
		})
		const response = await call(routeDeps, '/xrpc/place.wisp.v2.site.get-list', {
			headers: bearer(await jwt('place.wisp.v2.site.getList')),
		})
		expect(response.status).toBe(200)
		expect(await response.json()).toEqual({
			sites: [
				{
					siteRkey: 'blog',
					displayName: 'Blog',
					createdAt: '2023-11-14T22:13:20.000Z',
					updatedAt: '2023-11-14T22:13:20.000Z',
					domains: [{ domain: 'bunny.wisp.place', kind: 'wisp', status: 'verified', verified: true }],
					recordCid: 'bafy',
				},
			],
		})
	})

	test('runs a JSON procedure with its validated input', async () => {
		const deleted: Array<[string, string]> = []
		const routeDeps = deps({
			deleteWebhookSecret: async (did: string, name: string) => {
				deleted.push([did, name])
				return true
			},
		})
		const response = await call(routeDeps, '/xrpc/place.wisp.v2.secret.delete', {
			method: 'POST',
			headers: { ...bearer(await jwt('place.wisp.v2.secret.delete')), 'content-type': 'application/json' },
			body: JSON.stringify({ name: 'deploy-hook' }),
		})
		expect(response.status).toBe(200)
		expect(await response.json()).toEqual({})
		expect(deleted).toEqual([[CALLER, 'deploy-hook']])
	})

	test('hands a multipart procedure the unread request body', async () => {
		const ingested: Array<{ name: string; paths: string[]; text: string }> = []
		const routeDeps = deps({
			privateSites: {
				...deps().privateSites,
				ingestPrivateSite: async ({ name, files }) => {
					ingested.push({
						name,
						paths: files.map((file) => file.path),
						text: new TextDecoder().decode(files[0]?.bytes),
					})
					return {
						siteId: '3kprivatesite',
						name,
						fileCount: files.length,
						totalBytes: 5,
						expiresAt: null,
						createdAt: new Date('2026-01-01T00:00:00.000Z'),
					} as never
				},
			},
		})
		const form = new FormData()
		form.set('name', 'secret notes')
		form.append('files', new File(['hello'], 'index.html', { type: 'text/html' }))
		const response = await call(routeDeps, '/xrpc/place.wisp.v2.privateSite.create', {
			method: 'POST',
			headers: bearer(await jwt('place.wisp.v2.privateSite.create')),
			body: form,
		})
		expect(response.status).toBe(200)
		expect(await response.json()).toMatchObject({
			siteId: '3kprivatesite',
			name: 'secret notes',
			fileCount: 1,
			createdAt: '2026-01-01T00:00:00.000Z',
		})
		expect(ingested).toEqual([{ name: 'secret notes', paths: ['index.html'], text: 'hello' }])
	})

	test('refuses an anonymous call to an authenticated method', async () => {
		const response = await call(deps(), '/xrpc/place.wisp.v2.site.getList')
		expect(response.status).toBe(401)
		expect(await response.json()).toEqual({ error: 'AuthenticationRequired', message: 'authentication required' })
	})

	test('answers an unknown NSID with a quiet 404 and never resolves its credentials', async () => {
		let resolutions = 0
		const counting = createXrpcServiceJwtVerifier(
			{ did: SERVICE_DID, serviceIds: ['#wisp_xrpc'] },
			{
				resolver: async () => {
					resolutions++
					return [{ address: '93.184.216.34', family: 4 }]
				},
				transport: async () => Response.json({}),
			},
		)
		const token = await jwt('com.atproto.sync.subscribeRepos')
		const logs = await logsDuring('main-app', async () => {
			const response = await call(deps({ verifier: counting }), '/xrpc/com.atproto.sync.subscribeRepos', {
				headers: bearer(token),
			})
			expect(response.status).toBe(404)
			expect(await response.text()).toBe('Not Found')
		})
		expect(requestLogs(logs)).toEqual([])
		expect(resolutions).toBe(0)
	})

	test('answers the wrong HTTP method with 405', async () => {
		const response = await call(deps(), '/xrpc/place.wisp.v2.site.getList', { method: 'POST' })
		expect(response.status).toBe(405)
		expect(response.headers.get('allow')).toBe('GET, HEAD')
		expect(((await response.json()) as { error: string }).error).toBe('InvalidRequest')
	})
})

describe('XRPC credentials that do not verify', () => {
	const now = Math.floor(Date.now() / 1000)
	for (const [label, token, message, challenge] of [
		[
			'expired',
			() => jwt('place.wisp.v2.site.getList', { issuedAt: now - 120, expiresIn: 60 }),
			'jwt is expired',
			'Bearer error="JwtExpired"',
		],
		['malformed', async () => 'not.a.jwt', 'jwt is malformed', 'Bearer error="BadJwt"'],
		[
			'for another audience',
			() => jwt('place.wisp.v2.site.getList', { audience: 'did:web:elsewhere.example' }),
			'jwt audience does not match (expected one of: did:web:wisp.place, did:web:wisp.place#wisp_xrpc)',
			'Bearer error="InvalidAudience"',
		],
		[
			'for another method',
			() => jwt('place.wisp.v2.secret.list'),
			'jwt lexicon method does not match (expected place.wisp.v2.site.getList)',
			'Bearer error="BadJwtLexiconMethod"',
		],
	] as const) {
		test(`refuses a token ${label} with an XRPC 401`, async () => {
			const credentials = bearer(await token())
			const logs = await logsDuring('main-app', async () => {
				const response = await call(deps(), '/xrpc/place.wisp.v2.site.getList', { headers: credentials })
				expect(response.status).toBe(401)
				expect(response.headers.get('www-authenticate')).toBe(challenge)
				expect(await response.json()).toEqual({ error: 'AuthenticationRequired', message })
			})
			expect(requestLogs(logs)).toEqual([
				['info', '[XRPC] Incoming'],
				['warn', '[XRPC] Failed'],
			])
		})
	}

	test('refuses a non-bearer authorization header', async () => {
		const response = await call(deps(), '/xrpc/place.wisp.v2.site.getList', {
			headers: { authorization: 'Basic dXNlcjpwYXNz' },
		})
		expect(response.status).toBe(401)
		expect(await response.json()).toEqual({
			error: 'AuthenticationRequired',
			message: 'missing or invalid authorization header',
		})
	})
})
