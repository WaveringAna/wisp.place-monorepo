import type { Did } from '@atcute/lexicons'
import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import { setScope } from './accounts/scope'
import { siteCodec } from './api/site-codec'
import { App } from './app'
import type { DashboardConfig } from './config'
import { createQueryClient } from './data/query'
import { pageGzip } from './gzip/page'
import { createServices } from './services'
import { createFakeNetwork, type FakeAccountSeed, type FakeNetwork } from './testing/fake-network'

/**
 * The whole dashboard on an in-memory network, for looking at every screen and state without a
 * PDS: `/editor?scene=<name>` on the dev server. Built only in development and with `--demo`;
 * never shipped. The accounts are sized like a real heavy user's, because a design that only
 * works for seven sites does not work.
 */

const MINUTE = 60_000
const HOUR = 60 * MINUTE
const DAY = 24 * HOUR

const OKAMI: Did = 'did:plc:ttdrpj45ibqunmfhdsb4zdwq'
const NEKO: Did = 'did:plc:7qxjl4ctcyqs6ht2iyo5a6ej'
const DAWN: Did = 'did:plc:3rwz3xfw2crswgifqgc3g7zh'
const WISP: Did = 'did:plc:7puq73yz2hkvbcpdhnsze2qw'
const LONG: Did = 'did:plc:k2v6rxq4nma7otd3ywzsb5eh'

type Scene = 'two' | 'one' | 'three' | 'five' | 'empty' | 'expired' | 'signed-out' | 'slow' | 'error'

const config: DashboardConfig = {
	serviceDid: 'did:web:wisp.place',
	baseHost: 'wisp.place',
	sitesHost: 'sites.wisp.place',
	scheme: 'https',
	oauth: { clientId: 'demo', redirectUri: 'demo', scope: 'atproto', legacyScope: 'atproto', assertionEndpoint: null },
	identity: { handleResolverUrl: 'https://resolver.invalid', plcDirectoryUrl: null },
	signupPds: 'pds.wisp.place',
	previews: { host: 'preview.wisp.place', botUrl: 'https://preview-bot.wisp.place' },
}

/** [name, days since created, days since updated, files] newest first, as the site list shows them. */
const OKAMI_SITES: readonly (readonly [string, number, number, number])[] = [
	['fable', 18, 18, 42],
	['skies2-aero-packwiz', 21, 21, 310],
	['skies2-aero', 21.2, 21, 96],
	['stoneblock4-prism', 22, 22, 180],
	['stoneblock4', 22.4, 22, 75],
	['albedo-diff-client', 26, 26, 28],
	['albedo-perf-402a754', 26.3, 26, 12],
	['albedo-perf', 27, 4, 12],
	['mistral-test', 29, 29, 6],
	['h', 36, 36, 1],
	['albedo', 38, 0.04, 54],
	['blog', 40, 40, 88],
	['wisp-blog', 47, 9, 64],
	['radio', 52, 30, 17],
	['songs', 55, 55, 140],
	['comfymc2', 61, 12, 33],
	['comfymc', 70, 70, 31],
	['untangled', 74, 20, 22],
	['null', 80, 80, 3],
	['moe-heat-maps', 88, 60, 19],
	['strata-bench', 95, 95, 9],
	['niri-notes', 101, 14, 47],
	['egemma-eval', 110, 110, 8],
	['colab-runs', 118, 100, 15],
	['hydrant-notes', 124, 124, 11],
	['effect-wave', 131, 57, 26],
	['cas-design', 140, 140, 5],
	['tiered-storage-notes', 152, 152, 14],
	['lcm-viewer', 166, 90, 38],
	['snapcompact-demo', 180, 180, 7],
	['kaomoji', 240, 200, 2],
]

const PREVIEWS = ['1a2b3c4', '9f8e7d6', '0c4d2e1', '77aa310', 'b19e0f2', '5d5d8c0', 'e02f6a9', '3c91b7d'] as const

