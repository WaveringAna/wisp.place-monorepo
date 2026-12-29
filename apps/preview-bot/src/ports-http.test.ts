import { describe, expect, test } from 'bun:test'
import { createHttpPorts } from './ports-http'

const OWNER = `did:plc:${'o'.repeat(24)}`
const PDS = 'https://pds.example'
const PULL_URI = `at://did:plc:${'u'.repeat(24)}/sh.tangled.repo.pull/3kpull`
const SHA = 'ab12cd3ef4567890123456789012345678901234'
const REPO = `did:plc:${'r'.repeat(24)}`

type Json = Record<string, unknown>

/** A fetch that answers from a table of URL prefixes and records what it was asked. */
function fakeFetch(routes: Record<string, () => Response | Promise<Response>>) {
	const requested: string[] = []
	const fetch = async (url: string) => {
		requested.push(url)
		const key = Object.keys(routes).find((prefix) => url.startsWith(prefix))
		if (!key) return new Response('not found', { status: 404 })
		return (routes[key] as () => Response | Promise<Response>)()
	}
	return { fetch, requested }
}

const json = (body: unknown, status = 200) => Response.json(body, { status })
const ownerRecords = (collection: string) =>
	`${PDS}/xrpc/com.atproto.repo.listRecords?repo=${encodeURIComponent(OWNER)}&collection=${collection}&`
/** The owner's pre-1.0 `sh.tangled.repo` records, and their 1.0 declarations. */
const LEGACY_REPOS = ownerRecords('sh.tangled.repo')
const DECLARATIONS = ownerRecords('org.tangled.repo.declaration')
const noDeclarations = { [DECLARATIONS]: () => json({ records: [] }) }

function build(
	options: {
		fetch?: (url: string, init?: Record<string, unknown>) => Promise<Response>
		sql?: unknown
		agent?: unknown
		service?: (did: string, id: string) => Promise<string | null>
	} = {},
) {
	return createHttpPorts({
		service: options.service ?? (async () => null),
		fetch: options.fetch ?? (async () => new Response('no', { status: 404 })),
		sql: (options.sql ?? (async () => [])) as never,
		baseHost: 'wisp.place',
		appviewHost: 'appview.example',
		identity: async () => PDS,
		bot: { agent: options.agent ?? {}, did: 'did:plc:bot' },
	})
}

const repoRecord = (name: string, extra: Json = {}) => ({
	uri: `at://${OWNER}/sh.tangled.repo/${name}`,
	value: { name, knot: 'knot.example', spindle: 'spindle.example', repoDid: `did:plc:${'r'.repeat(24)}`, ...extra },
})

describe('listRepoRecords', () => {
	test('maps the fields the verifier needs, taking the repo DID only from repoDid', async () => {
		const { fetch } = fakeFetch({
			...noDeclarations,
			[LEGACY_REPOS]: () =>
				json({ records: [repoRecord('blog'), repoRecord('legacy', { repoDid: undefined, did: OWNER })] }),
		})

		const records = await build({ fetch }).listRepoRecords(OWNER)

		expect(records).toEqual([
			{ rkey: 'blog', name: 'blog', spindle: 'spindle.example', repoDid: `did:plc:${'r'.repeat(24)}` },
			{ rkey: 'legacy', name: 'legacy', spindle: 'spindle.example', repoDid: undefined },
		])
	})

	test('falls back to rkey as repository name when value.name is omitted', async () => {
		const { fetch } = fakeFetch({
			...noDeclarations,
			[LEGACY_REPOS]: () =>
				json({
					records: [
						{
							uri: `at://${OWNER}/sh.tangled.repo/wisp-preview-test`,
							value: { knot: 'knot.example', spindle: 'spindle.example', repoDid: `did:plc:${'r'.repeat(24)}` },
						},
					],
				}),
		})

		const records = await build({ fetch }).listRepoRecords(OWNER)
		expect(records).toEqual([
			{
				rkey: 'wisp-preview-test',
				name: 'wisp-preview-test',
				spindle: 'spindle.example',
				repoDid: `did:plc:${'r'.repeat(24)}`,
			},
		])
	})

	test('follows the cursor and stops at 500 records', async () => {
		const requested: string[] = []
		const fetch = async (url: string) => {
			requested.push(url)
			const records = Array.from({ length: 100 }, (_, i) => repoRecord(`r${requested.length}-${i}`))
			return json({ records, cursor: `c${requested.length}` })
		}

		const records = await build({ fetch }).listRepoRecords(OWNER)

		expect(records).toHaveLength(500)
		expect(requested).toHaveLength(5)
		expect(requested[1]).toContain('cursor=c1')
	})

	test('ignores records that are not objects', async () => {
		const { fetch } = fakeFetch({
			...noDeclarations,
			[LEGACY_REPOS]: () => json({ records: [null, 'x', { uri: 'a', value: 5 }, repoRecord('ok')] }),
		})

		expect(await build({ fetch }).listRepoRecords(OWNER)).toHaveLength(1)
	})
})

