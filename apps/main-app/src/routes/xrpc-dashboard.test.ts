import { describe, expect, test } from 'bun:test'
import { privateSiteUrl } from '../lib/private-site-origin'
import { PublicRepoUnavailableError } from '../lib/public-site-records'
import { TransferError, type Transfers } from '../lib/transfers'
import { createXrpcRoutes } from './xrpc'
import { bearer, CALLER, call, deps, jwt, OTHER, PrivateSiteError, signedCall, signedPost } from './xrpc-test-kit'

// The methods the browser dashboard needs from wisp, each through a real Request.

const json = async (response: Response) => ({ status: response.status, body: await response.json() })
const anonymous = (nsid: string, init: RequestInit = {}) => call(deps(), `/xrpc/${nsid}`, init)
const AUTH_REQUIRED = { status: 401, body: { error: 'AuthenticationRequired', message: 'authentication required' } }

const site = {
	did: CALLER,
	rkey: 'blog',
	display_name: 'blog',
	record_cid: 'bafyreib2rxk3rh6kzwq',
	created_at: 1_700_000_000,
	updated_at: 1_700_000_000,
	domains: [],
}

describe('site.getList', () => {
	test('fresh reads the primary and flags sites the host gave up on', async () => {
		const routeDeps = deps({
			getSitesWithDomainsForDid: async () => [site, { ...site, rkey: 'docs', display_name: 'docs' }],
			connectSiteFenceReader: async () => ({ send: async () => [null, '1'] }),
		})
		const { status, body } = await json(
			await signedCall(routeDeps, 'place.wisp.v2.site.getList', { query: 'fresh=true' }),
		)
		expect(status).toBe(200)
		expect(body.sites.map((entry: { siteRkey: string; recordCid: string; needsAttention?: boolean }) => entry)).toEqual(
			[
				expect.objectContaining({ siteRkey: 'blog', recordCid: site.record_cid }),
				expect.objectContaining({ siteRkey: 'docs', recordCid: site.record_cid, needsAttention: true }),
			],
		)
		expect(body.sites[0].needsAttention).toBeUndefined()
	})

	test('without fresh it reads the replica', async () => {
		const routeDeps = deps({
			eventualRead: { ...deps().eventualRead, getSitesWithDomainsForDid: async () => [site] },
		})
		const { status, body } = await json(await signedCall(routeDeps, 'place.wisp.v2.site.getList'))
		expect(status).toBe(200)
		expect(body.sites).toHaveLength(1)
	})
})

describe('domain.getList', () => {
	test('fresh reads the primary and gives custom domains their DNS instructions', async () => {
		const routeDeps = deps({
			getDomainsForDid: async () => ({
				wispDomains: [],
				customDomains: [
					{
						id: 'abcdef0123456789',
						domain: 'shop.example.com',
						verified: false,
						rkey: null,
						created_at: 1_700_000_000,
						last_verified_at: null,
						verify_warning: 'Multiple TXT records found',
					},
				],
			}),
		})
		const { status, body } = await json(
			await signedCall(routeDeps, 'place.wisp.v2.domain.getList', { query: 'fresh=true' }),
		)
		expect(status).toBe(200)
		expect(body.domains).toEqual([
			{
				domain: 'shop.example.com',
				kind: 'custom',
				status: 'pendingVerification',
				verified: false,
				createdAt: '2023-11-14T22:13:20.000Z',
				warning: 'Multiple TXT records found',
				challengeId: 'abcdef0123456789',
				txtName: '_wisp.shop.example.com',
				txtValue: CALLER,
				cnameTarget: 'abcdef0123456789.dns.wisp.place',
			},
		])
	})
})