async function build(scene: Scene) {
	const signedIn = scene !== 'signed-out'
	const seeds: FakeAccountSeed[] = [
		{
			did: OKAMI,
			handle: 'okami.mom',
			displayName: 'ana',
			supporter: true,
			signedIn,
			pds: 'https://pds.okami.mom',
			// Connected tangled ci, so its previews show the app-password field; nekomimi.pet shows the connect button.
			addOns: ['ci'],
		},
		{
			did: NEKO,
			handle: 'nekomimi.pet',
			displayName: 'ana',
			signedIn: signedIn && scene !== 'one' && scene !== 'empty',
			pds: 'https://pds.nekomimi.pet',
		},
		{
			did: DAWN,
			handle: 'dawn.fae.mom',
			displayName: 'dawn',
			signedIn: scene === 'three' || scene === 'five' || scene === 'expired',
			expired: scene === 'expired',
			pds: 'https://pds.wisp.place',
		},
		{ did: WISP, handle: 'wisp.place', displayName: 'wisp', signedIn: scene === 'five', pds: 'https://pds.wisp.place' },
		{
			// As long as handles get, to see what gives when there is no room.
			did: LONG,
			handle: 'the-fairy-who-lives-in-the-pane.bsky.social',
			displayName: 'fairy',
			signedIn: scene === 'five',
			pds: 'https://shimeji.us-east.host.bsky.network',
		},
	]
	const network = createFakeNetwork(seeds, {
		latency: scene === 'slow' ? [1500, 4000] : [80, 260],
		// The firehose takes a moment to tell wisp about a write; the dashboard has to look right meanwhile.
		listingDelay: 2500,
		rolloutTime: 9000,
	})
	const { state } = network
	const now = Date.now()
	if (scene === 'empty') return network

	await Promise.all([
		...OKAMI_SITES.map(([name, created, updated, files]) =>
			network.seedSite(OKAMI, name, now - created * DAY, { updatedAt: now - updated * DAY, files }),
		),
		...PREVIEWS.map((sha, index) => network.seedSite(OKAMI, `pr-${sha}`, now - (index + 1) * 1.5 * DAY, { files: 20 })),
	])
	state.privateSites.set('3mhk2zq7vabc2', {
		did: OKAMI,
		name: 'model families report',
		fileCount: 9,
		totalBytes: 2_340_000,
		createdAt: now - 29 * DAY,
		expiresAt: null,
		shareCount: 1,
	})
	state.privateSites.set('3mgx9d4tpkla2', {
		did: OKAMI,
		name: 'albedo demo reel',
		fileCount: 4,
		totalBytes: 38_200_000,
		createdAt: now - 43 * DAY,
		expiresAt: now + 5 * DAY,
		shareCount: 2,
	})
	const reelShares = [
		{ shareId: 'sh1', tokenPrefix: 'q7vk2m', label: 'for the stream', createdAt: 12, lastUsedAt: 2 },
		{ shareId: 'sh2', tokenPrefix: 'x4tpn9', audienceDid: NEKO, createdAt: 9, lastUsedAt: null },
		{ shareId: 'sh3', tokenPrefix: 'c8rwz3', label: 'old draft', createdAt: 40, lastUsedAt: 31, revokedAt: 30 },
	]
	for (const share of reelShares) {
		state.shares.set(share.shareId, {
			siteId: '3mgx9d4tpkla2',
			shareId: share.shareId,
			tokenPrefix: share.tokenPrefix,
			label: share.label,
			audienceDid: share.audienceDid,
			createdAt: now - share.createdAt * DAY,
			expiresAt: now + 5 * DAY,
			revokedAt: share.revokedAt ? now - share.revokedAt * DAY : null,
			lastUsedAt: share.lastUsedAt === null ? null : now - share.lastUsedAt * DAY,
		})
	}
	const claims: readonly (readonly [string, string | null])[] = [
		['null', 'null'],
		['blog', 'wisp-blog'],
		['radio', 'radio'],
		['comfymc', 'comfymc2'],
		['untangled', 'untangled'],
		['albedo', null],
		['songs', 'songs'],
		['fable', 'fable'],
	]
	for (const [index, [label, siteRkey]] of claims.entries()) {
		state.wispDomains.set(`${label}.wisp.place`, {
			did: OKAMI,
			siteRkey,
			sitesDefault: index === 0,
			createdAt: now - (300 - index * 20) * DAY,
		})
	}
	const custom: readonly (readonly [string, string | null, boolean])[] = [
		['albedo.sh', 'albedo', true],
		['okami.mom', 'blog', true],
		['radio.okami.mom', 'radio', true],
		['songs.okami.mom', 'songs', true],
		['comfy.okami.mom', 'comfymc2', false],
	]
	for (const [index, [domain, siteRkey, verified]] of custom.entries()) {
		state.customDomains.set(domain, {
			did: OKAMI,
			id: `${(index + 10).toString(16)}f3c9d2e81b47a60`.slice(0, 16),
			siteRkey,
			verified,
			createdAt: now - (120 - index * 15) * DAY,
			lastCheckedAt: now - HOUR,
			txt: verified ? [OKAMI] : [],
		})
	}

	await Promise.all([
		network.seedSite(NEKO, 'wisp-docs', now - 200 * DAY, { updatedAt: now - 2 * HOUR, files: 260 }),
		network.seedSite(NEKO, 'nekomimi-pet', now - 320 * DAY, { updatedAt: now - 6 * DAY, files: 34 }),
		network.seedSite(NEKO, 'wisp-cli-binaries', now - 150 * DAY, {
			updatedAt: now - 16 * DAY,
			files: 9,
			needsAttention: true,
		}),
		network.seedSite(NEKO, 'zine-archive', now - 90 * DAY, { updatedAt: now - 40 * DAY, files: 120 }),
		network.seedSite(NEKO, 'fable', now - 400 * DAY, { files: 5 }),
	])
	state.privateSites.set('3mjw4n8crxyz2', {
		did: NEKO,
		name: 'client-preview',
		fileCount: 1204,
		totalBytes: 91_645_000,
		createdAt: now - 25 * DAY,
		expiresAt: now + 6 * DAY,
		shareCount: 2,
	})
	state.wispDomains.set('nekomimi.wisp.place', {
		did: NEKO,
		siteRkey: null,
		sitesDefault: true,
		createdAt: now - 400 * DAY,
	})
	state.wispDomains.set('zine.wisp.place', {
		did: NEKO,
		siteRkey: 'zine-archive',
		sitesDefault: false,
		createdAt: now - 90 * DAY,
	})
	state.customDomains.set('docs.wisp.place', {
		did: NEKO,
		id: 'a1b2c3d4e5f60718',
		siteRkey: 'wisp-docs',
		verified: true,
		createdAt: now - 200 * DAY,
		lastCheckedAt: now - HOUR,
	})
	state.customDomains.set('nekomimi.pet', {
		did: NEKO,
		id: 'b2c3d4e5f6071829',
		siteRkey: 'nekomimi-pet',
		verified: true,
		createdAt: now - 320 * DAY,
		lastCheckedAt: now - HOUR,
	})

	await Promise.all([
		network.seedSite(DAWN, 'pupos', now - 60 * DAY, { updatedAt: now - 4 * DAY, files: 18 }),
		network.seedSite(DAWN, 'garden', now - 31 * DAY, { files: 7 }),
	])
	for (const [label, siteRkey, age] of [
		['dawn', null, 90],
		['pupos', 'pupos', 60],
		['garden', 'garden', 31],
	] as const) {
		state.wispDomains.set(`${label}.wisp.place`, {
			did: DAWN,
			siteRkey,
			sitesDefault: label === 'dawn',
			createdAt: now - age * DAY,
		})
	}

	await Promise.all([
		network.seedSite(WISP, 'landing', now - 500 * DAY, { updatedAt: now - 3 * DAY, files: 40 }),
		network.seedSite(WISP, 'status', now - 210 * DAY, { updatedAt: now - 11 * HOUR, files: 6 }),
		network.seedSite(LONG, 'a-site-with-a-name-that-goes-on-for-quite-a-while', now - 12 * DAY, { files: 3 }),
	])
	state.customDomains.set('status.wisp.place', {
		did: WISP,
		id: 'c3d4e5f60718293a',
		siteRkey: 'status',
		verified: true,
		createdAt: now - 210 * DAY,
		lastCheckedAt: now - HOUR,
	})
	seedWebhooks(network, now)
	return network
}

