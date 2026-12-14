import { describe, expect, test } from 'bun:test'
import type { VerificationResult } from './dns-verify'

// Runs only against a disposable local database, e.g.
// TEST_DATABASE_URL=postgres://postgres@127.0.0.1:55432/wisp_main_app_test NODE_ENV=test bun test transfers.pg
const enabled = Boolean(process.env.TEST_DATABASE_URL)

const HOSTS = { baseHost: 'wisp.place', sharedSitesHost: 'sites.wisp.place' }

describe.skipIf(!enabled)('transfers (postgres)', () => {
	const setup = async (verified: VerificationResult = { verified: true }) => {
		const { db, claimDomain, deleteWispDomain } = await import('./db')
		const { runDatabaseMigrations } = await import('./migrations')
		const { createSiteAddresses } = await import('./site-addresses')
		const { createTransfers } = await import('./transfers')
		await runDatabaseMigrations(db)
		const checks: Array<[string, string, string]> = []
		const transfers = createTransfers({
			sql: db,
			verifyCustomDomain: async (domain, did, id) => {
				checks.push([domain, did, id])
				return verified
			},
		})
		const addresses = createSiteAddresses({
			sql: db,
			publishInvalidation: async () => {},
			hosts: HOSTS,
			scheme: 'https',
		})
		const run = `${Date.now().toString(36)}${Math.random().toString(36).slice(2, 7)}`
		const alice = `did:plc:alice${run}`
		const bob = `did:plc:bob${run}`
		const carol = `did:plc:carol${run}`
		const claim = async (label: string, owner: string, createdAt = 10, sitesDefault = false) => {
			const domain = `${label}-${run}.wisp.place`
			await db`
				INSERT INTO domains (domain, did, rkey, created_at, sites_default)
				VALUES (${domain}, ${owner}, NULL, ${createdAt}, ${sitesDefault})
			`
			return domain
		}
		const cacheSite = (did: string, rkey: string) =>
			db`INSERT INTO site_cache (did, rkey, record_cid) VALUES (${did}, ${rkey}, 'bafytest')`
		const domain = (name: string) => ({ kind: 'domain' as const, domain: name })
		return {
			db,
			claimDomain,
			deleteWispDomain,
			transfers,
			addresses,
			checks,
			run,
			alice,
			bob,
			carol,
			claim,
			cacheSite,
			domain,
		}
	}

	test('a wisp subdomain moves with its offer, leaving both accounts a coherent default', async () => {
		const { db, transfers, addresses, alice, bob, claim, cacheSite, domain } = await setup()
		// Alice's default is the claim she gives away; her sites are pinned to it.
		const gift = await claim('gift', alice, 10, true)
		const kept = await claim('kept', alice, 20)
		await cacheSite(alice, 'blog')
		await addresses.setSiteAddress(alice, 'blog', gift)
		// Bob holds one claim, by age only.
		const bobs = await claim('bobs', bob, 30)

		const offer = await transfers.offer(alice, domain(gift), bob)
		expect(offer).toMatchObject({ subject: domain(gift), sender: alice, recipient: bob })
		expect(offer.expiresAt.getTime() - offer.createdAt.getTime()).toBe(7 * 24 * 60 * 60 * 1000)
		expect((await transfers.list(bob)).incoming).toHaveLength(1)
		expect((await transfers.list(alice)).outgoing).toHaveLength(1)

		expect(await transfers.accept(bob, domain(gift))).toEqual({
			kind: 'wispDomain',
			domain: gift,
			sender: alice,
			recipient: bob,
			siteRkey: null,
		})

		const [row] = await db`SELECT did, rkey, sites_default FROM domains WHERE domain = ${gift}`
		expect(row).toEqual({ did: bob, rkey: null, sites_default: false })
		// The sender's pins did not cascade over to the recipient.
		expect(await db`SELECT * FROM site_addresses WHERE domain = ${gift}`).toHaveLength(0)
		const aliceAccount = await addresses.read(alice)
		expect(addresses.defaultClaim(aliceAccount)).toBe(kept)
		expect(addresses.addressOf(aliceAccount, 'blog')?.domain).toBe(kept)
		// The arriving claim is the recipient's newest and not their default: nothing of Bob's moves.
		expect(addresses.defaultClaim(await addresses.read(bob))).toBe(bobs)
		expect(await db`SELECT 1 FROM domains WHERE did = ${bob} AND sites_default`).toHaveLength(0)
		expect(await transfers.list(bob)).toEqual({ incoming: [], outgoing: [] })
	})

	test('an account without other claims gets the arriving one as its only, and so default, address', async () => {
		const { transfers, addresses, alice, bob, claim, domain } = await setup()
		const gift = await claim('only', alice)
		await transfers.offer(alice, domain(gift), bob)
		await transfers.accept(bob, domain(gift))
		expect(addresses.defaultClaim(await addresses.read(bob))).toBe(gift)
		expect(addresses.defaultClaim(await addresses.read(alice))).toBeNull()
	})

	test('only the holder can offer, never to itself, and a new offer replaces the old one', async () => {
		const { transfers, alice, bob, carol, claim, domain } = await setup()
		const gift = await claim('gift', alice)
		await expect(transfers.offer(bob, domain(gift), carol)).rejects.toMatchObject({ code: 'not_found' })
		await expect(transfers.offer(alice, domain(gift), alice)).rejects.toMatchObject({ code: 'invalid_recipient' })
		await expect(transfers.offer(alice, domain(`nope-${gift}`), bob)).rejects.toMatchObject({ code: 'not_found' })

		await transfers.offer(alice, domain(gift), bob)
		await transfers.offer(alice, domain(gift), carol)
		await expect(transfers.accept(bob, domain(gift))).rejects.toMatchObject({ code: 'not_found' })
		expect((await transfers.list(bob)).incoming).toHaveLength(0)
		expect((await transfers.accept(carol, domain(gift))).recipient).toBe(carol)
	})

	test('expired offers cannot be accepted and are removed lazily', async () => {
		const { db, transfers, alice, bob, claim, domain } = await setup()
		const gift = await claim('gift', alice)
		await transfers.offer(alice, domain(gift), bob)
		await db`UPDATE transfers SET expires_at = NOW() - interval '1 second' WHERE subject = ${gift}`
		await expect(transfers.accept(bob, domain(gift))).rejects.toMatchObject({ code: 'not_found' })
		await expect(transfers.cancel(alice, domain(gift))).rejects.toMatchObject({ code: 'not_found' })

		await transfers.offer(alice, domain(gift), bob)
		await db`UPDATE transfers SET expires_at = NOW() - interval '1 second' WHERE subject = ${gift}`
		expect(await transfers.list(bob)).toEqual({ incoming: [], outgoing: [] })
		expect(await db`SELECT 1 FROM transfers WHERE subject = ${gift}`).toHaveLength(0)
		const [row] = await db`SELECT did FROM domains WHERE domain = ${gift}`
		expect(row.did).toBe(alice)
	})

	test('either party can cancel; anyone else cannot', async () => {
		const { transfers, alice, bob, carol, claim, domain } = await setup()
		const gift = await claim('gift', alice)
		await transfers.offer(alice, domain(gift), bob)
		await expect(transfers.cancel(carol, domain(gift))).rejects.toMatchObject({ code: 'not_found' })
		await transfers.cancel(bob, domain(gift))
		await expect(transfers.accept(bob, domain(gift))).rejects.toMatchObject({ code: 'not_found' })
		await transfers.offer(alice, domain(gift), bob)
		await transfers.cancel(alice, domain(gift))
		expect((await transfers.list(bob)).incoming).toHaveLength(0)
	})

	test('releasing a domain drops its offer, and an offer the sender no longer backs is not listed', async () => {
		const { db, transfers, deleteWispDomain, alice, bob, carol, claim, domain } = await setup()
		const released = await claim('released', alice)
		await transfers.offer(alice, domain(released), bob)
		expect(await deleteWispDomain(released, bob)).toBe(false)
		expect(await deleteWispDomain(released, alice)).toBe(true)
		expect(await db`SELECT 1 FROM transfers WHERE subject = ${released}`).toHaveLength(0)

		const moved = await claim('moved', alice)
		await transfers.offer(alice, domain(moved), bob)
		await db`UPDATE domains SET did = ${carol} WHERE domain = ${moved}`
		expect((await transfers.list(bob)).incoming).toHaveLength(0)
		await expect(transfers.accept(bob, domain(moved))).rejects.toMatchObject({ code: 'not_found' })
	})

	test('the recipient limit applies, supporters are exempt, and siteRkey must be cached', async () => {
		const { db, transfers, alice, bob, claim, cacheSite, domain } = await setup()
		for (const label of ['b1', 'b2', 'b3']) await claim(label, bob)
		const gift = await claim('gift', alice)
		await transfers.offer(alice, domain(gift), bob)
		await expect(transfers.accept(bob, domain(gift))).rejects.toMatchObject({ code: 'domain_limit_reached' })
		expect((await db`SELECT did FROM domains WHERE domain = ${gift}`)[0].did).toBe(alice)

		await db`INSERT INTO supporter (did) VALUES (${bob})`
		await expect(transfers.accept(bob, domain(gift), 'not-cached')).rejects.toMatchObject({ code: 'site_not_ready' })
		expect((await db`SELECT did FROM domains WHERE domain = ${gift}`)[0].did).toBe(alice)

		await cacheSite(bob, 'landing')
		await transfers.accept(bob, domain(gift), 'landing')
		expect((await db`SELECT did, rkey FROM domains WHERE domain = ${gift}`)[0]).toEqual({ did: bob, rkey: 'landing' })
	})

	test('two accepts racing move the domain once', async () => {
		const { db, transfers, alice, bob, claim, domain } = await setup()
		const gift = await claim('gift', alice)
		await transfers.offer(alice, domain(gift), bob)
		const results = await Promise.allSettled([transfers.accept(bob, domain(gift)), transfers.accept(bob, domain(gift))])
		expect(results.filter((result) => result.status === 'fulfilled')).toHaveLength(1)
		const rejected = results.find((result) => result.status === 'rejected')
		expect(rejected?.status === 'rejected' && rejected.reason.code).toBe('not_found')
		expect((await db`SELECT did FROM domains WHERE domain = ${gift}`)[0].did).toBe(bob)
	})

	test('an accept racing the sender releasing the domain lets exactly one of them win', async () => {
		const { db, transfers, deleteWispDomain, alice, bob, claim, domain } = await setup()
		for (let round = 0; round < 25; round++) {
			const gift = await claim(`race${round}`, alice)
			await transfers.offer(alice, domain(gift), bob)
			const [accepted, released] = await Promise.allSettled([
				transfers.accept(bob, domain(gift)),
				deleteWispDomain(gift, alice),
			])
			const rows = await db`SELECT did FROM domains WHERE domain = ${gift}`
			if (accepted.status === 'fulfilled') {
				expect(released).toEqual({ status: 'fulfilled', value: false })
				expect(rows).toEqual([{ did: bob }])
			} else {
				expect(accepted.reason.code).toBe('not_found')
				expect(released).toEqual({ status: 'fulfilled', value: true })
				expect(rows).toHaveLength(0)
			}
		}
	})

	test('an accept racing the sender deleting a private site lets exactly one of them win', async () => {
		const { db, transfers, alice, bob, run } = await setup()
		const { createPrivateSitesRepository } = await import('./private-sites-repository')
		const repository = createPrivateSitesRepository(db)
		for (let round = 0; round < 10; round++) {
			const siteId = `pr${round}${run}`
			await db`INSERT INTO private_sites (site_id, owner_did, name, state) VALUES (${siteId}, ${alice}, 'notes', 'ready')`
			await transfers.offer(alice, { kind: 'privateSite', siteId }, bob)
			const [accepted, claimed] = await Promise.allSettled([
				transfers.accept(bob, { kind: 'privateSite', siteId }),
				repository.claimPrivateSiteDeletionForOwner(siteId, alice),
			])
			const [row] = await db`SELECT owner_did, state FROM private_sites WHERE site_id = ${siteId}`
			if (accepted.status === 'fulfilled') {
				expect(claimed).toEqual({ status: 'fulfilled', value: null })
				expect(row).toEqual({ owner_did: bob, state: 'ready' })
			} else {
				expect(accepted.reason.code).toBe('not_found')
				expect(row).toEqual({ owner_did: alice, state: 'deleting' })
			}
		}
	})

	test("an accept racing a claim for the recipient's last free slot admits only one", async () => {
		const { db, transfers, claimDomain, alice, bob, run, claim, domain } = await setup()
		for (const label of ['b1', 'b2']) await claim(label, bob)
		const gift = await claim('gift', alice)
		await transfers.offer(alice, domain(gift), bob)
		const results = await Promise.allSettled([transfers.accept(bob, domain(gift)), claimDomain(bob, `fresh-${run}`)])
		expect(results.filter((result) => result.status === 'fulfilled')).toHaveLength(1)
		const reason = results.flatMap((result) => (result.status === 'rejected' ? [result.reason] : []))[0]
		expect(reason.code ?? reason.message).toMatch(/domain_limit_reached/)
		expect((await db`SELECT count(*)::int AS count FROM domains WHERE did = ${bob}`)[0].count).toBe(3)
	})

	describe('custom domains', () => {
		const customDomain = async (db: Awaited<ReturnType<typeof setup>>['db'], owner: string, run: string) => {
			const name = `shop-${run}.example.com`
			const id = run.padEnd(16, '0').slice(0, 16)
			await db`
				INSERT INTO custom_domains (id, domain, did, rkey, verified, created_at, verify_failures, verify_lost)
				VALUES (${id}, ${name}, ${owner}, NULL, true, 1, 2, true)
			`
			return { name, id }
		}

		test('moves only when DNS already names the recipient, keeping its id', async () => {
			const proven = await setup({ verified: true, warning: 'two TXT records' })
			const { db, transfers, checks, alice, bob, run, domain } = proven
			const shop = await customDomain(db, alice, run)
			await transfers.offer(alice, domain(shop.name), bob)
			expect(await transfers.accept(bob, domain(shop.name))).toMatchObject({ kind: 'customDomain', id: shop.id })
			expect(checks).toEqual([[shop.name, bob, shop.id]])
			const [row] = await db`
				SELECT id, did, verified, verify_failures, verify_lost, verify_warning FROM custom_domains WHERE domain = ${shop.name}
			`
			expect(row).toEqual({
				id: shop.id,
				did: bob,
				verified: true,
				verify_failures: 0,
				verify_lost: false,
				verify_warning: 'two TXT records',
			})
		})

		test('refuses with the TXT record to add while DNS names only the sender', async () => {
			const { db, transfers, alice, bob, run, domain } = await setup({ verified: false, error: 'mismatch' })
			const shop = await customDomain(db, alice, run)
			await transfers.offer(alice, domain(shop.name), bob)
			const refusal = await transfers.accept(bob, domain(shop.name)).catch((err) => err)
			expect(refusal.code).toBe('ownership_not_proven')
			expect(refusal.message).toContain(`_wisp.${shop.name}`)
			expect(refusal.message).toContain(bob)
			expect((await db`SELECT did FROM custom_domains WHERE domain = ${shop.name}`)[0].did).toBe(alice)
			expect((await transfers.list(bob)).incoming).toHaveLength(1)
		})
	})

	test('a private site changes owner; share links survive, the old owner grants do not', async () => {
		const { db, transfers, alice, bob, run } = await setup()
		const siteId = `ps${run}`
		await db`INSERT INTO private_sites (site_id, owner_did, name, state) VALUES (${siteId}, ${alice}, 'notes', 'ready')`
		await db`
			INSERT INTO private_site_shares (share_id, site_id, token_hash, token_prefix)
			VALUES (${`${siteId}-share`}, ${siteId}, ${`${siteId}-hash`}, 'p')
		`
		await db`
			INSERT INTO private_site_handoffs (handoff_id, secret_hash, site_id, owner_did, expires_at)
			VALUES (${`${siteId}-handoff`}, ${`${siteId}-hh`}, ${siteId}, ${alice}, NOW() + interval '5 minutes')
		`
		await db`
			INSERT INTO private_site_sessions (session_id, secret_hash, site_id, kind, owner_did, expires_at)
			VALUES (${`${siteId}-session`}, ${`${siteId}-sh`}, ${siteId}, 'owner', ${alice}, NOW() + interval '1 day')
		`
		const subject = { kind: 'privateSite' as const, siteId }
		await transfers.offer(alice, subject, bob)
		await transfers.accept(bob, subject)

		expect((await db`SELECT owner_did FROM private_sites WHERE site_id = ${siteId}`)[0].owner_did).toBe(bob)
		expect(await db`SELECT 1 FROM private_site_shares WHERE site_id = ${siteId}`).toHaveLength(1)
		expect(await db`SELECT 1 FROM private_site_handoffs WHERE site_id = ${siteId}`).toHaveLength(0)
		expect(await db`SELECT 1 FROM private_site_sessions WHERE site_id = ${siteId}`).toHaveLength(0)
	})

	test('deleting a private site drops its offer', async () => {
		const { db, transfers, alice, bob, run } = await setup()
		const { createPrivateSitesRepository } = await import('./private-sites-repository')
		const repository = createPrivateSitesRepository(db)
		const siteId = `pd${run}`
		await db`INSERT INTO private_sites (site_id, owner_did, name, state) VALUES (${siteId}, ${alice}, 'notes', 'ready')`
		await transfers.offer(alice, { kind: 'privateSite', siteId }, bob)
		await repository.claimPrivateSiteDeletionForOwner(siteId, alice)
		await expect(transfers.accept(bob, { kind: 'privateSite', siteId })).rejects.toMatchObject({ code: 'not_found' })
		expect(await repository.finalizePrivateSiteDeletion(siteId)).toBe(true)
		expect(await db`SELECT 1 FROM transfers WHERE subject = ${siteId}`).toHaveLength(0)
	})
})