describe('domain.removeSite', () => {
	const registered =
		(type: 'wisp' | 'custom', did = CALLER) =>
		async (domain: string) => ({
			registered: true as const,
			type,
			domain,
			did,
			rkey: 'blog',
			verified: true,
		})

	test('unmaps an owned wisp subdomain', async () => {
		const unmapped: unknown[] = []
		const routeDeps = deps({
			isDomainRegistered: registered('wisp') as never,
			updateWispDomainSite: async (...args: unknown[]) => {
				unmapped.push(args)
				return true
			},
		})
		const response = await signedCall(routeDeps, 'place.wisp.v2.domain.removeSite', {
			input: { domain: 'Bunny.wisp.place' },
		})
		expect(await json(response)).toEqual({
			status: 200,
			body: { domain: 'bunny.wisp.place', kind: 'wisp', status: 'verified', mapped: false },
		})
		expect(unmapped).toEqual([['bunny.wisp.place', null, CALLER]])
	})

	test('unmaps an owned custom domain and reports its verification', async () => {
		const routeDeps = deps({
			isDomainRegistered: registered('custom') as never,
			getCustomDomainInfo: async () => ({ id: 'abcdef0123456789', did: CALLER, verified: false }),
			updateCustomDomainRkey: async () => ({ id: 'abcdef0123456789', verified: false }),
		})
		const response = await signedCall(routeDeps, 'place.wisp.v2.domain.removeSite', {
			input: { domain: 'shop.example.com' },
		})
		expect(await json(response)).toEqual({
			status: 200,
			body: { domain: 'shop.example.com', kind: 'custom', status: 'pendingVerification', mapped: false },
		})
	})

	test("refuses someone else's domain, a lost race and a blank domain", async () => {
		const theirs = deps({ isDomainRegistered: registered('wisp', OTHER) as never })
		const notOwned = await signedCall(theirs, 'place.wisp.v2.domain.removeSite', { input: { domain: 'x.wisp.place' } })
		expect(await json(notOwned)).toEqual({ status: 404, body: { error: 'NotFound', message: 'domain not found' } })

		const moved = deps({ isDomainRegistered: registered('wisp') as never, updateWispDomainSite: async () => false })
		const lost = await signedCall(moved, 'place.wisp.v2.domain.removeSite', { input: { domain: 'x.wisp.place' } })
		expect((await json(lost)).status).toBe(404)

		const blank = await signedCall(deps(), 'place.wisp.v2.domain.removeSite', { input: { domain: '   ' } })
		expect(await json(blank)).toEqual({ status: 400, body: { error: 'InvalidDomain', message: 'domain is required' } })
	})

	test('needs authentication', async () => {
		const response = await anonymous('place.wisp.v2.domain.removeSite', {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ domain: 'x.wisp.place' }),
		})
		expect(await json(response)).toEqual(AUTH_REQUIRED)
	})
})

describe('site.sync', () => {
	test('syncs the caller once per cooldown', async () => {
		const synced: string[] = []
		// The cooldown lives in the router, so every call goes to the same one.
		const routes = createXrpcRoutes(
			deps({
				syncSitesFromPublicRepo: async (did: string) => {
					synced.push(did)
					return { found: 2, queued: 1 }
				},
			}),
		)
		const sync = async () =>
			json(
				await routes.handle(
					new Request('http://localhost/xrpc/place.wisp.v2.site.sync', {
						method: 'POST',
						headers: bearer(await jwt('place.wisp.v2.site.sync')),
					}),
				),
			)
		expect(await sync()).toEqual({ status: 200, body: { found: 2, queued: 1 } })
		const again = await sync()
		expect(again.status).toBe(429)
		expect(again.body.error).toBe('RateLimitExceeded')
		expect(synced).toEqual([CALLER])
	})

	test('reports a PDS it cannot reach as UpstreamFailure', async () => {
		const routeDeps = deps({
			syncSitesFromPublicRepo: async () => {
				throw new PublicRepoUnavailableError('your PDS did not answer the record listing')
			},
		})
		expect(await json(await signedPost(routeDeps, 'place.wisp.v2.site.sync'))).toEqual({
			status: 502,
			body: { error: 'UpstreamFailure', message: 'your PDS did not answer the record listing' },
		})
	})

	test('needs authentication', async () => {
		expect(await json(await anonymous('place.wisp.v2.site.sync', { method: 'POST' }))).toEqual(AUTH_REQUIRED)
	})
})

describe('site.delete', () => {
	test('drops the pin of a site wisp never listed', async () => {
		const forgotten: string[] = []
		const routeDeps = deps({
			getSitesByDid: async () => [],
			siteAddresses: {
				...deps().siteAddresses,
				forgetSite: async (did, rkey) => {
					forgotten.push(`${did}/${rkey}`)
				},
			},
		})
		const response = await signedCall(routeDeps, 'place.wisp.v2.site.delete', { input: { siteRkey: 'just-deployed' } })
		expect(response.status).toBe(404)
		expect(forgotten).toEqual([`${CALLER}/just-deployed`])
	})
})

