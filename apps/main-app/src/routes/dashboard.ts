import { readdir } from 'node:fs/promises'
import path from 'node:path'
import type { DashboardConfig } from '@wispplace/constants/dashboard-config'
import { Elysia } from 'elysia'
import { DASHBOARD_CLIENT_METADATA_PATH } from '../lib/dashboard-config'

/** The dashboard as built: its page, and its files by the path they are asked for under /editor. */
export interface DashboardBuild {
	/** index.html, with `{{WISP_CONFIG}}` where the deployment's config goes. */
	template: string
	/** `app.1a2b3c4d.css` → the file on disk. Only what the build wrote can be served. */
	files: ReadonlyMap<string, string>
}

export interface DashboardRouteDeps {
	/** Reads the build. Called once, or on every request where the build may change under a running server. */
	loadBuild: () => Promise<DashboardBuild>
	/** A devnet rebuilds the dashboard while main-app keeps running, so nothing about the build is kept. */
	rereadBuild: boolean
	config: DashboardConfig
	/** The OAuth client metadata document, or null where the client is a loopback one and has none. */
	clientMetadata: object | null
	/** Lets the page reach a devnet's PDS and PLC directory over plain http on loopback. */
	allowLoopback: boolean
}

const CONFIG_SLOT = '{{WISP_CONFIG}}'
/** `main.3qtjfekn.js`: named for its content, so it can be cached for good. */
const CONTENT_HASHED = /\.[a-z0-9]{8}\.(?:js|css|wasm)$/

/** Reads a dashboard build from its output directory (apps/dashboard/dist). */
export const readDashboardBuild = async (dist: string): Promise<DashboardBuild> => {
	const root = path.resolve(dist)
	const entries = await readdir(root, { recursive: true, withFileTypes: true })
	const files = new Map<string, string>()
	for (const entry of entries) {
		// The pages are served through the route below, config and all, never as bare files.
		if (!entry.isFile() || entry.name.endsWith('.html')) continue
		const full = path.join(entry.parentPath, entry.name)
		files.set(path.relative(root, full).split(path.sep).join('/'), full)
	}
	return { template: await Bun.file(path.join(root, 'index.html')).text(), files }
}

/** JSON that cannot end the script element it sits in, whatever a value contains. */
const inlineJson = (value: unknown): string => JSON.stringify(value).replace(/</g, '\\u003c')

/** The page's own inline scripts, by hash, so they run without the policy allowing inline script in general. */
const inlineScriptHashes = (html: string): string[] =>
	[...html.matchAll(/<script>([\s\S]*?)<\/script>/g)].map(
		([, body]) => `'sha256-${new Bun.CryptoHasher('sha256').update(body ?? '').digest('base64')}'`,
	)

/**
 * The dashboard keeps OAuth sessions in the browser, so script running in its page could use them.
 * Its policy therefore allows no inline or evaluated script and no third-party origin for script,
 * style or fonts: only what the build produced. `wasm-unsafe-eval` lets the page compile the gzip
 * module the build ships (WebAssembly only: `eval` and `new Function` stay refused). Requests go
 * to any https origin because every account lives on a PDS of its own choosing.
 */
export const dashboardContentPolicy = (html: string, allowLoopback: boolean): string =>
	[
		"default-src 'self'",
		`script-src 'self' 'wasm-unsafe-eval' ${inlineScriptHashes(html).join(' ')}`.trimEnd(),
		// React writes a few computed values (a field's suffix padding) as style attributes.
		"style-src 'self' 'unsafe-inline'",
		"img-src 'self' data: https:",
		"font-src 'self'",
		`connect-src 'self' https:${allowLoopback ? ' http://localhost:* http://127.0.0.1:*' : ''}`,
		"worker-src 'self'",
		"object-src 'none'",
		"frame-ancestors 'none'",
		"base-uri 'none'",
		"form-action 'self'",
	].join('; ')

type Headers = Record<string, string | number>

/**
 * Serves the browser dashboard under /editor. A path that names one of the build's files gets the
 * file; every other path is the page itself, which then decides what to show (the sign-in callback
 * at /editor/signed-in included). Nothing else answers under /editor, so no other handler's 404
 * can get in front of the page.
 */
export const createDashboardRoutes = async (deps: DashboardRouteDeps) => {
	const { config, clientMetadata, allowLoopback, loadBuild, rereadBuild } = deps

	const prepare = async () => {
		const build = await loadBuild()
		if (!build.template.includes(CONFIG_SLOT)) throw new Error('the dashboard page has no slot for its configuration')
		const page = build.template.replace(CONFIG_SLOT, () => inlineJson(config))
		return { page, policy: dashboardContentPolicy(page, allowLoopback), files: build.files }
	}
	// A broken build stops the server at startup rather than at the first visitor.
	const atStartup = await prepare()
	const current = () => (rereadBuild ? prepare() : atStartup)

	const servePage = async ({ set }: { set: { headers: Headers } }) => {
		const { page, policy } = await current()
		set.headers['Content-Type'] = 'text/html; charset=utf-8'
		set.headers['Content-Security-Policy'] = policy
		// The page names its script and stylesheet by content hash; a cached page would pin old ones.
		set.headers['Cache-Control'] = 'no-cache'
		return page
	}

	const serve = async (context: { params: Record<string, string>; set: { headers: Headers } }) => {
		const asked = context.params['*'] ?? ''
		const found = (await current()).files.get(asked)
		if (!found) return servePage(context)
		const file = Bun.file(found)
		context.set.headers['Content-Type'] = file.type
		context.set.headers['Cache-Control'] = CONTENT_HASHED.test(asked)
			? 'public, max-age=31536000, immutable'
			: 'public, max-age=3600'
		return file
	}

	const routes = new Elysia().get('/editor', servePage).get('/editor/*', serve)
	if (!clientMetadata) return routes
	return routes.get(DASHBOARD_CLIENT_METADATA_PATH, ({ set }) => {
		set.headers['Cache-Control'] = 'public, max-age=300'
		return clientMetadata
	})
}