const WH = 'place.wisp.v2.wh'
const BOT = config.previews.botUrl

/** Webhooks, their signing secrets and recent deliveries, and tangled repos for the cli tab's previews. */
function seedWebhooks(network: FakeNetwork, now: number) {
	const { state } = network
	const iso = (ago: number) => new Date(now - ago).toISOString()
	const hook = (did: Did, rkey: string, value: Record<string, unknown>) =>
		network.seedRecord(did, WH, rkey, { $type: WH, enabled: true, createdAt: iso(30 * DAY), ...value })

	hook(OKAMI, '3mbkx2tqrl22a', {
		scope: { aturi: `at://${OKAMI}/app.bsky.feed.post` },
		url: 'https://albedo.sh/hooks/bsky?source=okami',
		events: ['create'],
		secretId: 'albedo',
	})
	hook(OKAMI, '3mbmq7wfgz22b', {
		scope: { aturi: `at://${OKAMI}`, backlinks: true },
		url: 'https://radio.okami.mom/api/mentions',
		secretId: 'radio',
	})
	hook(OKAMI, '3mc4h2vndx22c', {
		scope: { aturi: `at://${OKAMI}/sh.tangled.*` },
		url: 'https://ci.okami.mom/tangled',
		enabled: false,
	})
	hook(OKAMI, 'preview-wisp-blog', {
		scope: { aturi: `at://${OKAMI}/place.wisp.fs` },
		url: `${BOT}/v1/hook?repo=wisp-blog&claim=blog`,
		events: ['create', 'update'],
	})
	hook(NEKO, '3mdtw5ya6k22d', {
		scope: { aturi: `at://${NEKO}/place.wisp.fs`, backlinksOnly: true },
		url: 'https://status.wisp.place/hooks/deploys',
		events: ['create', 'update'],
	})

	state.secrets.set(
		OKAMI,
		new Map([
			['albedo', { token: 'whsec_demo_albedo', createdAt: now - 40 * DAY, lastRotatedAt: now - 6 * DAY }],
			['radio', { token: 'whsec_demo_radio', createdAt: now - 52 * DAY, lastRotatedAt: null }],
		]),
	)
	state.secrets.set(
		NEKO,
		new Map([['status-page', { token: 'whsec_demo_status', createdAt: now - 90 * DAY, lastRotatedAt: null }]]),
	)

	const deliveries: [string, string, 'create' | 'update' | 'delete', string, 'ok' | 'failed', number][] = [
		['3mbkx2tqrl22a', 'https://albedo.sh/hooks/bsky?source=okami', 'create', 'app.bsky.feed.post', 'ok', 4 * MINUTE],
		['3mbkx2tqrl22a', 'https://albedo.sh/hooks/bsky?source=okami', 'create', 'app.bsky.feed.post', 'ok', 2 * HOUR],
		['3mbmq7wfgz22b', 'https://radio.okami.mom/api/mentions', 'create', 'app.bsky.feed.like', 'failed', 3 * HOUR],
		['3mbmq7wfgz22b', 'https://radio.okami.mom/api/mentions', 'update', 'app.bsky.actor.profile', 'ok', 26 * HOUR],
		['preview-wisp-blog', `${BOT}/v1/hook?repo=wisp-blog&claim=blog`, 'update', 'place.wisp.fs', 'ok', 2 * DAY],
		['3mbkx2tqrl22a', 'https://albedo.sh/hooks/bsky?source=okami', 'delete', 'app.bsky.feed.post', 'ok', 3 * DAY],
	]
	state.deliveries.set(
		OKAMI,
		deliveries.map(([rkey, url, eventKind, eventCollection, status, ago], index) => ({
			rkey,
			url,
			eventKind,
			eventDid: OKAMI,
			eventCollection,
			eventRkey: `3m${(index + 10).toString(36)}demo`,
			status,
			deliveredAt: now - ago,
		})),
	)
	state.deliveries.set(NEKO, [
		{
			rkey: '3mdtw5ya6k22d',
			url: 'https://status.wisp.place/hooks/deploys',
			eventKind: 'update',
			eventDid: DAWN,
			eventCollection: 'place.wisp.fs',
			eventRkey: 'pupos',
			status: 'ok',
			deliveredAt: now - 4 * DAY,
		},
	])

	const repo = (did: Did, rkey: string, value: Record<string, unknown>) =>
		network.seedRecord(did, 'sh.tangled.repo', rkey, { $type: 'sh.tangled.repo', knot: 'knot1.tangled.sh', ...value })
	repo(OKAMI, 'wisp-blog', { spindle: 'spindle.tangled.sh', repoDid: 'did:plc:kya7uhnwkpq7zfngkebpxl6i' })
	repo(OKAMI, 'albedo', { spindle: 'spindle.tangled.sh', repoDid: 'did:plc:ahjoatghq3cdpizm3lrf5k27' })
	repo(OKAMI, 'kaomoji', { repoDid: 'did:plc:3q2w5k7ytnbx4e6rjvmdzloa' })
	repo(OKAMI, '3mlfedz5snx22', { name: 'sister-radio', source: 'did:plc:ahjoatghq3cdpizm3lrf5k27' })
	repo(NEKO, 'wisp.place-monorepo', { spindle: 'spindle.tangled.sh', repoDid: 'did:plc:wq3k5ndv7xyz2abcdefghijk' })
	repo(NEKO, 'nekomimi-pet', { spindle: 'spindle.tangled.sh' })
}

const container = document.getElementById('app')
if (!container) throw new Error('the dashboard root #app is missing')

const params = new URLSearchParams(window.location.search)
const scene = (params.get('scene') ?? 'two') as Scene
// Every scene starts the same way: listing everyone, and without the one-time donation note over
// the first look (`?donate` leaves it alone, for looking at the note itself).
setScope('all')
if (!params.has('donate')) localStorage.setItem('wisp-donate-seen', new Date().toISOString())
if (!params.has('announce')) localStorage.setItem('wisp:subdomain-sites-announced', new Date().toISOString())
const network = await build(scene)
if (scene === 'error') {
	// One account's server stops answering; the other keeps working.
	const working = network.sessions.handlerFor
	network.sessions.handlerFor = (did) =>
		did === NEKO ? async () => new Response('{"error":"UpstreamFailure"}', { status: 502 }) : working(did)
}
// For driving the demo from the console or a script: add a DNS record, expire a session.
Object.assign(window, { wispDemo: network })

createRoot(container).render(
	<StrictMode>
		<App
			queryClient={createQueryClient()}
			services={createServices({
				config,
				sessions: network.sessions,
				codec: siteCodec(pageGzip()),
				nameservers: network.nameservers,
			})}
		/>
	</StrictMode>,
)
