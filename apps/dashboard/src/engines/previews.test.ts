import { describe, expect, test } from 'bun:test'
import type { Did } from '@atcute/lexicons'
import { disablePreview, enablePreview, loadPreviews } from '@wispplace/preview-setup'
import { clientsFor } from '../api/clients'
import { createFakeNetwork } from '../testing/fake-network'
import { browserPreviewPorts } from './previews'

const ANA: Did = 'did:plc:ttdrpj45ibqunmfhdsb4zdwq'
const REPO_DID = 'did:plc:kya7uhnwkpq7zfngkebpxl6i'
const BOT = 'https://preview-bot.wisp.place'
const PDS = 'https://pds.ana.test'
const SPINDLE = 'spindle.tangled.sh'
const WH = 'place.wisp.v2.wh'

const jwt = (payload: object) =>
	`e30.${btoa(JSON.stringify(payload)).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '')}.sig`

interface Sent {
	url: string
	init: RequestInit
}

/** The hosts outside the session: a spindle holding secrets, and the PDS's password sign-in. */
function outside({ password = 'abcd-efgh-ijkl-mnop', appPassword = true, spindleStatus = 200 } = {}) {
	const sent: Sent[] = []
	const stored = new Map<string, string>()
	const fake = async (input: RequestInfo | URL, init: RequestInit = {}): Promise<Response> => {
		const url = String(input)
		sent.push({ url, init })
		if (url === `${PDS}/xrpc/com.atproto.server.createSession`) {
			const body = JSON.parse(String(init.body))
			if (body.password !== password) return Response.json({ error: 'AuthenticationRequired' }, { status: 401 })
			const scope = appPassword ? 'com.atproto.appPass' : 'com.atproto.access'
			return Response.json({ accessJwt: jwt({ scope }), refreshJwt: 'refresh-token' })
		}
		if (url === `${PDS}/xrpc/com.atproto.server.deleteSession`) return new Response(null, { status: 200 })
		if (spindleStatus !== 200) return new Response('no', { status: spindleStatus })
		if (url.startsWith(`https://${SPINDLE}/xrpc/sh.tangled.repo.listSecrets`))
			return Response.json({ secrets: [...stored.keys()].map((key) => ({ key })) })
		if (url === `https://${SPINDLE}/xrpc/sh.tangled.repo.addSecret`) {
			const body = JSON.parse(String(init.body))
			stored.set(body.key, body.value)
			return Response.json({})
		}
		return new Response('not here', { status: 404 })
	}
	return { fetch: fake as typeof fetch, sent, stored }
}

function setup(options: { ci?: boolean; claims?: string[]; outside?: ReturnType<typeof outside> } = {}) {
	const network = createFakeNetwork([{ did: ANA, handle: 'ana.test', signedIn: true }], { latency: 0 })
	network.seedRecord(ANA, 'sh.tangled.repo', 'blog', { spindle: SPINDLE, repoDid: REPO_DID })
	network.seedRecord(ANA, 'sh.tangled.repo', 'notes', { repoDid: REPO_DID })
	const hosts = options.outside ?? outside()
	const ports = browserPreviewPorts({
		clients: clientsFor(ANA, network.handlerFor(ANA), 'did:web:wisp.place'),
		pds: PDS,
		botUrl: BOT,
		claims: async () => options.claims ?? ['alice'],
		canSetSecrets: async () => options.ci ?? true,
		fetch: hosts.fetch,
	})
	const hooks = () => network.state.repos.get(ANA)?.get(WH) ?? new Map()
	return { network, ports, hosts, hooks }
}