describe('getPipeline', () => {
	const pipelineBody = (trigger: Json, extra: Json = {}) => ({
		id: '3kpipelineabc',
		repo: `did:plc:${'r'.repeat(24)}`,
		commit: SHA,
		workflows: [],
		trigger,
		...extra,
	})
	const pullTrigger = {
		$type: 'sh.tangled.ci.trigger#pullRequest',
		pull: PULL_URI,
		sourceSha: SHA,
		targetBranch: 'main',
	}

	test('reads a pull request trigger from the named spindle', async () => {
		const { fetch, requested } = fakeFetch({ 'https://spindle.example/': () => json(pipelineBody(pullTrigger)) })

		const pipeline = await build({ fetch }).getPipeline('spindle.example', REPO, '3kpipelineabc')

		expect(pipeline).toEqual({ repo: `did:plc:${'r'.repeat(24)}`, pullRequest: { pull: PULL_URI, sourceSha: SHA } })
		expect(requested[0]).toBe(
			`https://spindle.example/xrpc/org.tangled.ci.getPipeline?repo=${encodeURIComponent(REPO)}&pipeline=3kpipelineabc`,
		)
	})

	test('reports a fork checkout', async () => {
		const sourceRepo = `did:plc:${'f'.repeat(24)}`
		const { fetch } = fakeFetch({ 'https://spindle.example/': () => json(pipelineBody(pullTrigger, { sourceRepo })) })

		expect((await build({ fetch }).getPipeline('spindle.example', REPO, '3kpipelineabc'))?.sourceRepo).toBe(sourceRepo)
	})

	test.each([
		['a push trigger', { $type: 'sh.tangled.ci.trigger#push', ref: 'refs/heads/main', newSha: SHA, oldSha: SHA }],
		['a bad sha', { ...pullTrigger, sourceSha: 'ABC' }],
		['a missing pull uri without branch', { ...pullTrigger, pull: undefined, sourceBranch: undefined }],
	])('gives no pull request for %s', async (_name, trigger) => {
		const { fetch } = fakeFetch({ 'https://spindle.example/': () => json(pipelineBody(trigger as Json)) })

		expect((await build({ fetch }).getPipeline('spindle.example', REPO, '3kpipelineabc'))?.pullRequest).toBeUndefined()
	})

	test.each([
		'https://evil.example',
		'evil.example/path',
		'evil.example:8080',
		'user@evil.example',
		'EVIL.example',
		'localhost',
		'',
	])('refuses the host %p without making a request', async (host) => {
		const { fetch, requested } = fakeFetch({})

		expect(await build({ fetch }).getPipeline(host, REPO, '3kpipelineabc')).toBeNull()
		expect(requested).toEqual([])
	})

	test('refuses a malformed pipeline id without making a request', async () => {
		const { fetch, requested } = fakeFetch({})

		expect(await build({ fetch }).getPipeline('spindle.example', REPO, '../x')).toBeNull()
		expect(requested).toEqual([])
	})

	test('is null for 404 and malformed bodies, and throws for server errors', async () => {
		expect(
			await build({ fetch: async () => json({}, 404) }).getPipeline('spindle.example', REPO, '3kpipelineabc'),
		).toBeNull()
		expect(
			await build({ fetch: async () => json({ nope: 1 }) }).getPipeline('spindle.example', REPO, '3kpipelineabc'),
		).toBeNull()
		await expect(
			build({ fetch: async () => json({}, 502) }).getPipeline('spindle.example', REPO, '3kpipelineabc'),
		).rejects.toThrow()
	})
})

