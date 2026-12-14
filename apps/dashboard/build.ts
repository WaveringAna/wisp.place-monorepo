#!/usr/bin/env bun

import { cp, mkdir, rename, rm } from 'node:fs/promises'
import path from 'node:path'

// The pinned runtime (bun 1.4) builds with the React Compiler; the installed type package (1.3) predates the option.
declare module 'bun' {
	interface BuildConfig {
		reactCompiler?: boolean
	}
}

const root = import.meta.dir
const dist = path.join(root, 'dist')
const mode = process.env.NODE_ENV === 'development' ? 'development' : 'production'
// `--demo` also builds the fixture entry (src/demo.tsx): the whole app on canned accounts, for design review.
const withDemo = process.argv.includes('--demo') || mode === 'development'

const fail = (message: string, details: unknown[] = []): never => {
	console.error(message)
	for (const detail of details) console.error(detail)
	process.exit(1)
}

await rm(dist, { recursive: true, force: true })
await mkdir(dist, { recursive: true })

const PUBLIC_PATH = '/editor/'
const shared = {
	outdir: dist,
	target: 'browser',
	format: 'esm',
	minify: mode === 'production',
	sourcemap: mode === 'production' ? 'none' : 'linked',
	publicPath: PUBLIC_PATH,
	naming: { entry: '[name].[hash].js', chunk: 'chunk.[hash].js', asset: '[name].[hash].[ext]' },
} as const

// The gzip worker is a bundle of its own (the bundler does not follow `new Worker(new URL(…))`),
// built first so the app can be told where it landed. The WebAssembly module rides along as its asset.
const worker = await Bun.build({ ...shared, entrypoints: [path.join(root, 'src/gzip/gzip-worker.ts')] })
if (!worker.success) fail('dashboard gzip worker build failed:', worker.logs)
const workerEntry = worker.outputs.find((file) => file.kind === 'entry-point')
if (!workerEntry) fail('dashboard build produced no gzip worker')
const workerUrl = `${PUBLIC_PATH}${path.basename((workerEntry as { path: string }).path)}`

const entrypoints = [path.join(root, 'src/main.tsx'), ...(withDemo ? [path.join(root, 'src/demo.tsx')] : [])]
const bundle = await Bun.build({
	...shared,
	entrypoints,
	splitting: true,
	// Memoizes components and hooks at build time, so the source carries no useMemo/useCallback bookkeeping.
	reactCompiler: true,
	define: {
		// Without this React ships its development build, warnings and all.
		'process.env.NODE_ENV': JSON.stringify(mode),
		__GZIP_WORKER_URL__: JSON.stringify(workerUrl),
	},
})
if (!bundle.success) fail('dashboard build failed:', bundle.logs)

const entryFor = (source: string): string => {
	const stem = path.basename(source, path.extname(source))
	const output = bundle.outputs.find(
		(file) => file.kind === 'entry-point' && path.basename(file.path).startsWith(`${stem}.`),
	)
	return output ? path.basename(output.path) : fail(`dashboard build produced no entry for ${stem}`)
}

const css = Bun.spawnSync(
	[
		'bunx',
		'tailwindcss',
		'-i',
		'src/styles/global.css',
		'-o',
		'dist/app.css',
		...(mode === 'production' ? ['--minify'] : []),
	],
	{ cwd: root, stdout: 'inherit', stderr: 'inherit' },
)
if (css.exitCode !== 0) fail('dashboard stylesheet build failed')
const cssHash = new Bun.CryptoHasher('sha256')
	.update(await Bun.file(path.join(dist, 'app.css')).arrayBuffer())
	.digest('hex')
const stylesheet = `app.${cssHash.slice(0, 8)}.css`
await rename(path.join(dist, 'app.css'), path.join(dist, stylesheet))

await cp(path.join(root, 'public'), dist, { recursive: true })

// main-app fills {{WISP_CONFIG}} when it serves the page; everything else is fixed here.
const template = await Bun.file(path.join(root, 'index.html')).text()
const page = (entry: string) => template.replaceAll('{{STYLESHEET}}', stylesheet).replaceAll('{{ENTRY}}', entry)
await Bun.write(path.join(dist, 'index.html'), page(entryFor('main')))
if (withDemo) await Bun.write(path.join(dist, 'demo.html'), page(entryFor('demo')))

console.log(`built the ${mode} dashboard into ${path.relative(process.cwd(), dist)}/`)
