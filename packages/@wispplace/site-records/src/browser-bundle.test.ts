import { describe, expect, test } from 'bun:test'
import { unlink } from 'node:fs/promises'
import { builtinModules } from 'node:module'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

/**
 * Browser clients bundle these entry points. Each must bundle for the browser
 * without pulling in node built-ins, Bun/process globals, `@atproto/api`
 * runtime code or mime-types/mime-db. The resolve hook sees every import the
 * bundler follows, so a forbidden module fails here even if tree-shaking would
 * later drop it.
 */
const packages = join(import.meta.dir, '../..')
const ENTRIES: Record<string, string> = {
	'@wispplace/site-records': join(packages, 'site-records/src/index.ts'),
	'@wispplace/atproto-utils/blob-ref': join(packages, 'atproto-utils/src/blob-ref.ts'),
	'@wispplace/atproto-utils/compression-policy': join(packages, 'atproto-utils/src/compression-policy.ts'),
	'@wispplace/atproto-utils/subfs-refs': join(packages, 'atproto-utils/src/subfs-refs.ts'),
	'@wispplace/atproto-utils/webhook-policy': join(packages, 'atproto-utils/src/webhook-policy.ts'),
	'@wispplace/preview-setup': join(packages, 'preview-setup/src/index.ts'),
	'@wispplace/constants/limits': join(packages, 'constants/src/limits.ts'),
	'@wispplace/constants/oauth-scopes': join(packages, 'constants/src/oauth-scopes.ts'),
	'@wispplace/constants/site-address': join(packages, 'constants/src/site-address.ts'),
	'@wispplace/constants/preview-host': join(packages, 'constants/src/preview-host.ts'),
}

const NODE_BUILTINS = new Set(builtinModules.flatMap((name) => [name, `node:${name}`]))
const FORBIDDEN_PACKAGES = [/(^|\/)@atproto\/api(\/|$)/, /(^|\/)mime-types(\/|$)/, /(^|\/)mime-db(\/|$)/]

async function bundle(entry: string) {
	const imports: string[] = []
	const result = await Bun.build({
		entrypoints: [entry],
		target: 'browser',
		minify: true,
		plugins: [
			{
				name: 'record-imports',
				setup(build) {
					build.onResolve({ filter: /.*/ }, (args) => {
						imports.push(args.path)
						return undefined
					})
				},
			},
		],
	})
	expect(result.success).toBe(true)
	const output = await result.outputs[0]!.text()
	return { imports, output }
}

const SERVER_GLOBALS = ['process', 'Bun', 'Buffer', 'require', 'global', '__dirname', '__filename']

/**
 * References to globals a browser does not have. A use guarded in the same
 * expression (`typeof process < "u" && process.platform`, as the `ignore`
 * package does) is safe and not counted.
 */
function unguardedGlobals(output: string): string[] {
	return SERVER_GLOBALS.filter((name) => {
		const guard = new RegExp(`typeof ${name}\\s*(?:<\\s*"u"|!==?\\s*"undefined")\\s*&&\\s*\\(?${name}\\b`, 'g')
		const rest = output.replace(guard, '').replace(new RegExp(`typeof ${name}\\b`, 'g'), '')
		return new RegExp(`(?<![\\w$.])${name}(?![\\w$])`).test(rest)
	})
}

describe('browser bundles', () => {
	test('the check catches node imports and server globals', async () => {
		const fixture = join(tmpdir(), `site-records-bundle-${crypto.randomUUID()}.ts`)
		await Bun.write(
			fixture,
			"import * as zlib from 'node:zlib'\nexport const a = [zlib, Buffer.from(process.env.X ?? '')]\n",
		)
		try {
			const { imports, output } = await bundle(fixture)
			expect(imports).toContain('node:zlib')
			expect(unguardedGlobals(output)).toEqual(expect.arrayContaining(['Buffer', 'process']))
		} finally {
			await unlink(fixture)
		}
	})

	for (const [name, entry] of Object.entries(ENTRIES)) {
		test(`${name} bundles for the browser without node, Bun, process or server-only packages`, async () => {
			const { imports, output } = await bundle(entry)
			expect(imports.filter((path) => NODE_BUILTINS.has(path))).toEqual([])
			expect(imports.filter((path) => FORBIDDEN_PACKAGES.some((pattern) => pattern.test(path)))).toEqual([])
			expect(output).not.toMatch(/["'`]node:/)
			expect(unguardedGlobals(output)).toEqual([])
			if (name.startsWith('@wispplace/constants')) expect(output).not.toMatch(/(?<![\w$.])(process|Bun)(?![\w$])/)
			console.log(`${name}: ${output.length} bytes minified, ${new Set(imports).size} distinct imports`)
		})
	}
})
