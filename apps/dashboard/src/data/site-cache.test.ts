import { describe, expect, test } from 'bun:test'
import { QueryObserver } from '@tanstack/react-query'
import { ANA, createWorld, NEKO, privateSite, publicSite } from '../engines/test-world'
import type { Site } from '../model/sites'
import { keys } from './query'
import { createBrowserQueryClient } from './site-cache'
import { sitesQuery } from './sites'

function browser() {
	const values = new Map<string, string>()
	const localStorage = {
		get length() {
			return values.size
		},
		key: (index: number) => [...values.keys()][index] ?? null,
		getItem: (key: string) => values.get(key) ?? null,
		setItem: (key: string, value: string) => values.set(key, value),
		removeItem: (key: string) => values.delete(key),
	}
	return { values, localStorage }
}

const blog = publicSite(ANA, 'blog')
const zine = publicSite(NEKO, 'zine')

describe('site lists across visits', () => {
	test('shows the previous list at once and shares one refresh with the PDS check', async () => {
		const page = browser()
		let reads = 0
		const { network, ana } = createWorld({
			tamper: {
				[ANA]: (path, pass) => {
					if (path.includes('site.getList')) reads++
					return pass()
				},
			},
		})
		const visit = () => createBrowserQueryClient(network.sessions.accounts, page)
		visit().setQueryData(keys.sites(ANA), [blog])
		await network.seedSite(ANA, 'new', 12)
		const client = visit()
		const query = sitesQuery(client, ana)
		const observer = new QueryObserver(client, query)
		expect(observer.getCurrentResult()).toMatchObject({ data: [blog], isStale: true })
		const stop = observer.subscribe(() => {})
		const stopOther = new QueryObserver(client, query).subscribe(() => {})
		expect(observer.getCurrentResult().isRefetching).toBe(true)
		const fresh = await client.fetchQuery(query)
		expect(fresh.map((site) => site.name)).toEqual(['new'])
		expect(reads).toBe(1)
		expect(observer.getCurrentResult()).toMatchObject({ data: fresh, isStale: false })
		expect(visit().getQueryData<Site[]>(query.queryKey)).toEqual(fresh)
		stop()
		stopOther()
	})

	test('saves only public rows, not private sites, pending writes or unrelated queries', () => {
		const page = browser()
		const { accounts } = createWorld().network.sessions
		const client = createBrowserQueryClient(accounts, page)
		const hidden = 'must-not-persist'
		for (const key of [
			keys.secrets(ANA),
			keys.deliveries(ANA),
			keys.status(ANA),
			keys.webhooks(ANA),
			keys.shares(ANA, hidden),
			[...keys.sites(ANA), 'future'],
		]) {
			client.setQueryData(key, hidden)
		}
		expect(page.values.size).toBe(0)
		client.setQueryData(keys.sites(ANA), [
			{ ...blog, extra: hidden },
			privateSite(ANA, 'id', hidden),
			{ ...publicSite(ANA, hidden), settling: 'moving' },
			publicSite(NEKO, hidden),
		])
		expect(page.values.size).toBe(1)
		expect([...page.values.values()].join('')).not.toContain(hidden)
		expect(createBrowserQueryClient(accounts, page).getQueryData<Site[]>(keys.sites(ANA))).toEqual([blog])
		client.setQueryData(keys.sites(ANA), [])
		expect(page.values.size).toBe(0)
	})

	test('sign-out clears one account even with a list in flight, and expiry clears the other', async () => {
		const page = browser()
		const { network, neko } = createWorld()
		const { sessions } = network
		const client = createBrowserQueryClient(sessions.accounts, page)
		client.setQueryData(keys.sites(ANA), [blog])
		client.setQueryData(keys.status(ANA), { supporter: true })
		client.setQueryData(keys.sites(NEKO), [zine])
		const pending = Promise.withResolvers<Site[]>()
		const refresh = client.prefetchQuery({ queryKey: keys.sites(ANA), queryFn: () => pending.promise, staleTime: 0 })
		await sessions.signOut(ANA)
		pending.resolve([blog])
		await refresh
		expect(client.getQueriesData({ queryKey: keys.account(ANA) })).toEqual([])
		expect(page.values.size).toBe(1)
		await sessions.signIn(ANA)
		expect(client.getQueryData(keys.sites(ANA))).toBeUndefined()
		const next = createBrowserQueryClient(sessions.accounts, page)
		expect(next.getQueryData<Site[]>(keys.sites(NEKO))).toEqual([zine])
		network.revoke(NEKO)
		await client.prefetchQuery({ ...sitesQuery(client, neko), staleTime: 0 })
		expect(page.values.size).toBe(0)
		expect(client.getQueryData(keys.sites(NEKO))).toBeUndefined()
	})

	test('a new page discards missing and expired accounts but keeps ready accounts and unrelated keys', () => {
		const page = browser()
		const { accounts } = createWorld().network.sessions
		const first = createBrowserQueryClient(accounts, page)
		first.setQueryData(keys.sites(ANA), [blog])
		first.setQueryData(keys.sites(NEKO), [zine])
		page.values.set('wisp:sites:did:plc:gone', 'gone')
		page.values.set('wisp:sites-other', 'untouched')
		const next = createBrowserQueryClient(
			{
				...accounts,
				get: () => accounts.get().map((a) => (a.did === ANA ? { ...a, status: 'expired' } : a)),
			},
			page,
		)
		expect(next.getQueryData(keys.sites(ANA))).toBeUndefined()
		expect(next.getQueryData<Site[]>(keys.sites(NEKO))).toEqual([zine])
		expect([...page.values.keys()]).toEqual([`wisp:sites:${NEKO}`, 'wisp:sites-other'])
		createBrowserQueryClient({ ...accounts, get: () => [] }, page)
		expect([...page.values.keys()]).toEqual(['wisp:sites-other'])
	})

	test('an entry is removed if the browser cannot store its replacement', () => {
		const page = browser()
		const client = createBrowserQueryClient(createWorld().network.sessions.accounts, page)
		client.setQueryData(keys.sites(ANA), [blog])
		expect(page.values.size).toBe(1)
		page.localStorage.setItem = () => {
			throw new Error('quota exceeded')
		}
		const fresh = [publicSite(ANA, 'new')]
		client.setQueryData(keys.sites(ANA), fresh)
		expect(page.values.size).toBe(0)
		expect(client.getQueryData<Site[]>(keys.sites(ANA))).toEqual(fresh)
	})

	test('discards malformed, foreign, expired, oversized and incompatible entries', () => {
		const page = browser()
		const { accounts } = createWorld().network.sessions
		const visit = () => createBrowserQueryClient(accounts, page)
		const client = visit()
		client.setQueryData(keys.sites(ANA), [blog])
		const key = [...page.values.keys()][0]!
		const valid = JSON.parse(page.localStorage.getItem(key)!)
		for (const stored of [
			'{',
			'null',
			JSON.stringify({ ...valid, sites: [blog, zine] }),
			JSON.stringify({ ...valid, sites: [{ ...blog, domains: [null] }] }),
			JSON.stringify({ ...valid, at: 0 }),
			JSON.stringify({ ...valid, version: -1 }),
			JSON.stringify({ ...valid, extra: 'x'.repeat(300_000) }),
		]) {
			page.localStorage.setItem(key, stored)
			expect(visit().getQueryData(keys.sites(ANA))).toBeUndefined()
			expect(page.values.size).toBe(0)
		}
		client.setQueryData(keys.sites(ANA), [{ ...blog, name: 'x'.repeat(300_000) }])
		expect(page.values.size).toBe(0)
	})

	test('blocked storage does not prevent fetching or signing out', async () => {
		const { network, ana } = createWorld()
		const client = createBrowserQueryClient(network.sessions.accounts, {
			get localStorage(): never {
				throw new Error('denied')
			},
		})
		await network.seedSite(ANA, 'blog', 1)
		const sites = await client.fetchQuery(sitesQuery(client, ana))
		expect(sites.map((site) => site.name)).toEqual(['blog'])
		await network.sessions.signOut(ANA)
		expect(client.getQueryData(keys.sites(ANA))).toBeUndefined()
	})
})
