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

// `files` is the image the second stack's compose files name, `running` the one its
// container was started from.
function fleet({ files = '', running = '', disappear = false } = {}) {
	const names = [hosting, firehose, 'main']
	const builds = new Map<string, object>()
	const service = (name: string) => ({ service: name, image: `registry:5000/test/${name}:1.2.2` })
	let deployed = false
	const client = {
		read(method: string, params: { build: string; service: string; stack: string }) {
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
					if (running) edge.image = running
					return [
						{ name: 'one', info: { server_name: 'a', services: names.map(service) } },
						{ name: 'two', info: { server_name: 'b', services: deployed && disappear ? [] : [edge] } },
					]
				}
				case 'GetStack': {
					const services = params.stack === 'one' ? names : [hosting]
					const latest_services = services.map((name) => ({
						service_name: name,
						image: `registry:5000/test/${name}:\${WISP_TAG}`,
					}))
					if (params.stack === 'two' && files) latest_services[0]!.image = files
					return { config: {}, info: { latest_services } }
				}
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
	const { run, builds } = fleet({ files: 'local:canary', running: 'local:canary' })
	await expect(run()).rejects.toThrow('must use registry:5000/test/wisp-hosting-service')
	expect(builds.size).toBe(0)
})

test('a local image that is only still running does not block the release', async () => {
	const { run, builds } = fleet({ running: 'local:canary' })
	await run()
	expect(builds.size).toBe(3)
})

test('a service missing after deploy cannot escape verification', async () => {
	await expect(fleet({ disappear: true }).run()).rejects.toThrow('two/wisp-hosting-service: missing after deploy')
})
