/**
 * Writes golden.json: requests against made-up sites and what the TypeScript hosting service answered,
 * for `src/tests.rs` to replay. Run from an empty directory, so no `.env` is loaded:
 *
 *   NODE_ENV=test bun <repo>/services-rs/wisp-files/tests/fixtures/generate.ts
 */
import { join } from 'node:path'
import { gunzipSync, gzipSync } from 'node:zlib'
import { cache } from '../../../../apps/hosting-service/src/lib/cache-manager'
import { createFileServing, defaultGzipOperations } from '../../../../apps/hosting-service/src/lib/file-serving'
import { siteNotFoundReason } from '../../../../apps/hosting-service/src/lib/request-visibility'
import { unavailableLog } from '../../../../apps/hosting-service/src/lib/unavailable-log'
import { computeCID } from '../../../../packages/@wispplace/atproto-utils/src/blob'
import { casKey } from '../../../../packages/@wispplace/fs-utils/src/cas-key'

const DID = 'did:plc:golden'
const RKEY = 'site'
const BASE = '/golden.test/site/'

type Tier = 'hot' | 'warm' | 'cold'
type StoredObject = { data: Uint8Array; checksum: string; metadata: Record<string, string> }
type FileSpec = {
	body?: string | Uint8Array
	mime?: string
	/** How the stored bytes are compressed and described. */
	gzip?: 'trusted' | 'unmeasured' | 'undeclared' | 'oversized' | 'mislabelled' | 'truncated'
	/** `none`: written before source CIDs were recorded. `wrong`: from another manifest version. */
	source?: 'none' | 'none-wrong' | 'wrong'
	/** In the manifest, but storage has nothing. */
	lost?: boolean
	/** In the manifest, but with no object key yet. */
	unmapped?: boolean
	rewritten?: string
	rewrittenSource?: 'wrong'
}
type Site = { files: Record<string, FileSpec>; settings?: Record<string, unknown> | null }

const html = (text: string) =>
	`<!doctype html><title>${text}</title><a href="/about">x</a><img src="/img/a b.png">${text.repeat(30)}`
const text = (body: string, mime: string, gzip?: FileSpec['gzip']): FileSpec => ({ body, mime, gzip })

