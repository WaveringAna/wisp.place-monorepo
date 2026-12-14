import { describe, expect, test } from 'bun:test'
import { chmod, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { WISPCTL_VERSION } from '../apps/dashboard/src/recipes'

const guide = await readFile(new URL('../docs/src/content/docs/guides/preview-deploys.md', import.meta.url), 'utf8')
const workflows = [...guide.matchAll(/```yaml\n([\s\S]*?)```/g)].map(
	(match) => Bun.YAML.parse(match[1]!) as { steps: { name: string; command: string }[] },
)
const deploy = workflows[0]!.steps.find((step) => step.name === 'deploy preview')!.command
const prune = workflows[1]!.steps[0]!.command

// The CI runner is NixOS: no /bin/bash, and /usr/bin holds only env.
const bash = Bun.which('bash') ?? 'bash'

const exercise = async (command: string, secret = 'fixture-password') => {
	const dir = await mkdtemp(join(tmpdir(), 'wisp-preview-workflow-'))
	try {
		const npx = join(dir, 'npx')
		await writeFile(
			npx,
			`#!/usr/bin/env bash
set -eu
[ "$1" = --yes ] && [ "$2" = wispctl@${WISPCTL_VERSION} ]
shift 2
exec "$FAKE_CLI" "$@"
`,
		)
		const cli = join(dir, 'fixture-wispctl')
		await writeFile(
			cli,
			`#!/usr/bin/env bash
set -eu
printf '%s\n' "$*" >> "$HOME/invocations"
`,
		)
		await Promise.all([npx, cli].map((path) => chmod(path, 0o755)))
		const child = Bun.spawn([bash, '-c', command], {
			env: {
				HOME: dir,
				PATH: `${dir}:${process.env.PATH}`,
				FAKE_CLI: cli,
				WISP_APP_PASSWORD: secret,
				WISP_HANDLE: 'fixture.test',
			},
			stdout: 'ignore',
			stderr: 'pipe',
		})
		const [exit, stderr] = await Promise.all([child.exited, new Response(child.stderr).text()])
		const invocations = await readFile(join(dir, 'invocations'), 'utf8').catch(() => '')
		return { exit, stderr, invocations }
	} finally {
		await rm(dir, { recursive: true, force: true })
	}
}

describe('preview workflows', () => {
	test('deployment workflows and documentation pin the current workspace release', async () => {
		const cargo = await readFile(new URL('../cli-rs/Cargo.toml', import.meta.url), 'utf8')
		expect(cargo.match(/^version = "(.+)"$/m)?.[1]).toBe(WISPCTL_VERSION)
		for (const path of [
			'.tangled/workflows/deploy-wisp.yml',
			'.tangled/workflows/deploy-blog.yml',
			'docs/src/content/docs/cli.md',
			'docs/src/content/docs/guides/preview-deploys.md',
		]) {
			const content = await readFile(new URL(`../${path}`, import.meta.url), 'utf8')
			const pins = [...content.matchAll(/wispctl@(\d+\.\d+\.\d+)/g)].map((match) => match[1])
			expect(pins.length).toBeGreaterThan(0)
			for (const pin of pins) expect(pin).toBe(WISPCTL_VERSION)
		}
	})
	test('deploy runs the pinned release with npx and leaves the rest to preview deploy', async () => {
		const result = await exercise(deploy)
		expect(result.exit).toBe(0)
		expect(result.invocations).toBe('preview deploy --path ./dist\n')
	})
	test('prune runs the same pinned release', async () => {
		const result = await exercise(prune)
		expect(result.exit).toBe(0)
		expect(result.invocations).toContain('site prune fixture.test')
	})
})
