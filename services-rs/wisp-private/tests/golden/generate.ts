/**
 * Records what the TypeScript hosting service answers, for the Rust tests to compare with.
 *
 *   bun --no-env-file --no-install services-rs/wisp-private/tests/golden/generate.ts [--check]
 *
 * It runs the real private-serving.ts and private-sites-db.ts from this checkout. Packages that need an
 * install are stubbed, and `--check` compares with the recorded files instead of writing them.
 */
import { plugin } from 'bun'

const root = new URL('../../../..', import.meta.url).pathname
const hosting = `${root}apps/hosting-service/src/lib/`
const packages = `${root}packages/@wispplace/`

for (const name of ['MAIN_APP_URL', 'DOMAIN', 'BASE_HOST', 'DATABASE_URL']) delete process.env[name]

const FROM_EXTENSION = 'from-extension'
const silent = { debug() {}, info() {}, warn() {}, error() {} }

plugin({
	name: 'golden-stubs',
	setup(build) {
		const stub = (name: string, exports: Record<string, unknown>) =>
			build.module(name, () => ({ exports, loader: 'object' }))
		const source = (name: string, path: string) =>
			build.module(name, async () => ({ exports: await import(packages + path), loader: 'object' }))
		stub('mime-types', { lookup: () => FROM_EXTENSION })
		stub('postgres', { default: () => () => Promise.reject(new Error('no database')) })
		stub('@wispplace/observability', { createLogger: () => silent })
		stub(`${hosting}storage.ts`, { privateStorage: {} })
		source('@wispplace/constants', 'constants/src/limits.ts')
		source('@wispplace/fs-utils', 'fs-utils/src/path.ts')
		source('@wispplace/private-sites', 'private-sites/src/index.ts')
	},
})

const { createPrivateServing } = await import(`${hosting}private-serving.ts`)
const { loadAuthorizedPrivateSiteWithExecutor } = await import(`${hosting}private-sites-db.ts`)
const { PRIVATE_ACCESS_PAGE_STYLES } = await import(`${packages}private-sites/src/index.ts`)

const siteId = 'bright-brook-fox-1234'
const origin = `https://${siteId}.priv.wisp.place`

let storedMimeType: string | null = null
let sessionHash: string | null = null
const row = () => ({
	site_id: siteId,
	state: 'ready',
	expires_at: null,
	created_at: new Date(0),
	updated_at: new Date(0),
	file_path: 'file',
	file_size: 1,
	file_mime_type: storedMimeType,
})
const { servePrivateSite } = createPrivateServing({
	db: {
		exchangePrivateHandoff: async () => ({ kind: 'owner', ownerDid: 'did:plc:owner' }),
		exchangePrivateShareToken: async () => ({ kind: 'audienceMismatch', audienceDid: `did:web:"a"&'b'<c>` }),
		loadAuthorizedPrivateSite: (site: string, hash: string) => {
			sessionHash = hash
			return loadAuthorizedPrivateSiteWithExecutor(async () => [row()], site, hash)
		},
		touchShare: async () => {},
	},
	storage: { get: async () => new Uint8Array(1) },
})
const get = (target: string, path = '', cookie?: string): Promise<Response> =>
	servePrivateSite(new Request(origin + target, cookie ? { headers: { cookie } } : {}), siteId, path)

const page = async (target: string) => {
	const response = await get(target)
	return { status: response.status, headers: [...response.headers], body: await response.text() }
}

const locations: Array<[string, string | null]> = []
for (const target of [
	'/docs/?keep=1&k=a&g=x',
	'/a%20b?g=x',
	'/?a=1&a=2&g=x&b=%20+%2B~*!%27()%E9&c',
	'/x?g=x&=&k',
	'/p?&&g=x&d=%zz',
	'/é?g=1&é=ü',
	'/a/./b?g=x#frag',
	'/?g=1&k=2&g=3',
	'/%7E%2f?g=1&q=a/b:c@d',
]) {
	locations.push([target, (await get(target)).headers.get('location')])
}

const cookies: Array<[string, string | null]> = []
for (const cookie of [
	'__Host-wsps=abc',
	'__Host-wsps=a%5Fb',
	' __Host-wsps =  x y ;b',
	'__Host-wsps=%zz',
	'__Host-wsps=%ff',
	'__Host-wsps=',
	'__Host-wsps=a=b',
	'__Host-wsps="q"',
	'__Host-wsps=a; __Host-wsps=b',
	'wsps=a',
	'__Host-wsps',
	'__Host-wsps;__Host-wsps=z',
	'__host-wsps=a',
	'__Host-wsps=a%00b',
	'\u00a0__Host-wsps=n',
	'__Host-wsps=\u00e9',
]) {
	sessionHash = null
	await get('/', '', cookie)
	cookies.push([cookie, sessionHash])
}

// A stored MIME type and the Content-Type sent for it; null when the file extension decides instead.
const mimeTypes: Array<[string | null, string | null]> = []
for (const stored of [
	null,
	'',
	' ',
	'   ',
	'text/html',
	' text/html ',
	'text/html; charset=utf-8',
	'a'.repeat(255),
	'a'.repeat(256),
	`${' '.repeat(251)}text/html`,
	'text/plain\t',
	'text/plain\r\nX-Injected: yes',
	'text/é',
]) {
	storedMimeType = stored
	const contentType = (await get('/file', 'file', '__Host-wsps=a')).headers.get('content-type')
	mimeTypes.push([stored, contentType === FROM_EXTENSION ? null : contentType])
}

const golden = {
	anonymous: await page('/'),
	scoped: await page(`/?k=${encodeURIComponent(`tok<&"'>é`)}`),
	locations,
	cookies,
	mimeTypes,
}
const outputs: Array<[string, string]> = [
	[new URL('typescript.json', import.meta.url).pathname, `${JSON.stringify(golden, null, '\t')}\n`],
	[new URL('../../src/access-page.css', import.meta.url).pathname, PRIVATE_ACCESS_PAGE_STYLES],
]

let stale = false
for (const [path, contents] of outputs) {
	if (!process.argv.includes('--check')) {
		await Bun.write(path, contents)
	} else if ((await Bun.file(path).text()) !== contents) {
		stale = true
		console.error(`${path} differs from the TypeScript service`)
	}
}
process.exit(stale ? 1 : 0)