const FILES: Record<string, FileSpec> = {
	'index.html': { body: html('home'), mime: 'text/html', gzip: 'trusted', rewritten: html('home, rewritten') },
	'about.html': { body: html('about'), mime: 'text/html', gzip: 'unmeasured' },
	'plain.html': { body: html('plain'), mime: 'text/html' },
	'stale.html': { body: html('stale'), mime: 'text/html', rewritten: html('old copy'), rewrittenSource: 'wrong' },
	'docs/index.html': { body: html('docs'), mime: 'text/html; charset=utf-8', gzip: 'trusted' },
	'docs/guide.md': text('# guide\n'.repeat(40), 'text/markdown'),
	'docs/index.md': text('# docs', 'text/markdown'),
	'dir.d/index.htm': { body: html('htm'), mime: 'text/html' },
	extensionless: { body: html('no extension'), mime: 'text/html' },
	'style.css': text('body { color: rebeccapurple }'.repeat(20), 'text/css', 'trusted'),
	'legacy.css': text('body { display: grid }'.repeat(20), 'text/css', 'undeclared'),
	'app.js': text('export const a = 1\n'.repeat(20), 'text/javascript', 'unmeasured'),
	'bomb.css': text('body {}', 'text/css', 'oversized'),
	'bomb.html': { body: html('bomb'), mime: 'text/html', gzip: 'oversized' },
	'broken.css': text('not gzip at all', 'text/css', 'mislabelled'),
	'broken.html': { body: '<p>not gzip</p>', mime: 'text/html', gzip: 'mislabelled' },
	'cut.css': text('body { display: contents }'.repeat(20), 'text/css', 'truncated'),
	'cut.html': { body: html('cut'), mime: 'text/html', gzip: 'truncated' },
	'invalid-url.html': { body: '<a href="/\\">bad</a>', mime: 'text/html' },
	'bom.html': {
		body: new Uint8Array([0xef, 0xbb, 0xbf, 0x3c, 0x61, 0x20, 0x68, 0x72, 0x65, 0x66, 0x3d, 0x2f, 0x78, 0x3e, 0xff]),
		mime: 'text/html',
	},
	'sheet.bin': text('decoded always '.repeat(20), 'application/octet-stream', 'trusted'),
	'sound.wav': text('RIFF'.repeat(50), 'audio/wav', 'trusted'),
	'img/a b.png': { body: new Uint8Array(300).map((_, i) => i), mime: 'image/png' },
	'gz.png': { body: new Uint8Array(gzipSync('really gzip')), mime: 'image/png' },
	'empty.txt': text('', 'text/plain'),
	'one.txt': text('1', 'text/plain'),
	'café/☃.txt': text('snow', 'text/plain'),
	'nomime.json': { body: '{"a":1}' },
	'nomime.unknown': { body: 'what' },
	'injected.txt': text('safe', 'text/plain\r\nX-Injected: attack'),
	'latin.txt': text('latin', 'text/x-caf\u00e9'),
	'old.txt': { body: 'before source CIDs', mime: 'text/plain', source: 'none' },
	'old-wrong.txt': { body: 'before source CIDs, wrong', mime: 'text/plain', source: 'none-wrong' },
	'wrong.txt': { body: 'other version', mime: 'text/plain', source: 'wrong' },
	'wrong.html': { body: html('wrong'), mime: 'text/html', source: 'wrong' },
	'lost.txt': { lost: true },
	'lost/index.html': { lost: true },
	'unmapped.txt': { body: 'x', unmapped: true },
	'data.meta': text('hidden', 'text/plain'),
	'store/7.json': text('{"id":7}', 'application/json'),
}
const only = (...paths: string[]) => Object.fromEntries(paths.map((path) => [path, FILES[path] as FileSpec]))
const page = (name: string): FileSpec => ({ body: html(name), mime: 'text/html' })
const settings = (extra: Record<string, unknown>) => ({ directoryListing: false, cleanUrls: false, ...extra })

const SITES: Record<string, Site> = {
	plain: { files: FILES },
	listing: { files: FILES, settings: settings({ directoryListing: true, cleanUrls: true }) },
	'spa and 404': {
		files: { ...FILES, 'app.html': page('spa'), '404.html': page('not found') },
		settings: settings({ spaMode: '/app.html', custom404: '404.html' }),
	},
	'custom 404': {
		files: {
			...only('index.html', 'one.txt'),
			'errors/nope.html': { ...page('nope'), gzip: 'trusted' },
			'not_found.html': page('other'),
		},
		settings: settings({ custom404: 'errors/nope.html' }),
	},
	'lost fallbacks': {
		files: {
			...only('one.txt'),
			'app.html': { lost: true },
			'404.html': { lost: true },
			'not_found.html': page('found'),
		},
		settings: settings({ spaMode: 'app.html' }),
	},
	'lost everything': {
		files: { '404.html': { lost: true }, 'a/b.txt': { lost: true } },
		settings: settings({ directoryListing: true }),
	},
	'wrong 404': { files: { ...only('one.txt'), '404.html': { ...page('x'), source: 'wrong' } } },
	empty: { files: {} },
	headers: {
		files: FILES,
		settings: settings({
			indexFiles: ['docs/index.md', '../x', 'index.html'],
			headers: [
				{ name: 'Cache-Control', value: 'public, max-age=60', path: '/docs/*' },
				{ name: 'content-type', value: 'text/plain', path: '*.md' },
				{ name: 'Set-Cookie', value: 'a=b' },
				{ name: 'Access-Control-Allow-Origin', value: 'https://a.test' },
				{ name: 'Vary', value: 'Origin' },
				{ name: 'ETag', value: '"mine"' },
				{ name: 'Content-Length', value: '1' },
				{ name: 'X-Tab', value: ' a\tb ' },
				{ name: 'X-Latin', value: 'caf\u00e9' },
				{ name: 'X-Bad', value: 'a\nb' },
				{ name: 'X-Pic', value: '1', path: '/img/???.png' },
			],
		}),
	},
	redirects: {
		files: {
			...FILES,
			'404.html': page('not found'),
			_redirects: {
				mime: 'text/plain',
				body: [
					'# rules',
					'/moved /about.html',
					'/temp /about.html?x=1 302',
					'/ext https://example.com/:splat 301',
					'/proxy https://example.com/ 200',
					'/one.txt /about.html 302',
					'/style.css /app.js 302!',
					'/docs/ /about.html 302',
					'/store id=:id /store/:id.json 200',
					'/news/* /docs/:splat 200',
					'/gone /plain.html 404',
					'/gone-lost /lost.txt 404',
					'/gone-missing /nothing 404',
					'/gone-wrong /wrong.txt 404',
					'/odd /about.html 307',
					'/lang /about.html 302 Language=de',
					'/lang /plain.html 200',
					'/cookie /one.txt 200 Cookie=beta',
					'/country /one.txt 200 Country=de',
					'/role /one.txt 200 Role=admin',
					'/latin /caf\u00e9 301',
					'/ /docs/index.md 200! Accept=text/markdown',
					'/* /:splat/index.md 200! Accept=text/markdown',
					'/app/* /plain.html 200',
				].join('\n'),
			},
		},
	},
	'lost redirects': { files: { ...only('index.html', 'one.txt'), _redirects: { lost: true } } },
}

