#!/usr/bin/env bun

/**
 * Serves the demo build (the dashboard on an in-memory network) for design work:
 *   bun run dev.ts            http://127.0.0.1:5199/editor?scene=two
 * The real dashboard is served by main-app, which also fills in its configuration.
 */
import path from 'node:path'

const root = import.meta.dir
const dist = path.join(root, 'dist')
const shared = path.join(root, '../main-app/public')
const port = Number(process.env.PORT ?? 5199)

const build = Bun.spawnSync(['bun', 'run', 'build.ts', '--demo'], {
	cwd: root,
	stdout: 'inherit',
	stderr: 'inherit',
	env: { ...process.env, NODE_ENV: 'development' },
})
if (build.exitCode !== 0) process.exit(build.exitCode ?? 1)

const file = async (base: string, pathname: string): Promise<Response | null> => {
	const resolved = path.join(base, pathname)
	if (!resolved.startsWith(base)) return null
	const found = Bun.file(resolved)
	return (await found.exists()) ? new Response(found) : null
}

Bun.serve({
	hostname: '127.0.0.1',
	port,
	async fetch(request) {
		const { pathname } = new URL(request.url)
		if (pathname.startsWith('/editor/')) {
			const asset = await file(dist, pathname.slice('/editor'.length))
			if (asset) return asset
		}
		// Every other /editor path is a screen of the app.
		if (pathname === '/editor' || pathname.startsWith('/editor/'))
			return new Response(Bun.file(path.join(dist, 'demo.html')))
		// The fairy and the favicons live with main-app's other static files.
		return (await file(shared, pathname)) ?? new Response('Not found', { status: 404 })
	},
})

console.log(`demo dashboard on http://127.0.0.1:${port}/editor`)
