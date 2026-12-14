import { describe, expect, test } from 'bun:test'
import { MARQUE_DOMAIN_COLLECTION, type MarqueEntry } from '@wispplace/atproto-utils/marque-dns'
import { MARQUE_DNS_COLLECTION } from '@wispplace/constants/oauth-scopes'
import { ok } from '../api/clients'
import type { CustomDomain } from '../model/domains'
import { marquePorts, marqueStatusFor, setUpMarque } from './marque'
import { ANA, createWorld, type Tamper } from './test-world'

const NS = ['ns1.marque.at', 'ns2.marque.at']
const TARGET = 'abc123.dns.wisp.place'

const blog: CustomDomain = {
	kind: 'custom',
	did: ANA,
	domain: 'blog.fable.pet',
	id: 'abc123',
	rkey: null,
	verified: false,
	txt: { name: '_wisp.blog.fable.pet', value: ANA },
	cnameTarget: TARGET,
}

const MX: MarqueEntry = { name: '@', recordType: 'MX', value: 'mail.fable.pet', ttl: 300, priority: 10 }

/** An account that registered fable.pet through marque, with `records` in its zone. */
async function withZone(records: MarqueEntry[], tamper?: Tamper) {
	const world = createWorld(tamper ? { tamper: { [ANA]: tamper } } : {})
	const put = (collection: string, record: Record<string, unknown>) =>
		ok(
			world.ana.pds.post('com.atproto.repo.putRecord', {
				input: { repo: ANA, collection: collection as `${string}.${string}.${string}`, rkey: 'fable.pet', record },
			}),
		)
	await put(MARQUE_DOMAIN_COLLECTION, { $type: MARQUE_DOMAIN_COLLECTION, domain: 'fable.pet', nameServers: NS })
	await put(MARQUE_DNS_COLLECTION, { $type: MARQUE_DNS_COLLECTION, records })
	const zone = () =>
		world.state.repos.get(ANA)?.get(MARQUE_DNS_COLLECTION)?.get('fable.pet')?.value.records as MarqueEntry[]
	return { world, zone, ports: (live: string[] = NS) => marquePorts(world.ana, async () => live) }
}

describe('marque dns setup from the browser', () => {
	test('adds both records to the zone and leaves the rest of it alone', async () => {
		const { ports, zone } = await withZone([MX])
		expect(await marqueStatusFor(ports(), blog)).toEqual({
			managed: true,
			apex: 'fable.pet',
			state: 'ready',
			conflicts: [],
		})
		expect(await setUpMarque(ports(), blog, false)).toEqual({ state: 'done' })
		expect(zone()).toEqual([
			MX,
			{ name: 'blog', recordType: 'CNAME', value: TARGET, ttl: 300 },
			{ name: '_wisp.blog', recordType: 'TXT', value: ANA, ttl: 300 },
		])
		expect(await marqueStatusFor(ports(), blog)).toMatchObject({ state: 'done' })
	})

	test('a record already at the name stops it, until told to replace exactly that one', async () => {
		const parked: MarqueEntry = { name: 'blog', recordType: 'A', value: '203.0.113.7', ttl: 300 }
		const { ports, zone } = await withZone([MX, parked])
		expect(await marqueStatusFor(ports(), blog)).toMatchObject({ state: 'conflict', conflicts: [parked] })
		expect(await setUpMarque(ports(), blog, false)).toEqual({ state: 'conflict', conflicts: [parked] })
		expect(zone()).toEqual([MX, parked])

		expect(await setUpMarque(ports(), blog, true)).toEqual({ state: 'done' })
		expect(zone()).toContainEqual(MX)
		expect(zone()).not.toContainEqual(parked)
	})

	test('a domain that no longer delegates to marque is left to the person', async () => {
		const { ports, zone } = await withZone([MX])
		const elsewhere = ports(['ns1.other-dns.example'])
		expect(await marqueStatusFor(elsewhere, blog)).toEqual({ managed: false })
		expect(await setUpMarque(elsewhere, blog, false)).toEqual({ state: 'unmanaged' })
		expect(await marqueStatusFor(ports([]), blog)).toEqual({ managed: false })
		expect(zone()).toEqual([MX])
	})

	test('a domain marque never registered for this account is not managed', async () => {
		const { ports } = await withZone([MX])
		expect(await marqueStatusFor(ports(), { ...blog, domain: 'blog.example.com' })).toEqual({ managed: false })
	})

	test('a zone edited between reading and writing is read again, not overwritten', async () => {
		const added: MarqueEntry = { name: 'shop', recordType: 'CNAME', value: 'shops.example', ttl: 300 }
		// Someone edits the zone in marque's own dashboard just before our first write lands.
		let edit: (() => void) | undefined
		const racing: Tamper = async (pathname, pass) => {
			if (pathname.includes('putRecord')) {
				edit?.()
				edit = undefined
			}
			return pass()
		}
		const setup = await withZone([MX], racing)
		let raced = false
		edit = () => {
			raced = true
			setup.world.state.repos
				.get(ANA)
				?.get(MARQUE_DNS_COLLECTION)
				?.set('fable.pet', { cid: 'bafyedited', value: { $type: MARQUE_DNS_COLLECTION, records: [MX, added] } })
		}
		expect(await setUpMarque(setup.ports(), blog, false)).toEqual({ state: 'done' })
		expect(raced).toBe(true)
		expect(setup.zone()).toEqual([
			MX,
			added,
			{ name: 'blog', recordType: 'CNAME', value: TARGET, ttl: 300 },
			{ name: '_wisp.blog', recordType: 'TXT', value: ANA, ttl: 300 },
		])
	})
})