const PATHS = [
	'',
	...Object.keys(FILES),
	'docs',
	'docs/',
	'about',
	'about/',
	'style.css/',
	'dir.d',
	'dir.d/',
	'img',
	'img/',
	'img/a b',
	'lost',
	'lost/',
	'missing',
	'missing.txt',
	'a/missing/',
	'at://did:plc:x/app.bsky.feed.post/3k',
	'docs//',
	'.rewritten/index.html',
	'_redirects',
	'constructor.txt',
	'app.html',
	'404.html',
	'a',
	'a/',
	'moved',
	'moved/',
	'temp',
	'ext',
	'proxy',
	'store',
	'news/guide.md',
	'news/',
	'gone',
	'gone-lost',
	'gone-missing',
	'gone-wrong',
	'odd',
	'lang',
	'cookie',
	'country',
	'role',
	'latin',
	'app/deep/link',
]
const QUERIES = [null, null, null, 'id=7', 'a=1&b=%20x&a=2', '', 'q=%zz']

let state = 0x1234567
const random = (limit: number): number => {
	state ^= state << 13
	state ^= state >>> 17
	state ^= state << 5
	return (state >>> 0) % limit
}
const pick = <T>(values: readonly T[]): T => values[random(values.length)] as T

let objects = new Map<string, StoredObject>()
/** The tier every read is answered from, which decides how the body arrives. */
let tier: Tier = 'hot'
let row: { file_cids: Record<string, string>; file_objects: Record<string, string> } = {
	file_cids: {},
	file_objects: {},
}
let siteSettings: Site['settings'] = null
const enqueued: string[] = []
const causes: string[][] = []

const metadataOf = (key: string, object: StoredObject) => ({
	key,
	size: object.data.byteLength,
	checksum: object.checksum,
	createdAt: new Date(),
	lastAccessed: new Date(),
	accessCount: 0,
	compressed: false,
	customMetadata: object.metadata,
})
const { serveFromCache, serveFromCacheWithRewrite, serveFromCacheAtAddress } = createFileServing({
	storage: {
		async get(key) {
			return objects.get(key)?.data ?? null
		},
		async getWithMetadata(key) {
			const object = objects.get(key)
			return object ? { data: object.data, metadata: metadataOf(key, object), source: tier } : null
		},
		async getStream(key) {
			const object = objects.get(key)
			if (!object) return null
			const { Readable } = await import('node:stream')
			return { stream: Readable.from([Buffer.from(object.data)]), metadata: metadataOf(key, object), source: tier }
		},
		async isInHotTier(key) {
			return tier === 'hot' && objects.has(key)
		},
	},
	addPublicSourceCidIfChecksumMatches: async () => true,
	evictPublicCacheKey: async () => {},
	getSiteCache: async (did, rkey) => ({
		did,
		rkey,
		record_cid: 'c',
		cached_at: 0,
		updated_at: 0,
		absent_since: null,
		...row,
	}),
	getCachedSettings: async () => siteSettings as never,
	enqueueRevalidate: async (_did, _rkey, reason) => {
		enqueued.push(reason)
		return { result: 'enqueued' }
	},
	recordStorageMiss: () => {},
	isSiteUpdating: () => false,
	triggerSiteHtmlHotCacheWarmup: () => {},
	gzipOperations: defaultGzipOperations,
	gzipProcessingConcurrency: 2,
})
unavailableLog.record = (_did, _rkey, reason, revalidate) => void causes.push([reason, revalidate])

