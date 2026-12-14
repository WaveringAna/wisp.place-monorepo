import { afterAll, describe, expect, test } from 'bun:test'
import { mkdir, mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { resolveDashboardConfig } from '../lib/dashboard-config'
import { resolveServiceIdentity } from '../lib/service-did'
import { createDashboardRoutes, type DashboardRouteDeps, dashboardContentPolicy, readDashboardBuild } from './dashboard'

const TEMPLATE = `<!doctype html><html><head><script>try { document.documentElement.dataset.theme = 'dark' } catch {}</script>
<script id="wisp-config" type="application/json">{{WISP_CONFIG}}</script></head><body><div id="app"></div>
<script type="module" src="/editor/main.abc.js"></script></body></html>`

const config = resolveDashboardConfig({}, resolveServiceIdentity({}))

// A build on disk, as apps/dashboard writes one: the page, hashed files, a nested font, and a demo page that must not be served bare.
const dist = await mkdtemp(path.join(tmpdir(), 'wisp-dashboard-dist-'))
await mkdir(path.join(dist, 'fonts'))
await Bun.write(path.join(dist, 'index.html'), TEMPLATE)
await Bun.write(path.join(dist, 'demo.html'), TEMPLATE)
await Bun.write(path.join(dist, 'main.abc12345.js'), 'export {}')
await Bun.write(path.join(dist, 'wispplace-gzip.w6hfe6zr.wasm'), new Uint8Array([0, 97, 115, 109]))
await Bun.write(path.join(dist, 'fonts', 'mono.woff2'), 'font')
afterAll(() => rm(dist, { recursive: true, force: true }))

const routes = (overrides: Partial<DashboardRouteDeps> = {}) =>
	createDashboardRoutes({
		loadBuild: () => readDashboardBuild(dist),
		rereadBuild: false,
		config,
		clientMetadata: { client_id: 'x' },
		allowLoopback: false,
		...overrides,
	})
const get = async (app: ReturnType<typeof routes>, pathname: string) =>
	(await app).handle(new Request(`http://localhost${pathname}`))

describe('dashboard routes', () => {
	test('every path under /editor is the page, with the deployment config written into it', async () => {
		for (const pathname of [
			'/editor',
			'/editor/sign-in?handle=a.test',
			'/editor/signed-in',
			'/editor/any/thing',
			'/editor/index.html',
			'/editor/demo.html',
		]) {
			const response = await get(routes(), pathname)
			expect(response.status).toBe(200)
			expect(response.headers.get('content-type')).toBe('text/html; charset=utf-8')
			const html = await response.text()
			const written = html.match(/<script id="wisp-config" type="application\/json">(.*?)<\/script>/s)?.[1]
			expect(JSON.parse(written ?? '')).toEqual(config)
		}
	})

	test('a value cannot close the script element the config sits in', async () => {
		const hostile = { ...config, signupPds: '</script><script>alert(1)</script>' }
		const html = await (await get(routes({ config: hostile }), '/editor')).text()
		expect(html).not.toContain('<script>alert(1)')
		const written = html.match(/<script id="wisp-config" type="application\/json">(.*?)<\/script>/s)?.[1]
		expect(JSON.parse(written ?? '').signupPds).toBe(hostile.signupPds)
	})

	test('the page allows its own inline script by hash and its own wasm, and no other inline or evaluated script', async () => {
		const policy = (await get(routes(), '/editor')).headers.get('content-security-policy') ?? ''
		const script = policy.split('; ').find((directive) => directive.startsWith('script-src'))
		// WebAssembly may be compiled (the gzip module); JavaScript may not be evaluated.
		expect(script).toMatch(/^script-src 'self' 'wasm-unsafe-eval' 'sha256-[A-Za-z0-9+/=]+'$/)
		expect(policy).not.toMatch(/'unsafe-eval'|'unsafe-inline' 'self'/)
		expect(script).not.toContain("'unsafe-inline'")
		expect(policy).toContain("font-src 'self'")
		expect(policy).toContain("connect-src 'self' https:")
		expect(policy).not.toContain('http://127.0.0.1')
	})

	test('only a devnet page may reach loopback over http', () => {
		expect(dashboardContentPolicy(TEMPLATE, true)).toContain(
			"connect-src 'self' https: http://localhost:* http://127.0.0.1:*",
		)
	})

	test('the client metadata document is served only where the client has one', async () => {
		const served = await get(routes(), '/oauth/dashboard-client-metadata.json')
		expect(await served.json()).toEqual({ client_id: 'x' })
		const loopback = await get(routes({ clientMetadata: null }), '/oauth/dashboard-client-metadata.json')
		expect(loopback.status).toBe(404)
	})

	test('the files of the build are served as themselves, hashed ones for good', async () => {
		const script = await get(routes(), '/editor/main.abc12345.js')
		expect(await script.text()).toBe('export {}')
		expect(script.headers.get('content-type')).toContain('javascript')
		expect(script.headers.get('cache-control')).toBe('public, max-age=31536000, immutable')
		const wasm = await get(routes(), '/editor/wispplace-gzip.w6hfe6zr.wasm')
		expect(wasm.headers.get('content-type')).toBe('application/wasm')
		expect(wasm.headers.get('cache-control')).toBe('public, max-age=31536000, immutable')
		const font = await get(routes(), '/editor/fonts/mono.woff2')
		expect(await font.text()).toBe('font')
		expect(font.headers.get('cache-control')).toBe('public, max-age=3600')
	})

	test('nothing outside the build can be asked for', async () => {
		// Dot segments are resolved before routing, so these never reach /editor at all.
		for (const pathname of ['/editor/../package.json', '/editor/fonts/../../package.json']) {
			expect((await get(routes(), pathname)).status).toBe(404)
		}
		// An encoded separator does reach the handler, as one odd file name the build does not have.
		for (const pathname of ['/editor/..%2f..%2fpackage.json', '/editor/fonts%2f..%2f..%2fpackage.json']) {
			const response = await get(routes(), pathname)
			expect(await response.text()).toContain('<div id="app">')
		}
	})

	test('a devnet server picks up a rebuild without restarting; production reads the build once', async () => {
		let reads = 0
		const loadBuild = () => {
			reads++
			return readDashboardBuild(dist)
		}
		const rereading = routes({ loadBuild, rereadBuild: true })
		await get(rereading, '/editor')
		await get(rereading, '/editor')
		expect(reads).toBe(3)
		reads = 0
		const fixed = routes({ loadBuild, rereadBuild: false })
		await get(fixed, '/editor')
		await get(fixed, '/editor/main.abc12345.js')
		expect(reads).toBe(1)
	})

	test('a page built without a config slot is refused at startup', async () => {
		const broken = routes({ loadBuild: async () => ({ template: '<html></html>', files: new Map() }) })
		await expect(broken).rejects.toThrow('no slot')
	})
})