describe('preview setup from the browser', () => {
	test('turning previews on stores the secret on the spindle, then writes the hook to the repo', async () => {
		const { ports, hosts, hooks } = setup()
		const result = await enablePreview(ports, { repo: 'blog', claim: 'alice', appPassword: 'abcd-efgh-ijkl-mnop' })
		expect(result).toEqual({ ok: true })
		expect(hosts.stored.get('WISP_APP_PASSWORD')).toBe('abcd-efgh-ijkl-mnop')
		expect(hooks().get('preview-blog')?.value).toMatchObject({
			scope: { aturi: `at://${ANA}/place.wisp.fs` },
			url: `${BOT}/v1/hook?repo=blog&claim=alice`,
			events: ['create', 'update'],
		})
		const view = await loadPreviews(ports)
		expect(view.repos.map((repo) => [repo.name, repo.preview?.claim ?? null, repo.secret])).toEqual([
			['blog', 'alice', 'set'],
			['notes', null, 'unknown'],
		])
	})

	test('the spindle gets a token minted for it and that one method, and no request follows a redirect', async () => {
		const { ports, hosts } = setup()
		await enablePreview(ports, { repo: 'blog', claim: 'alice', appPassword: 'abcd-efgh-ijkl-mnop' })
		const add = hosts.sent.find((request) => request.url.endsWith('sh.tangled.repo.addSecret'))
		expect(new Headers(add?.init.headers).get('authorization')).toBe(
			`Bearer service-auth:${ANA}:did:web:${SPINDLE}:sh.tangled.repo.addSecret`,
		)
		expect(JSON.parse(String(add?.init.body))).toEqual({
			repo: `at://${ANA}/sh.tangled.repo/blog`,
			key: 'WISP_APP_PASSWORD',
			value: 'abcd-efgh-ijkl-mnop',
		})
		expect(hosts.sent.every((request) => request.init.redirect === 'error')).toBe(true)
		expect(hosts.sent.every((request) => request.init.signal instanceof AbortSignal)).toBe(true)
	})

	test('the app password goes only to the pds and the spindle, and the check signs its session out', async () => {
		const { ports, hosts } = setup()
		await enablePreview(ports, { repo: 'blog', claim: 'alice', appPassword: 'abcd-efgh-ijkl-mnop' })
		const carrying = hosts.sent.filter((request) => String(request.init.body ?? '').includes('abcd-efgh'))
		expect(carrying.map((request) => new URL(request.url).host)).toEqual(['pds.ana.test', SPINDLE])
		const signOut = hosts.sent.find((request) => request.url.endsWith('deleteSession'))
		expect(new Headers(signOut?.init.headers).get('authorization')).toBe('Bearer refresh-token')
	})

	test('the account password and a wrong password are refused before anything is written', async () => {
		for (const hosts of [outside({ appPassword: false }), outside({ password: 'other' })]) {
			const { ports, hooks } = setup({ outside: hosts })
			expect(await enablePreview(ports, { repo: 'blog', claim: 'alice', appPassword: 'abcd-efgh-ijkl-mnop' })).toEqual({
				ok: false,
				reason: 'bad-app-password',
			})
			expect(hosts.stored.size).toBe(0)
			expect(hooks().size).toBe(0)
		}
	})

	test('without the ci add-on no secret is sent, and the spindle is not asked about one', async () => {
		const { ports, hosts } = setup({ ci: false })
		expect(await enablePreview(ports, { repo: 'blog', claim: 'alice', appPassword: 'pw' })).toEqual({
			ok: false,
			reason: 'needs-ci-permission',
		})
		expect((await loadPreviews(ports)).repos[0]?.secret).toBe('unknown')
		expect(hosts.sent).toEqual([])
	})

	test('a spindle that refuses the secret leaves no hook behind', async () => {
		const { ports, hooks } = setup({ outside: outside({ spindleStatus: 500 }) })
		// The password check passes first, so this refusal is the spindle's own.
		expect(await enablePreview(ports, { repo: 'blog', claim: 'alice', appPassword: 'abcd-efgh-ijkl-mnop' })).toEqual({
			ok: false,
			reason: 'secret-failed',
		})
		expect(hooks().size).toBe(0)
	})

	test('turning previews off deletes the hook and leaves other webhooks alone', async () => {
		const { network, ports, hooks } = setup()
		network.seedRecord(ANA, WH, 'mine', { $type: WH, url: 'https://hooks.example' })
		await enablePreview(ports, { repo: 'blog', claim: 'alice' })
		await disablePreview(ports, 'blog')
		expect([...hooks().keys()]).toEqual(['mine'])
	})
})
