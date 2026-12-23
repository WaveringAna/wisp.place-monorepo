import { expect, test } from 'bun:test'

// Komodo wraps the action in an async function. Run its actual source with a
// fake client: nothing here can talk to a real builder, registry or stack.
const source = await Bun.file(new URL('../deploy/komodo/wisp-release.ts', import.meta.url)).text()
const compiled = new Bun.Transpiler({ loader: 'ts' }).transformSync(`async function release(ARGS, komodo, console) {
${source}
}`)
const release = new Function(`${compiled}\nreturn release`)()
const args = { repo: 'user/test', commit: 'a'.repeat(40), version: '1.2.3' }
const hosting = 'wisp-hosting-service'
const firehose = 'wisp-firehose-service'
const platform = '--platform linux/amd64,linux/arm64'

function fleet(override = false, disappear = false) {
	const names = [hosting, firehose, 'main']
	const builds = new Map<string, object>()
	const service = (name: string) => ({ service: name, image: `registry:5000/test/${name}:1.2.2` })
	let deployed = false
	const client = {
		read(method: string, params: { build: string; service: string }) {
			switch (method) {
				case 'ListBuilds':
					return names.map((name) => ({ name, info: { repo: args.repo } }))
				case 'GetBuild':
					return {
						config: {
							image_registry: [{ domain: 'registry:5000', account: 'test' }],
							extra_args: params.build === hosting ? [platform, '--target hosting'] : [platform],
						},
					}
				case 'ListStacks': {
					const edge = service(hosting)
					if (override) edge.image = 'local:canary'
					return [
						{ name: 'one', info: { server_name: 'a', services: names.map(service) } },
						{ name: 'two', info: { server_name: 'b', services: deployed && disappear ? [] : [edge] } },
					]
				}
				case 'GetStack':
					return { config: {} }
				case 'InspectStackContainer':
					return {
						Config: { Image: `registry:5000/test/${params.service}:${args.version}` },
						State: { Running: true, StartedAt: new Date().toISOString() },
					}
				default:
					throw new Error(method)
			}
		},
		write(method: string, params: { id: string; config: object }) {
			if (method === 'UpdateBuild') builds.set(params.id, params.config)
		},
		execute_and_poll(method: string) {
			if (method === 'DeployStack') deployed = true
			return { success: true }
		},
		execute_server_terminal(_: unknown, callbacks: { onFinish(code: string): void }) {
			callbacks.onFinish('0')
		},
	}
	return { builds, run: () => release(args, client, { log() {} }) }
}

test('pins distinct Rust stages once and preserves the other builds', async () => {
	const { run, builds } = fleet()
	await run()
	for (const [name, stage] of [
		[hosting, 'hosting'],
		[firehose, 'firehose'],
	] as const) {
		expect(builds.get(name)).toMatchObject({
			commit: args.commit,
			dockerfile_path: 'services-rs/Dockerfile',
			extra_args: [platform, `--target ${stage}`],
		})
	}
	expect(builds.get('main')).toEqual({
		version: { major: 1, minor: 2, patch: 3 },
		auto_increment_version: false,
		commit: args.commit,
	})
})

test('one local override blocks the release before any build changes', async () => {
	const { run, builds } = fleet(true)
	await expect(run()).rejects.toThrow('must use registry:5000/test/wisp-hosting-service')
	expect(builds.size).toBe(0)
})

test('a service missing after deploy cannot escape verification', async () => {
	await expect(fleet(false, true).run()).rejects.toThrow('two/wisp-hosting-service: missing after deploy')
})