describe('getPull', () => {
	const authorPds = `${PDS}/xrpc/com.atproto.repo.getRecord`

	test("reads the record from its author's PDS with the cid of that version", async () => {
		const target = `did:plc:${'r'.repeat(24)}`
		const { fetch, requested } = fakeFetch({
			[authorPds]: () =>
				json({ cid: 'bafypull', value: { target: { repo: target, branch: 'main' }, rounds: [{}, {}] } }),
		})

		const pull = await build({ fetch }).getPull(PULL_URI)

		expect(pull).toEqual({
			uri: PULL_URI,
			cid: 'bafypull',
			authorDid: `did:plc:${'u'.repeat(24)}`,
			targetRepoDid: target,
			roundCount: 2,
		})
		expect(requested[0]).toContain('collection=sh.tangled.repo.pull')
		expect(requested[0]).toContain('rkey=3kpull')
	})

	test('refuses another collection without a request', async () => {
		const { fetch, requested } = fakeFetch({})

		expect(await build({ fetch }).getPull(`at://did:plc:${'u'.repeat(24)}/sh.tangled.repo/3kpull`)).toBeNull()
		expect(requested).toEqual([])
	})

	test.each([
		['a missing record', () => json({ error: 'RecordNotFound' }, 400)],
		['no cid', () => json({ value: { target: { repo: 'did:plc:x' }, rounds: [] } })],
		['no target', () => json({ cid: 'c', value: { rounds: [] } })],
		['no rounds', () => json({ cid: 'c', value: { target: { repo: 'did:plc:x' } } })],
	])('is null for %s', async (_name, respond) => {
		const { fetch } = fakeFetch({ [authorPds]: respond })

		expect(await build({ fetch }).getPull(PULL_URI)).toBeNull()
	})
})

describe('claimOwner', () => {
	test('looks the claim up under the base host', async () => {
		const queries: unknown[][] = []
		const sql = async (_strings: TemplateStringsArray, ...values: unknown[]) => {
			queries.push(values)
			return [{ did: OWNER }]
		}

		expect(await build({ sql }).claimOwner('alice')).toBe(OWNER)
		expect(queries).toEqual([['alice.wisp.place']])
	})

	test('is null when unclaimed', async () => {
		expect(await build({ sql: async () => [] }).claimOwner('alice')).toBeNull()
	})

	test.each(['Alice', '-a', 'a--b', 'a.b', '', 'a_b'])('queries nothing for the label %p', async (label) => {
		let queried = 0
		const sql = async () => {
			queried++
			return []
		}

		expect(await build({ sql }).claimOwner(label)).toBeNull()
		expect(queried).toBe(0)
	})
})

describe('previewServes', () => {
	test('is true only for a 200', async () => {
		expect(await build({ fetch: async () => new Response('ok') }).previewServes('https://p.example/')).toBe(true)
		expect(
			await build({ fetch: async () => new Response('x', { status: 404 }) }).previewServes('https://p.example/'),
		).toBe(false)
		expect(
			await build({ fetch: async () => new Response('x', { status: 500 }) }).previewServes('https://p.example/'),
		).toBe(false)
	})

	test('is false instead of throwing when the request fails', async () => {
		const fetch = async () => {
			throw new Error('timeout')
		}

		expect(await build({ fetch }).previewServes('https://p.example/')).toBe(false)
	})
})

describe('findPullForBranch', () => {
	const REPO_DID = `did:plc:${'r'.repeat(24)}`
	const AUTHOR = `did:plc:${'a'.repeat(24)}`
	const pullUri = (rkey: string) => `at://${AUTHOR}/sh.tangled.repo.pull/${rkey}`
	const listed = (items: unknown[]) => () => json({ items })
	const item = (rkey: string, source: Json) => ({ uri: pullUri(rkey), value: { source, target: { repo: REPO_DID } } })
	const record = () =>
		json({ uri: pullUri('3kpull'), cid: 'bafypull', value: { target: { repo: REPO_DID }, rounds: [{}, {}] } })

	test('asks the appview for open pulls on the repo, then reads the match from its author', async () => {
		const { fetch, requested } = fakeFetch({
			'https://appview.example/xrpc/sh.tangled.repo.listPulls': listed([
				item('3kother', { branch: 'main' }),
				item('3kpull', { branch: 'fix' }),
			]),
			[`${PDS}/xrpc/com.atproto.repo.getRecord`]: record,
		})
		const pull = await build({ fetch }).findPullForBranch(REPO_DID, 'fix')
		expect(pull).toEqual({
			uri: pullUri('3kpull'),
			cid: 'bafypull',
			authorDid: AUTHOR,
			targetRepoDid: REPO_DID,
			roundCount: 2,
		})
		expect(requested[0]).toContain(`subject=${encodeURIComponent(REPO_DID)}`)
		expect(requested[0]).toContain('status=open')
		expect(requested[1]).toContain('rkey=3kpull')
	})

	test('skips pulls from a fork', async () => {
		const { fetch } = fakeFetch({
			'https://appview.example/xrpc/sh.tangled.repo.listPulls': listed([
				item('3kfork', { branch: 'fix', repo: `did:plc:${'f'.repeat(24)}` }),
			]),
		})
		expect(await build({ fetch }).findPullForBranch(REPO_DID, 'fix')).toBeNull()
	})
})