describe('domain.getStatus', () => {
	const unclaimed = deps({
		eventualRead: {
			...deps().eventualRead,
			getDomainStatus: async () => ({ registration: { registered: false as const }, customDomain: null }),
		},
	})
	const status = (domain: string) => call(unclaimed, `/xrpc/place.wisp.v2.domain.getStatus?domain=${domain}`)

	test.each([
		'www.wisp.place',
		'ab.wisp.place',
		'foo--bar.wisp.place',
		'bad_name.wisp.place',
	])('%s, a name nobody may claim, is invalid rather than unclaimed', async (domain) => {
		const answer = await json(await status(domain))
		expect(answer.status).toBe(400)
		expect((answer.body as { error: string }).error).toBe('InvalidDomain')
	})

	test('a free name and a custom domain are unclaimed', async () => {
		for (const domain of ['bunny.wisp.place', 'bunny.example'])
			expect(await json(await status(domain))).toEqual({ status: 200, body: { domain, status: 'unclaimed' } })
	})
})

describe('account.getStatus', () => {
	test('reports the limits, with no subdomain limit for supporters', async () => {
		const free = await json(
			await signedCall(deps({ isSupporter: async () => false }), 'place.wisp.v2.account.getStatus'),
		)
		expect(free).toEqual({
			status: 200,
			body: {
				did: CALLER,
				supporter: false,
				limits: {
					siteBytes: 300 * 1024 * 1024,
					fileBytes: 200 * 1024 * 1024,
					fileCount: 1000,
					privateSiteBytes: 100 * 1024 * 1024,
					privateSiteFileCount: 500,
					wispSubdomains: 3,
				},
			},
		})
		const supporter = await json(
			await signedCall(deps({ isSupporter: async () => true }), 'place.wisp.v2.account.getStatus'),
		)
		expect(supporter.body.supporter).toBe(true)
		expect(supporter.body.limits.siteBytes).toBe(700 * 1024 * 1024)
		expect(supporter.body.limits).not.toHaveProperty('wispSubdomains')
	})

	test('needs authentication', async () => {
		expect(await json(await anonymous('place.wisp.v2.account.getStatus'))).toEqual(AUTH_REQUIRED)
	})
})

describe('private sites', () => {
	const privateSites = (overrides: object) => ({ ...deps().privateSites, ...overrides })

	test('open answers the owner handoff link', async () => {
		const routeDeps = deps({
			privateSites: privateSites({
				openOwnedPrivateSite: async (siteId: string, did: string) =>
					`https://${siteId}.priv.wisp.place/__wisp/grant?h=secret&owner=${did}`,
			}),
		})
		const response = await signedCall(routeDeps, 'place.wisp.v2.privateSite.open', { input: { siteId: '3kprivate' } })
		expect(await json(response)).toEqual({
			status: 200,
			body: { url: `https://3kprivate.priv.wisp.place/__wisp/grant?h=secret&owner=${CALLER}` },
		})
	})

	test("open refuses a site that is not the caller's", async () => {
		const routeDeps = deps({
			privateSites: privateSites({
				openOwnedPrivateSite: async () => {
					throw new PrivateSiteError('private site not found', 'notFound')
				},
			}),
		})
		const response = await signedCall(routeDeps, 'place.wisp.v2.privateSite.open', { input: { siteId: '3kprivate' } })
		expect(await json(response)).toEqual({
			status: 404,
			body: { error: 'NotFound', message: 'private site not found' },
		})
	})

	test('open needs authentication', async () => {
		const response = await anonymous('place.wisp.v2.privateSite.open', {
			method: 'POST',
			headers: { 'content-type': 'application/json' },
			body: JSON.stringify({ siteId: '3kprivate' }),
		})
		expect(await json(response)).toEqual(AUTH_REQUIRED)
	})

	test('list carries each site url and listShares each audience', async () => {
		const created = new Date('2026-01-01T00:00:00.000Z')
		const routeDeps = deps({
			privateSites: privateSites({
				listOwnedPrivateSites: async () => [
					{ siteId: '3kprivate', name: 'notes', fileCount: 1, totalBytes: 5, expiresAt: null, createdAt: created },
				],
				listShares: async () => [],
				requireOwnedSite: async () => ({}),
				listSiteShares: async () => [
					{
						shareId: 's1',
						tokenPrefix: 'p',
						label: null,
						audienceDid: OTHER,
						expiresAt: null,
						revokedAt: null,
						createdAt: created,
						lastUsedAt: null,
					},
				],
			}),
		})
		const list = await json(await signedCall(routeDeps, 'place.wisp.v2.privateSite.list'))
		expect(list.body.sites[0].url).toBe(privateSiteUrl('3kprivate'))
		const shares = await json(
			await signedCall(routeDeps, 'place.wisp.v2.privateSite.listShares', { query: 'siteId=3kprivate' }),
		)
		expect(shares.body.shares[0]).toMatchObject({ shareId: 's1', audienceDid: OTHER, status: 'active' })
	})
})