const sha = (data: Uint8Array) => new Bun.CryptoHasher('sha256').update(data).digest('hex')

function store(path: string, spec: FileSpec): void {
	const identity = typeof spec.body === 'string' ? new TextEncoder().encode(spec.body) : (spec.body ?? new Uint8Array())
	let data = identity
	const metadata: Record<string, string> = {}
	if (spec.mime !== undefined) metadata.mimeType = spec.mime
	if (spec.gzip) {
		if (spec.gzip !== 'mislabelled') data = new Uint8Array(gzipSync(identity))
		if (spec.gzip === 'truncated') data = data.subarray(0, data.byteLength - 12)
		if (spec.gzip !== 'undeclared') metadata.encoding = 'gzip'
		if (spec.gzip === 'trusted') metadata.uncompressedSize = `${identity.byteLength}`
		if (spec.gzip === 'oversized') metadata.uncompressedSize = `${200 * 1024 * 1024 + 1}`
	}
	const cid = spec.source === 'none-wrong' ? computeCID(Buffer.from('something else')) : computeCID(Buffer.from(data))
	row.file_cids[path] = cid
	if (spec.unmapped) return
	const key = casKey({ cid, path, mimeType: spec.mime })
	row.file_objects[path] = key
	if (spec.lost) return
	if (!spec.source) metadata.sourceCid = cid
	if (spec.source === 'wrong') metadata.sourceCid = 'bafkreiother'
	objects.set(key, { data, checksum: sha(data), metadata })
	if (spec.rewritten !== undefined) {
		const copy = new TextEncoder().encode(spec.rewritten)
		const sourceCid = spec.rewrittenSource ? 'bafkreiother' : cid
		objects.set(`${DID}/${RKEY}/.rewritten/${path}`, {
			data: copy,
			checksum: sha(copy),
			metadata: { mimeType: 'text/html', sourceCid },
		})
	}
}

/** Headers that make sense for the file, so conditions and ranges are not all misses. */
function requestHeaders(path: string): Record<string, string> {
	const headers: Record<string, string> = {}
	const encoding = pick([null, 'gzip', 'gzip', 'gzip, deflate, br', 'gzip;q=0', 'br'])
	if (encoding) headers['accept-encoding'] = encoding
	const accept = pick([null, null, 'text/html,*/*;q=0.8', 'text/markdown, text/html;q=0.9', '*/*'])
	if (accept) headers.accept = accept
	const checksum = objects.get(row.file_objects[path] ?? row.file_objects['index.html'] ?? '')?.checksum
	const etag = `"${checksum}${pick(['', '-gzip', '-identity'])}"`
	const condition = random(8)
	if (condition === 0) headers['if-none-match'] = pick([etag, etag, `"x", ${etag}`, '*', `W/${etag}`])
	if (condition < 3)
		headers.range = pick([
			'bytes=0-0',
			'bytes=1-4',
			'bytes=3-',
			'bytes=-5',
			'bytes=999999-',
			'bytes=0-1,3-4',
			'bytes=5-2',
			'bytes=0-999999',
		])
	if (condition === 1) headers['if-range'] = pick([etag, '"other"'])
	if (random(6) === 0) headers['accept-language'] = pick(['de-AT, en;q=0.5', 'en'])
	if (random(6) === 0) headers.cookie = pick(['beta=1; a=b', 'alpha=1'])
	if (random(6) === 0) headers['cf-ipcountry'] = pick(['DE', 'us'])
	return headers
}