describe('bot comments', () => {
	function fakeAgent(existing: Array<{ uri: string; value: unknown }> = []) {
		const calls: Array<{ op: string; input: Json }> = []
		const repo = {
			createRecord: async (input: Json) => calls.push({ op: 'create', input }),
			putRecord: async (input: Json) => calls.push({ op: 'put', input }),
			// @atproto/api answers with the XRPC body under `data`.
			listRecords: async () => ({ data: { records: existing } }),
		}
		return { agent: { com: { atproto: { repo } } }, calls }
	}
	const input = { pull: { uri: PULL_URI, cid: 'bafy' }, roundIdx: 2, body: 'ok' }

	test('writes the lexicon shape without asking the PDS to validate it', async () => {
		const { agent, calls } = fakeAgent()

		await build({ agent }).createComment(input)

		expect(calls).toHaveLength(1)
		expect(calls[0]?.op).toBe('create')
		expect(calls[0]?.input.collection).toBe('sh.tangled.feed.comment')
		expect(calls[0]?.input.validate).toBe(false)
		expect(calls[0]?.input.record).toMatchObject({
			$type: 'sh.tangled.feed.comment',
			subject: { uri: PULL_URI, cid: 'bafy' },
			pullRoundIdx: 2,
			body: { $type: 'sh.tangled.markup.markdown', text: 'ok' },
		})
	})

	test('finds the comment on a pull request and updates the same record', async () => {
		const existing = [
			{
				uri: 'at://did:plc:bot/sh.tangled.feed.comment/other',
				value: { subject: { uri: 'at://x/y/z' }, body: { text: 'no' } },
			},
			{
				uri: 'at://did:plc:bot/sh.tangled.feed.comment/mine',
				value: { subject: { uri: PULL_URI }, body: { text: 'old body' } },
			},
		]
		const { agent, calls } = fakeAgent(existing)
		const ports = build({ agent })

		expect(await ports.findComment(PULL_URI)).toEqual({ rkey: 'mine', body: 'old body' })
		expect(await ports.findComment('at://nope/x/y')).toBeNull()
		await ports.updateComment({ rkey: 'mine', body: 'old body' }, input)

		expect(calls[0]?.op).toBe('put')
		expect(calls[0]?.input.rkey).toBe('mine')
	})
})

describe('findPipelineForCommit', () => {
	test('selects the newest matching pull-request pipeline', async () => {
		const repoDid = `did:plc:${'r'.repeat(24)}`
		const { fetch, requested } = fakeFetch({
			'https://spindle.example/xrpc/sh.tangled.ci.': () =>
				json({
					pipelines: [
						{
							id: '3knewerpipeline',
							repo: repoDid,
							trigger: { $type: 'sh.tangled.ci.trigger#pullRequest', sourceSha: `${SHA}00` },
						},
						{
							id: '3kolderpipeline',
							repo: repoDid,
							trigger: {
								$type: 'sh.tangled.ci.trigger#pullRequest',
								sourceSha: 'fffffff000000000000000000000000000000000',
							},
						},
					],
				}),
		})
		expect(await build({ fetch }).findPipelineForCommit('spindle.example', repoDid, SHA.slice(0, 7))).toBe(
			'3knewerpipeline',
		)
		expect(requested[0]).toContain('org.tangled.ci.queryPipelines')
		expect(requested[0]).toContain('triggers=org.tangled.event.pullRequest')
		expect(requested[1]).toContain('sh.tangled.ci.queryPipelines')
		expect(requested[1]).toContain('kinds=pull_request')
	})

	test('rejects invalid spindle hosts before fetching', async () => {
		const fetch = async () => {
			throw new Error('must not fetch')
		}
		expect(await build({ fetch }).findPipelineForCommit('Spindle.example', OWNER, SHA.slice(0, 7))).toBeNull()
	})
})

