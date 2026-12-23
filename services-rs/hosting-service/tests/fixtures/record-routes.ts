/**
 * Records `routes.json`: what the TypeScript hosting router, under Bun, answers to each request of
 * `requests.json`, with the stand-in sites `../http/support.rs` mirrors. Run it from the repository
 * root after `bun install`, with Bun 1.4.4:
 *
 *   REDIS_URL= NODE_ENV=test CACHE_DIR=/tmp/record-routes \
 *     bun run services-rs/hosting-service/tests/fixtures/record-routes.ts
 */

import { markRedirectNotFound } from '../../../../apps/hosting-service/src/lib/request-visibility'
import { createApp, type HostingAppDeps, resolveHostConfig } from '../../../../apps/hosting-service/src/server'
import { type AccountAddresses, NO_ADDRESSES } from '../../../../packages/@wispplace/constants/src'

type Recorded = [method: string, target: string, host: string, headers?: string[]]
type Mapping = { did: string; rkey: string | null }

const ALICE = 'did:plc:abcdefghijklmnopqrstuvwx'
const BOB = 'did:plc:bbbbbbbbbbbbbbbbbbbbbbbb'
const BUNNY = 'did:plc:bunnybunnybunnybunnybunn'
const LONG = 'did:plc:longlonglonglonglonglong'
const BROKEN = 'did:plc:brokenbrokenbrokenbroken'
const LONG_CLAIM = `${'l'.repeat(45)}.wisp.place`

const DOMAINS: Record<string, Mapping> = {
	'alice.wisp.place': { did: ALICE, rkey: 'blog' },
	'idle.wisp.place': { did: ALICE, rkey: null },
	'badkey.wisp.place': { did: ALICE, rkey: 'a b' },
	'bob.wisp.place': { did: BOB, rkey: 'home' },
	'bunny.wisp.place': { did: BUNNY, rkey: 'blog' },
	'other.wisp.place': { did: BUNNY, rkey: null },
	'broken.wisp.place': { did: BROKEN, rkey: null },
	'short.wisp.place': { did: LONG, rkey: null },
	[LONG_CLAIM]: { did: LONG, rkey: null },
}

const ADDRESSES: Record<string, AccountAddresses> = {
	[BUNNY]: {
		claims: [
			{ domain: 'other.wisp.place', sitesDefault: false, createdAt: 1 },
			{ domain: 'bunny.wisp.place', sitesDefault: true, createdAt: 2 },
		],
		pins: { notes: 'other.wisp.place' },
	},
	[LONG]: {
		claims: [
			{ domain: LONG_CLAIM, sitesDefault: true, createdAt: 1 },
			{ domain: 'short.wisp.place', sitesDefault: false, createdAt: 2 },
		],
		pins: {},
	},
}

let seen: unknown[] = []

/** A site that answers with what it was asked for. */
function site(via: string, base: string | null, did: string, rkey: string, path: string, url: string, method = 'GET') {
	const html = { 'Content-Type': 'text/html' }
	if (path === 'boom') throw new Error('boom')
	if (path === 'gone') return markRedirectNotFound(new Response('gone', { status: 404, headers: html }))
	if (path === 'missing.css') return new Response('missing', { status: 404, headers: html })
	const query = url.includes('?') ? url.slice(url.indexOf('?') + 1) : null
	const body = JSON.stringify({ via, did, rkey, path, base, query, method })
	return new Response(method === 'HEAD' ? null : body, {
		headers: {
			...html,
			'X-Cache-Tier': 'hot',
			'Content-Length': String(body.length),
			'Access-Control-Allow-Origin': 'https://evil.example',
			'X-Site': '1',
		},
	})
}

const deps: HostingAppDeps = {
	hosts: resolveHostConfig({
		BASE_HOST: 'wisp.place',
		PRIVATE_HOST: 'priv.wisp.place',
		PREVIEW_HOST: 'preview.wisp.place',
	}),
	getWispDomain: async (domain) => {
		if (domain === 'fail.wisp.place') throw new Error('db')
		return DOMAINS[domain] ?? null
	},
	getCustomDomain: async (domain) =>
		['blog.example.com', 'xn--bcher-kva.example'].includes(domain) ? { did: ALICE, rkey: 'blog' } : null,
	getCustomDomainByHash: async (hash) => (hash === '0123456789abcdef' ? { did: ALICE, rkey: 'blog' } : null),
	getSiteAddresses: async (did) => {
		if (did === BROKEN) throw new Error('permission denied')
		return ADDRESSES[did] ?? NO_ADDRESSES
	},
	serveFromCache: async (did, rkey, path, url, _, options) =>
		site('domain', null, did, rkey, path, url ?? '', options?.method),
	serveFromCacheAtAddress: async (did, rkey, path, url, _, options) =>
		site('address', null, did, rkey, path, url ?? '', options?.method),
	serveFromCacheWithRewrite: async (did, rkey, path, base, url, _, options) =>
		site('shared', base, did, rkey, path, url ?? '', options?.method),
	isTakenDown: (did) => did === BOB,
	recordSiteVisit: (did, rkey) => seen.push(['visit', did, rkey]),
	metrics: {
		recordHostingResponse: (entry) => seen.push(['response', entry.tier, entry.statusClass, entry.kind]),
		recordHostingNotFound: () => {},
	},
	notFoundLog: { record: (reason, host) => seen.push(['404', reason, host]) },
}

/** One request on its own connection, and all the bytes it is answered with. */
async function ask(port: number, [method, target, host, headers = []]: Recorded): Promise<string> {
	const answer: Buffer[] = []
	const { promise: closed, resolve } = Promise.withResolvers<void>()
	const socket = await Bun.connect({
		hostname: '127.0.0.1',
		port,
		socket: { data: (_, chunk) => void answer.push(Buffer.from(chunk)), close: () => resolve() },
	})
	const lines = [`${method} ${target} HTTP/1.1`, `Host: ${host}`, ...headers, 'Connection: close', '', '']
	socket.write(lines.join('\r\n'))
	await closed
	return Buffer.concat(answer).toString('utf8')
}

console.log = () => {}
console.error = () => {}
const server = Bun.serve({ hostname: '127.0.0.1', port: 0, fetch: createApp(deps).fetch })
const requests: Recorded[] = await Bun.file(`${import.meta.dir}/requests.json`).json()
const recorded: string[] = []
for (const request of requests) {
	seen = []
	const answer = await ask(server.port as number, request)
	const end = answer.indexOf('\r\n\r\n')
	const [status = '', ...lines] = answer.slice(0, end).split('\r\n')
	const headers = Object.fromEntries(
		lines.map((line) => [line.slice(0, line.indexOf(':')).toLowerCase(), line.slice(line.indexOf(':') + 1).trim()]),
	)
	delete headers.date
	delete headers.connection
	const [method, target, host, extra = []] = request
	recorded.push(
		JSON.stringify({
			request: [method, target, host, extra],
			status: Number(status.split(' ')[1]),
			headers,
			body: answer.slice(end + 4),
			seen,
		}),
	)
}
await Bun.write(`${import.meta.dir}/routes.json`, `[\n${recorded.join(',\n')}\n]\n`)
process.exit(0)