async function answer(response: Response, head: boolean) {
	const headers = Object.fromEntries([...response.headers].map(([name, value]) => [name.toLowerCase(), value]))
	const body = new Uint8Array(await response.arrayBuffer())
	// The bytes of gzip made for one response depend on the compressor; only what they decode to is fixed.
	const made = headers['content-encoding'] === 'gzip' && !headers.etag
	const partial = 'content-range' in headers
	const decoded = made && !partial && body.byteLength > 0 ? new Uint8Array(gunzipSync(body)) : body
	return {
		status: response.status,
		headers,
		...(made ? { made } : {}),
		...(head || (made && partial)
			? {}
			: decoded.byteLength <= 120
				? { text: Buffer.from(decoded).toString('latin1') }
				: { sha256: sha(decoded) }),
		...(siteNotFoundReason(response) === 'redirect-404' ? { redirect404: true } : {}),
	}
}

const sites = []
for (const [name, site] of Object.entries(SITES)) {
	objects = new Map()
	row = { file_cids: {}, file_objects: {} }
	siteSettings = site.settings ?? null
	for (const [path, spec] of Object.entries(site.files)) store(path, spec)
	const requests = []
	// Every path once as it is, then random combinations; small sites need fewer.
	const count = PATHS.length + (Object.keys(site.files).length > 20 ? 300 : 40)
	for (let i = 0; i < count; i++) {
		for (const namespace of ['redirectRules', 'siteFiles', 'sourceCidMismatches'] as const) cache.clear(namespace)
		enqueued.length = causes.length = 0
		tier = pick(['hot', 'warm', 'cold'])
		const path = i < PATHS.length ? (PATHS[i] as string) : pick(PATHS)
		const query = pick(QUERIES)
		const headers = i < PATHS.length ? {} : requestHeaders(path)
		const head = random(6) === 0
		const origin = pick(['domain', 'shared', 'address'] as const)
		const url = `https://golden.test/x${query === null ? '' : `?${query}`}`
		const options = { method: head ? 'HEAD' : 'GET' }
		const response = await (origin === 'shared'
			? serveFromCacheWithRewrite(DID, RKEY, path, BASE, url, headers, options)
			: (origin === 'address' ? serveFromCacheAtAddress : serveFromCache)(DID, RKEY, path, url, headers, options))
		const expected = await answer(response, head)
		// Work behind the response, such as repairs, has been scheduled but not run.
		await Bun.sleep(0)
		requests.push({
			path,
			query,
			head,
			origin,
			tier,
			headers,
			expected: {
				...expected,
				...(enqueued.length ? { enqueued: [...enqueued].sort() } : {}),
				...(causes.length ? { cause: causes[0] } : {}),
			},
		})
	}
	sites.push({
		name,
		...row,
		settings: siteSettings,
		objects: Object.fromEntries(
			[...objects].map(([key, { data, ...rest }]) => [key, { ...rest, data: Buffer.from(data).toString('base64') }]),
		),
		requests,
	})
}
const listing = [
	'_a',
	'-a',
	'.a',
	'1',
	'10',
	'2',
	'a',
	'A',
	'a b',
	'a-b',
	'a_b',
	'ab',
	'aB',
	'Ab',
	'é',
	'e',
	'f',
	'z',
	'Z',
	'ä',
	'ß',
	'ss',
	'я',
	'日',
]
const output = { did: DID, rkey: RKEY, base: BASE, localeOrder: listing.sort((a, b) => a.localeCompare(b)), sites }
await Bun.write(
	join(import.meta.dir, 'golden.json'),
	`${JSON.stringify(output).replaceAll('{"path":', '\n{"path":')}\n`,
)
console.log(
	sites.length,
	sites.reduce((total, site) => total + site.requests.length, 0),
)