describe('webhook.listDeliveries', () => {
	const row = {
		rkey: '3kwebhook',
		url: 'https://hooks.example/wisp',
		event_kind: 'create',
		event_did: CALLER,
		event_collection: 'place.wisp.fs',
		event_rkey: 'blog',
		cid: null,
		status: 'delivered',
		delivered_at: new Date('2026-01-01T00:00:00.000Z') as unknown as string,
	}

	test('lists the caller deliveries from the primary, bounded by limit', async () => {
		const asked: unknown[] = []
		const routeDeps = deps({
			getWebhookEventHistory: async (did: string, limit?: number) => {
				asked.push([did, limit])
				return [row]
			},
		})
		const response = await signedCall(routeDeps, 'place.wisp.v2.webhook.listDeliveries', { query: 'limit=5' })
		expect(await json(response)).toEqual({
			status: 200,
			body: {
				deliveries: [
					{
						rkey: '3kwebhook',
						url: 'https://hooks.example/wisp',
						eventKind: 'create',
						eventDid: CALLER,
						eventCollection: 'place.wisp.fs',
						eventRkey: 'blog',
						status: 'delivered',
						deliveredAt: '2026-01-01T00:00:00.000Z',
					},
				],
			},
		})
		await signedCall(routeDeps, 'place.wisp.v2.webhook.listDeliveries')
		expect(asked).toEqual([
			[CALLER, 5],
			[CALLER, 100],
		])
		const tooMany = await signedCall(routeDeps, 'place.wisp.v2.webhook.listDeliveries', { query: 'limit=101' })
		expect(tooMany.status).toBe(400)
	})

	test('needs authentication', async () => {
		expect(await json(await anonymous('place.wisp.v2.webhook.listDeliveries'))).toEqual(AUTH_REQUIRED)
	})
})