test('findPipelineForCommit maps upstream statuses', async () => {
	const five = async () => json({}, 503)
	await expect(
		build({ fetch: five }).findPipelineForCommit('spindle.example', OWNER, SHA.slice(0, 7)),
	).rejects.toThrow()
	const four = async () => json({}, 404)
	expect(await build({ fetch: four }).findPipelineForCommit('spindle.example', OWNER, SHA.slice(0, 7))).toBeNull()
})

describe('Tangled 1.0', () => {
	const KNOT = 'https://knot.example'
	const TICKET_URI = `at://${REPO}/org.tangled.track.ticket/42`
	const BOT = 'did:plc:bot'
	const services = async (did: string, id: string) =>
		did === REPO && id === '#tangled_knot'
			? KNOT
			: did === 'did:web:spindle.example' && id === '#tangled_spindle'
				? 'https://spindle.example'
				: null
	const repoRecords = (collection: string) =>
		`${KNOT}/xrpc/com.atproto.repo.listRecords?repo=${encodeURIComponent(REPO)}&collection=${collection}&`
	const getRecord = (collection: string, rkey: string) =>
		`${KNOT}/xrpc/com.atproto.repo.getRecord?repo=${encodeURIComponent(REPO)}&collection=${collection}&rkey=${rkey}`
	const patch = (ticket: string, branch: string, createdAt: string) => ({
		uri: `at://${REPO}/org.tangled.review.patch/p${ticket}${createdAt}`,
		value: { ticket, source: { branch, repo: REPO }, createdAt },
	})
	const ticket = (extra: Json = {}) =>
		json({
			cid: 'bafyticket',
			value: { targetBranch: 'main', state: 'open', 'x-tngl-editor': OWNER, ...extra },
		})

	test("lists the owner's declarations as repos named by their slug", async () => {
		const { fetch } = fakeFetch({
			[LEGACY_REPOS]: () => json({ records: [] }),
			[DECLARATIONS]: () =>
				json({ records: [{ uri: `at://${OWNER}/org.tangled.repo.declaration/blog`, value: { repo: REPO } }] }),
		})

		expect(await build({ fetch }).listRepoRecords(OWNER)).toEqual([{ rkey: 'blog', name: 'blog', repoDid: REPO }])
	})

	test("reads the manifest from the repo's knot and resolves its spindle's did:web", async () => {
		const { fetch, requested } = fakeFetch({
			[getRecord('org.tangled.repo.manifest', 'self')]: () =>
				json({ value: { declaration: { owner: OWNER, name: 'blog' }, spindle: 'did:web:spindle.example' } }),
		})

		expect(await build({ fetch, service: services }).repoManifest(REPO)).toEqual({
			owner: OWNER,
			name: 'blog',
			spindle: 'spindle.example',
		})
		expect(requested).toHaveLength(1)
	})

	test('talks to a hosted knot at its origin, not the per-repo path in the DID document', async () => {
		const { fetch, requested } = fakeFetch({
			[getRecord('org.tangled.repo.manifest', 'self')]: () =>
				json({ value: { declaration: { owner: OWNER, name: 'blog' } } }),
		})
		const hosted = async (did: string, id: string) =>
			id === '#tangled_knot' ? `${KNOT}/repo/tidperrepo` : services(did, id)

		expect((await build({ fetch, service: hosted }).repoManifest(REPO))?.name).toBe('blog')
		expect(requested[0]?.startsWith(`${KNOT}/xrpc/`)).toBe(true)
	})

	test('has no manifest for a repo whose DID names no knot, without a request', async () => {
		const { fetch, requested } = fakeFetch({})

		expect(await build({ fetch, service: async () => null }).repoManifest(REPO)).toBeNull()
		expect(requested).toEqual([])
	})

	test('reads a 1.0 pull request trigger that names a ticket', async () => {
		const { fetch } = fakeFetch({
			'https://spindle.example/xrpc/org.tangled.ci.getPipeline': () =>
				json({
					id: '3kpipelineabc',
					repo: REPO,
					trigger: { $type: 'org.tangled.event.pullRequest', pull: TICKET_URI, sourceSha: SHA, sourceBranch: 'feat' },
				}),
		})

		expect(await build({ fetch }).getPipeline('spindle.example', REPO, '3kpipelineabc')).toEqual({
			repo: REPO,
			pullRequest: { pull: TICKET_URI, sourceSha: SHA, sourceBranch: 'feat' },
		})
	})

	test('asks a spindle without the 1.0 method the older one', async () => {
		const { fetch, requested } = fakeFetch({
			'https://spindle.example/xrpc/sh.tangled.ci.getPipeline': () =>
				json({
					id: '3kpipelineabc',
					repo: REPO,
					trigger: { $type: 'sh.tangled.ci.trigger#pullRequest', pull: PULL_URI, sourceSha: SHA },
				}),
		})

		expect((await build({ fetch }).getPipeline('spindle.example', REPO, '3kpipelineabc'))?.pullRequest?.pull).toBe(
			PULL_URI,
		)
		expect(requested.map((url) => url.split('?')[0])).toEqual([
			'https://spindle.example/xrpc/org.tangled.ci.getPipeline',
			'https://spindle.example/xrpc/sh.tangled.ci.getPipeline',
		])
	})

	test("counts a ticket's rounds from its patches and takes its author from the knot's stamp", async () => {
		const { fetch } = fakeFetch({
			[getRecord('org.tangled.track.ticket', '42')]: () => ticket(),
			[repoRecords('org.tangled.review.patch')]: () =>
				json({ records: [patch('42', 'feat', '1'), patch('7', 'other', '2'), patch('42', 'feat', '3')] }),
		})

		expect(await build({ fetch, service: services }).getPull(TICKET_URI)).toEqual({
			uri: TICKET_URI,
			cid: 'bafyticket',
			authorDid: OWNER,
			targetRepoDid: REPO,
			roundCount: 2,
		})
	})

	test('is null for a ticket without a target branch, which is an issue', async () => {
		const { fetch } = fakeFetch({
			[getRecord('org.tangled.track.ticket', '42')]: () => ticket({ targetBranch: undefined }),
		})

		expect(await build({ fetch, service: services }).getPull(TICKET_URI)).toBeNull()
	})

	test("finds the open ticket of a branch's newest round", async () => {
		const { fetch, requested } = fakeFetch({
			[repoRecords('org.tangled.review.patch')]: () =>
				json({
					records: [
						patch('7', 'feat', '2026-01-01'),
						patch('42', 'feat', '2026-03-01'),
						patch('9', 'other', '2026-04-01'),
					],
				}),
			[getRecord('org.tangled.track.ticket', '42')]: () => ticket(),
		})

		expect((await build({ fetch, service: services }).findPullForBranch(REPO, 'feat'))?.uri).toBe(TICKET_URI)
		expect(requested.some((url) => url.includes('listPulls'))).toBe(false)
	})

	test('ignores a closed ticket when looking up a branch', async () => {
		const { fetch } = fakeFetch({
			[repoRecords('org.tangled.review.patch')]: () => json({ records: [patch('42', 'feat', '1')] }),
			[getRecord('org.tangled.track.ticket', '42')]: () => ticket({ state: 'closed' }),
		})

		expect(await build({ fetch, service: services }).findPullForBranch(REPO, 'feat')).toBeNull()
	})

	test("finds the bot's own comment in the repo account, not someone else's", async () => {
		const comment = (rkey: string, editor: string, uri: string) => ({
			uri: `at://${REPO}/org.tangled.feed.comment/${rkey}`,
			cid: 'bafycomment',
			value: { subject: { uri, cid: 'bafyopening' }, body: { text: `from ${editor}` }, 'x-tngl-editor': editor },
		})
		const { fetch } = fakeFetch({
			[repoRecords('org.tangled.feed.comment')]: () =>
				json({
					records: [
						comment('a', OWNER, TICKET_URI),
						comment('b', BOT, `at://${REPO}/org.tangled.track.ticket/7`),
						comment('c', BOT, TICKET_URI),
					],
				}),
		})

		expect(await build({ fetch, service: services }).findComment(TICKET_URI)).toEqual({
			rkey: 'c',
			body: `from ${BOT}`,
			knot: { cid: 'bafycomment', subject: { uri: TICKET_URI, cid: 'bafyopening' } },
		})
	})

	function writer(existingCid?: string, status = 200) {
		const calls: {
			serviceAuth: unknown[]
			posts: Array<{ url: string; init: Record<string, any> }>
			attestations: unknown[]
		} = {
			serviceAuth: [],
			posts: [],
			attestations: [],
		}
		const agent = {
			com: {
				atproto: {
					server: {
						getServiceAuth: async (params: unknown) => {
							calls.serviceAuth.push(params)
							return { data: { token: 'tok' } }
						},
					},
					repo: {
						createRecord: async (params: unknown) => {
							calls.attestations.push(params)
							return { data: {} }
						},
					},
				},
			},
		}
		const fetch = async (url: string, init: Record<string, any> = {}) => {
			if (init.method === 'POST') {
				calls.posts.push({ url, init })
				if (status !== 200) return json({ message: 'private upstream detail' }, status)
				return json({ uri: `at://${REPO}/org.tangled.feed.comment/c1`, cid: 'bafynew', 'x-tngl-change': 'abc123' })
			}
			if (url.startsWith(repoRecords('org.tangled.feed.comment'))) {
				return json({
					records: [
						{
							uri: `at://${REPO}/org.tangled.feed.comment/c1`,
							cid: existingCid,
							value: {
								subject: { uri: TICKET_URI, cid: 'bafyopening' },
								body: { text: 'preview' },
								'x-tngl-editor': BOT,
							},
						},
					],
				})
			}
			if (url.startsWith(getRecord('org.tangled.feed.comment', 'c1'))) return json({ cid: 'bafyconcurrent', value: {} })
			return json({}, 404)
		}
		return { ports: build({ fetch, agent, service: services }), calls }
	}
	const input = { pull: { uri: TICKET_URI, cid: 'bafyticket' }, roundIdx: 1, body: 'preview' }

	test('writes a new comment through the knot with a token minted for that repo, then attests it', async () => {
		const { ports, calls } = writer()

		await ports.createComment(input)

		expect(calls.serviceAuth).toEqual([{ aud: REPO, lxm: 'com.atproto.repo.createRecord' }])
		expect(calls.posts).toHaveLength(1)
		expect(calls.posts[0]?.url).toBe(`${KNOT}/xrpc/com.atproto.repo.createRecord`)
		expect(calls.posts[0]?.init.headers.authorization).toBe('Bearer tok')
		const sent = JSON.parse(calls.posts[0]?.init.body)
		expect(sent).toMatchObject({
			repo: REPO,
			collection: 'org.tangled.feed.comment',
			record: {
				$type: 'org.tangled.feed.comment',
				subject: { $type: 'com.atproto.repo.strongRef', uri: TICKET_URI, cid: 'bafyticket' },
				body: { $type: 'org.tangled.markup.markdown', text: 'preview' },
			},
		})
		expect(sent.rkey).toBeUndefined()
		expect(calls.attestations).toEqual([
			{
				repo: BOT,
				collection: 'org.tangled.graph.attestation',
				record: expect.objectContaining({
					$type: 'org.tangled.graph.attestation',
					subject: { uri: `at://${REPO}/org.tangled.feed.comment/c1`, cid: 'bafynew' },
					change: 'abc123',
				}),
			},
		])
	})

	test('does not post if a listed comment has no version', async () => {
		const { ports, calls } = writer()
		await expect(ports.findComment(TICKET_URI)).rejects.toMatchObject({ step: 'read-comment' })
		expect(calls.serviceAuth).toHaveLength(0)
	})

	test('a failed edit exposes its stage and status but never attests', async () => {
		const { ports, calls } = writer('bafyold', 409)
		const prior = await ports.findComment(TICKET_URI)
		if (!prior) throw new Error('missing comment')
		await expect(ports.updateComment(prior, input)).rejects.toMatchObject({ step: 'edit-comment', status: 409 })
		expect(calls.attestations).toHaveLength(0)
	})

	test('updates a comment in place, swapping against the version it read', async () => {
		const { ports, calls } = writer('bafyold')

		const prior = await ports.findComment(TICKET_URI)
		if (!prior) throw new Error('missing comment')
		await ports.updateComment(prior, input)

		expect(calls.serviceAuth).toEqual([{ aud: REPO, lxm: 'com.atproto.repo.putRecord' }])
		expect(calls.posts[0]?.url).toBe(`${KNOT}/xrpc/com.atproto.repo.putRecord`)
		expect(JSON.parse(calls.posts[0]?.init.body)).toMatchObject({
			rkey: 'c1',
			swapRecord: 'bafyold',
			record: { subject: { uri: TICKET_URI, cid: 'bafyopening' } },
		})
		expect(calls.attestations).toHaveLength(1)
	})
})