describe('transfers', () => {
	const DOMAIN = { $type: 'place.wisp.v2.transfer.defs#domainSubject', domain: 'gift.wisp.place' }
	const SITE = { $type: 'place.wisp.v2.transfer.defs#privateSiteSubject', siteId: '3kprivate' }
	const created = new Date('2026-01-01T00:00:00.000Z')
	const expires = new Date('2026-01-08T00:00:00.000Z')
	const transfers = (overrides: Partial<Transfers>): Transfers => ({ ...deps().transfers, ...overrides })
	const refusing = (code: TransferError['code'], message: string) => async () => {
		throw new TransferError(code, message)
	}

	test('offer answers the offer view', async () => {
		const routeDeps = deps({
			transfers: transfers({
				offer: async (sender, subject, recipient) => ({
					subject,
					sender,
					recipient,
					createdAt: created,
					expiresAt: expires,
				}),
			}),
		})
		const response = await signedCall(routeDeps, 'place.wisp.v2.transfer.offer', {
			input: { subject: { ...DOMAIN, domain: 'Gift.wisp.place.' }, recipient: OTHER },
		})
		expect(await json(response)).toEqual({
			status: 200,
			body: {
				subject: DOMAIN,
				sender: CALLER,
				recipient: OTHER,
				createdAt: created.toISOString(),
				expiresAt: expires.toISOString(),
			},
		})
	})

	test('offer refuses a subject the caller does not hold, and itself as recipient', async () => {
		const notHeld = deps({ transfers: transfers({ offer: refusing('not_found', 'domain not found') }) })
		const response = await signedCall(notHeld, 'place.wisp.v2.transfer.offer', {
			input: { subject: DOMAIN, recipient: OTHER },
		})
		expect(await json(response)).toEqual({ status: 404, body: { error: 'NotFound', message: 'domain not found' } })

		const self = deps({
			transfers: transfers({ offer: refusing('invalid_recipient', 'you cannot offer something to yourself') }),
		})
		const selfResponse = await signedCall(self, 'place.wisp.v2.transfer.offer', {
			input: { subject: DOMAIN, recipient: CALLER },
		})
		expect(await json(selfResponse)).toEqual({
			status: 400,
			body: { error: 'InvalidRequest', message: 'you cannot offer something to yourself' },
		})
	})

	test('offer rejects a subject without its union $type', async () => {
		const response = await signedCall(deps(), 'place.wisp.v2.transfer.offer', {
			input: { subject: { domain: 'gift.wisp.place' }, recipient: OTHER },
		})
		expect(response.status).toBe(400)
	})

	test('accept moves a wisp subdomain and tells hosting about both accounts', async () => {
		const published: string[] = []
		const waited: unknown[] = []
		const routeDeps = deps({
			waitForSiteCache: async (did: string, rkey: string) => {
				waited.push([did, rkey])
				return true
			},
			publishAddressesInvalidation: async (did: string) => {
				published.push(did)
			},
			transfers: transfers({
				accept: async (recipient, subject, siteRkey) => ({
					kind: 'wispDomain',
					domain: subject.kind === 'domain' ? subject.domain : '',
					sender: OTHER,
					recipient,
					siteRkey: siteRkey ?? null,
				}),
			}),
		})
		const response = await signedCall(routeDeps, 'place.wisp.v2.transfer.accept', {
			input: { subject: DOMAIN, siteRkey: 'blog' },
		})
		expect(await json(response)).toEqual({ status: 200, body: { subject: DOMAIN, sender: OTHER, siteRkey: 'blog' } })
		expect(waited).toEqual([[CALLER, 'blog']])
		expect(published).toEqual([OTHER, CALLER])
	})

	test('accept answers each refusal with its own error', async () => {
		const cases = [
			['not_found', 404, 'NotFound'],
			['domain_limit_reached', 400, 'DomainLimitReached'],
			['site_not_ready', 503, 'SiteNotReady'],
			['ownership_not_proven', 400, 'OwnershipNotProven'],
		] as const
		for (const [code, status, error] of cases) {
			const routeDeps = deps({ transfers: transfers({ accept: refusing(code, `refused: ${code}`) }) })
			const response = await signedCall(routeDeps, 'place.wisp.v2.transfer.accept', { input: { subject: DOMAIN } })
			expect(await json(response)).toEqual({ status, body: { error, message: `refused: ${code}` } })
		}
	})

	test('accept waits for the named site, and refuses siteRkey for a private site', async () => {
		const notCached = deps({ waitForSiteCache: async () => false })
		const response = await signedCall(notCached, 'place.wisp.v2.transfer.accept', {
			input: { subject: DOMAIN, siteRkey: 'blog' },
		})
		expect((await json(response)).body.error).toBe('SiteNotReady')

		const privateSite = await signedCall(deps(), 'place.wisp.v2.transfer.accept', {
			input: { subject: SITE, siteRkey: 'blog' },
		})
		expect(await json(privateSite)).toEqual({
			status: 400,
			body: { error: 'InvalidRequest', message: 'siteRkey applies to domains only' },
		})
	})

	test('cancel and list', async () => {
		const offer = { subject: { kind: 'privateSite' as const, siteId: '3kprivate' }, sender: OTHER, recipient: CALLER }
		const routeDeps = deps({
			transfers: transfers({
				cancel: async () => {},
				list: async () => ({ incoming: [{ ...offer, createdAt: created, expiresAt: expires }], outgoing: [] }),
			}),
		})
		const cancelled = await signedCall(routeDeps, 'place.wisp.v2.transfer.cancel', { input: { subject: SITE } })
		expect(await json(cancelled)).toEqual({ status: 200, body: { subject: SITE, cancelled: true } })
		const listed = await json(await signedCall(routeDeps, 'place.wisp.v2.transfer.list'))
		expect(listed).toEqual({
			status: 200,
			body: {
				incoming: [
					{
						subject: SITE,
						sender: OTHER,
						recipient: CALLER,
						createdAt: created.toISOString(),
						expiresAt: expires.toISOString(),
					},
				],
				outgoing: [],
			},
		})
		const missing = deps({ transfers: transfers({ cancel: refusing('not_found', 'no such offer') }) })
		const response = await signedCall(missing, 'place.wisp.v2.transfer.cancel', { input: { subject: SITE } })
		expect(await json(response)).toEqual({ status: 404, body: { error: 'NotFound', message: 'no such offer' } })
	})

	test('every transfer method needs authentication', async () => {
		for (const nsid of [
			'place.wisp.v2.transfer.offer',
			'place.wisp.v2.transfer.accept',
			'place.wisp.v2.transfer.cancel',
		]) {
			const response = await anonymous(nsid, {
				method: 'POST',
				headers: { 'content-type': 'application/json' },
				body: JSON.stringify({ subject: DOMAIN, recipient: OTHER }),
			})
			expect(await json(response)).toEqual(AUTH_REQUIRED)
		}
		expect(await json(await anonymous('place.wisp.v2.transfer.list'))).toEqual(AUTH_REQUIRED)
	})
})

test('a second account signs its own calls', async () => {
	const routeDeps = deps({ isSupporter: async () => false })
	const response = await signedCall(routeDeps, 'place.wisp.v2.account.getStatus', { issuer: OTHER })
	expect((await json(response)).body.did).toBe(OTHER)
})
