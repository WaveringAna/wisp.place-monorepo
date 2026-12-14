/**
 * End-to-end check of @wispplace/site-records against the local devnet PDS
 * (`./scripts/dev-infra.sh up`). Not shipped, not a test: run it by hand.
 *
 *   bun packages/@wispplace/site-records/scripts/devnet-e2e.ts
 *
 * Deploys a generated site large enough to split into SubFS records (a
 * chunked folder inside a folder that moves out too, so records nest) to
 * alice.test through the server adapter (`@atproto/api` Agent, BlobRef
 * instances), redeploys with a few changed files, copies it to bob.test
 * through a plain fetch adapter (JSON blob refs, the browser representation),
 * checks every file and blob CID, then removes it from both. Bob signs in with
 * an app password the script creates and revokes.
 */
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { gzipSync } from 'node:zlib'
import { AtpAgent } from '@atproto/api'
import { computeCIDFromDigest, expandSubfs, extractBlobCid } from '@wispplace/atproto-utils'
import { agentSiteRepo, nodeSiteCodec } from '../../../../apps/main-app/src/lib/public-upload'
import {
	copySite,
	deploySite,
	type JsonBlobRef,
	RepoError,
	removeSite,
	type SiteBlobSource,
	type SiteFile,
	type SiteRepo,
} from '../src/index'

const PDS = process.env.PDS_URL ?? 'http://localhost:3300'
const accounts = Object.fromEntries(
	readFileSync(join(import.meta.dir, '../../../../.dev/atproto/accounts.env'), 'utf8')
		.split('\n')
		.filter((line) => line.includes('='))
		.map((line) => line.split('=', 2) as [string, string]),
)
const SITE = `e2e-site-records-${Date.now().toString(36)}`

function log(message: string, detail?: unknown) {
	console.log(detail === undefined ? message : `${message} ${JSON.stringify(detail)}`)
}

function check(condition: unknown, message: string): asserts condition {
	if (!condition) throw new Error(`CHECK FAILED: ${message}`)
	log(`  ok: ${message}`)
}

// --- a minimal fetch XRPC adapter: what a browser client does, with JSON blob refs ---

interface Session {
	did: string
	accessJwt: string
}

async function xrpc(
	session: Session | null,
	method: 'GET' | 'POST',
	nsid: string,
	init: { params?: Record<string, string>; body?: unknown; bytes?: Uint8Array; type?: string } = {},
) {
	const url = new URL(`/xrpc/${nsid}`, PDS)
	for (const [key, value] of Object.entries(init.params ?? {})) url.searchParams.set(key, value)
	const headers: Record<string, string> = {}
	if (session) headers.authorization = `Bearer ${session.accessJwt}`
	let body: BodyInit | undefined
	if (init.bytes) {
		headers['content-type'] = init.type ?? 'application/octet-stream'
		body = init.bytes as Uint8Array<ArrayBuffer>
	} else if (init.body !== undefined) {
		headers['content-type'] = 'application/json'
		body = JSON.stringify(init.body)
	}
	const response = await fetch(url, { method, headers, body })
	if (!response.ok) {
		const error = (await response.json().catch(() => ({}))) as { error?: string; message?: string }
		throw new RepoError({ status: response.status, error: error.error, message: error.message })
	}
	return response
}

function fetchRepo(session: Session): SiteRepo<JsonBlobRef> & SiteBlobSource {
	return {
		did: session.did,
		async getRecord(collection, rkey) {
			const response = await xrpc(session, 'GET', 'com.atproto.repo.getRecord', {
				params: { repo: session.did, collection, rkey },
			})
			const data = (await response.json()) as { cid: string; value: unknown }
			return { cid: data.cid, value: data.value }
		},
		async putRecord(collection, rkey, record, options = {}) {
			const body = {
				repo: session.did,
				collection,
				rkey,
				record,
				...(options.swapRecord !== undefined && { swapRecord: options.swapRecord }),
			}
			return (await (await xrpc(session, 'POST', 'com.atproto.repo.putRecord', { body })).json()) as {
				uri: string
				cid: string
			}
		},
		async deleteRecord(collection, rkey, options = {}) {
			const body = {
				repo: session.did,
				collection,
				rkey,
				...(options.swapRecord !== undefined && { swapRecord: options.swapRecord }),
			}
			await xrpc(session, 'POST', 'com.atproto.repo.deleteRecord', { body })
		},
		async uploadBlob(bytes, mimeType) {
			const response = await xrpc(session, 'POST', 'com.atproto.repo.uploadBlob', { bytes, type: mimeType })
			const { blob } = (await response.json()) as { blob: JsonBlobRef }
			return { blob, cid: blob.ref.$link }
		},
		async getBlob(cid) {
			const response = await xrpc(null, 'GET', 'com.atproto.sync.getBlob', { params: { did: session.did, cid } })
			return new Uint8Array(await response.arrayBuffer())
		},
	}
}

async function listRecords(session: Session, collection: string): Promise<Array<{ uri: string; value: any }>> {
	const records: Array<{ uri: string; value: any }> = []
	let cursor: string | undefined
	do {
		const params: Record<string, string> = { repo: session.did, collection, limit: '100' }
		if (cursor) params.cursor = cursor
		const page = (await (await xrpc(session, 'GET', 'com.atproto.repo.listRecords', { params })).json()) as {
			records: typeof records
			cursor?: string
		}
		records.push(...page.records)
		cursor = page.records.length > 0 ? page.cursor : undefined
	} while (cursor)
	return records
}

// --- the generated site ---

const encoder = new TextEncoder()

function siteFile(path: string, body: string, mimeType: string): SiteFile & { bytes: Uint8Array } {
	const bytes = encoder.encode(body)
	return {
		path,
		size: bytes.byteLength,
		mimeType,
		bytes,
		source: { arrayBuffer: async () => bytes.slice().buffer, text: async () => body },
	}
}

function generateSite(version: number) {
	const files = [
		siteFile('index.html', `<!doctype html><title>e2e</title><p>version ${version}</p>`, 'text/html'),
		siteFile('style.css', `body { color: #${version}${version}${version}; }`, 'text/css'),
		siteFile('_redirects', '/old /index.html 301', 'text/plain'),
		siteFile('data/site.json', JSON.stringify({ version: 1 }), 'application/json'),
	]
	for (let i = 0; i < 520; i++)
		files.push(
			siteFile(
				`assets/icons/icon-${String(i).padStart(3, '0')}-${'g'.repeat(60)}.svg`,
				`<svg xmlns="http://www.w3.org/2000/svg"><text>${i}</text></svg>`,
				'image/svg+xml',
			),
		)
	for (let i = 0; i < 230; i++)
		files.push(siteFile(`assets/docs/page-${i}.html`, `<p>doc ${i}${i === 7 ? ` v${version}` : ''}</p>`, 'text/html'))
	for (let i = 0; i < 40; i++) files.push(siteFile(`notes-${i}.txt`, `note ${i}`, 'text/plain'))
	if (version > 1) files.push(siteFile('added.txt', 'new in v2', 'text/plain'))
	return files
}

/** The blob CID each file must end up with: gzip level 9 for compressible types, raw bytes otherwise. */
function expectedCids(files: ReturnType<typeof generateSite>): Map<string, string> {
	const raw = new Set(['_redirects'])
	return new Map(
		files.map((file) => {
			const bytes = raw.has(file.path) ? file.bytes : gzipSync(file.bytes, { level: 9 })
			return [file.path, computeCIDFromDigest(createHash('sha256').update(bytes).digest())]
		}),
	)
}

/** Expand a site's records the way hosting does: path -> blob CID. */
async function servedFiles(session: Session, siteName: string): Promise<Map<string, string>> {
	const repo = fetchRepo(session)
	const root = (await repo.getRecord('place.wisp.fs', siteName)).value as { root: any }
	const expanded = await expandSubfs(root.root, {
		rootOwnerDid: session.did,
		fetchSubfsRecord: async (subject) => {
			const response = await xrpc(null, 'GET', 'com.atproto.repo.getRecord', {
				params: { repo: subject.repo, collection: subject.collection, rkey: subject.rkey },
			})
			return ((await response.json()) as { value: unknown }).value
		},
	})
	const files = new Map<string, string>()
	const walk = (directory: any, prefix: string) => {
		for (const entry of directory.entries) {
			const path = prefix ? `${prefix}/${entry.name}` : entry.name
			if (entry.node.type === 'file') files.set(path, extractBlobCid(entry.node.blob) ?? '?')
			else if (entry.node.type === 'directory') walk(entry.node, path)
		}
	}
	walk(expanded.root, '')
	return files
}

function sameMap(left: Map<string, string>, right: Map<string, string>): boolean {
	return left.size === right.size && [...left].every(([key, value]) => right.get(key) === value)
}

async function siteRecordCounts(session: Session, siteName: string) {
	const subfs = await listRecords(session, 'place.wisp.subfs')
	const fs = await listRecords(session, 'place.wisp.fs')
	const settings = await listRecords(session, 'place.wisp.settings')
	return {
		fs: fs.filter((record) => record.uri.endsWith(`/${siteName}`)).length,
		subfs: subfs.length,
		settings: settings.filter((record) => record.uri.endsWith(`/${siteName}`)).length,
	}
}

// --- run ---

const aliceAgent = new AtpAgent({ service: PDS })
await aliceAgent.login({ identifier: accounts.ALICE_HANDLE!, password: accounts.ALICE_APP_PASSWORD! })
const alice: Session = { did: aliceAgent.session!.did, accessJwt: aliceAgent.session!.accessJwt }
log(`alice ${alice.did} signed in with an app password; site ${SITE}`)

const bobMain = new AtpAgent({ service: PDS })
await bobMain.login({ identifier: accounts.BOB_HANDLE!, password: accounts.BOB_PASSWORD! })
const appPasswordName = `site-records-e2e-${Date.now()}`
const { data: bobAppPassword } = await bobMain.com.atproto.server.createAppPassword({ name: appPasswordName })
const bobAgent = new AtpAgent({ service: PDS })
await bobAgent.login({ identifier: accounts.BOB_HANDLE!, password: bobAppPassword.password })
const bob: Session = { did: bobAgent.session!.did, accessJwt: bobAgent.session!.accessJwt }
log(`bob ${bob.did} signed in with app password "${appPasswordName}"`)

const bobSubfsBefore = (await listRecords(bob, 'place.wisp.subfs')).length
const aliceSubfsBefore = (await listRecords(alice, 'place.wisp.subfs')).length

try {
	log('\n1. deploy v1 to alice (server adapter: Agent + node codec)')
	const v1 = generateSite(1)
	let started = Date.now()
	const first = await deploySite({
		repo: agentSiteRepo(aliceAgent, alice.did),
		codec: nodeSiteCodec,
		siteName: SITE,
		files: v1,
		concurrency: 4,
	})
	log(`   deployed in ${Date.now() - started} ms`, first)
	const aliceV1 = await siteRecordCounts(alice, SITE)
	log('   alice records', { ...aliceV1, subfs: aliceV1.subfs - aliceSubfsBefore })
	check(aliceV1.subfs - aliceSubfsBefore >= 2, 'the site was split into SubFS records')
	const aliceSubfsValues = (await listRecords(alice, 'place.wisp.subfs')).map((record) => JSON.stringify(record.value))
	check(
		aliceSubfsValues.some((value) => value.includes('"place.wisp.subfs#subfs"')),
		'some SubFS records nest others',
	)
	check(first.uploadedCount === v1.length && first.reusedCount === 0, 'every file was uploaded once')
	check(
		sameMap(await servedFiles(alice, SITE), expectedCids(v1)),
		'expanded file list and every blob CID match the files',
	)

	log('\n2. redeploy v2 (3 changed files, 1 added) to alice')
	const v2 = generateSite(2)
	started = Date.now()
	const second = await deploySite({
		repo: agentSiteRepo(aliceAgent, alice.did),
		codec: nodeSiteCodec,
		siteName: SITE,
		files: v2,
		concurrency: 4,
	})
	log(`   deployed in ${Date.now() - started} ms`, second)
	check(
		second.uploadedCount === 4 && second.reusedCount === v2.length - 4,
		'only the 4 changed or new files were uploaded',
	)
	check(
		second.detachedSubfsDeleted === aliceV1.subfs - aliceSubfsBefore,
		"v1's SubFS records were deleted after the commit",
	)
	check(sameMap(await servedFiles(alice, SITE), expectedCids(v2)), 'v2 file list and blob CIDs match')
	const aliceV2 = await siteRecordCounts(alice, SITE)
	log('   alice records', { ...aliceV2, subfs: aliceV2.subfs - aliceSubfsBefore })

	await aliceAgent.com.atproto.repo.putRecord({
		repo: alice.did,
		collection: 'place.wisp.settings',
		rkey: SITE,
		record: { $type: 'place.wisp.settings', directoryListing: false, cleanUrls: true, indexFiles: ['index.html'] },
	})

	log('\n3. copy alice -> bob (fetch adapter, JSON blob refs)')
	const aliceRecordsBefore = JSON.stringify(
		await Promise.all(
			['place.wisp.fs', 'place.wisp.subfs', 'place.wisp.settings'].map((collection) => listRecords(alice, collection)),
		),
	)
	started = Date.now()
	const copied = await copySite({
		source: fetchRepo(alice),
		destination: fetchRepo(bob),
		siteName: SITE,
		ifExists: 'refuse',
		concurrency: 4,
	})
	log(`   copied in ${Date.now() - started} ms`, copied)
	const aliceServed = await servedFiles(alice, SITE)
	const bobServed = await servedFiles(bob, SITE)
	check(sameMap(bobServed, aliceServed), `bob serves the same ${bobServed.size} paths with the same blob CIDs`)
	check(copied.blobsCopied === new Set(aliceServed.values()).size, 'every distinct blob was transferred')
	const bobRoot = (await fetchRepo(bob).getRecord('place.wisp.fs', SITE)).value
	check(!JSON.stringify(bobRoot).includes(alice.did), "bob's root references none of alice's records")
	const bobSettings = (await fetchRepo(bob).getRecord('place.wisp.settings', SITE)).value
	check(
		JSON.stringify(bobSettings) ===
			JSON.stringify((await fetchRepo(alice).getRecord('place.wisp.settings', SITE)).value),
		'settings copied',
	)
	const sample = [...new Set(bobServed.values())].slice(0, 25)
	for (const cid of sample) {
		const bytes = await fetchRepo(bob).getBlob(cid)
		if (computeCIDFromDigest(createHash('sha256').update(bytes).digest()) !== cid)
			throw new Error(`blob ${cid} in bob hashes differently`)
	}
	check(true, `${sample.length} blobs downloaded back from bob hash to their CIDs`)
	const aliceRecordsAfter = JSON.stringify(
		await Promise.all(
			['place.wisp.fs', 'place.wisp.subfs', 'place.wisp.settings'].map((collection) => listRecords(alice, collection)),
		),
	)
	check(aliceRecordsAfter === aliceRecordsBefore, "alice's records are unchanged by the copy")
	const refused = await copySite({
		source: fetchRepo(alice),
		destination: fetchRepo(bob),
		siteName: SITE,
		ifExists: 'refuse',
	}).catch((error) => error)
	check(refused?.kind === 'conflict', 'copying again with ifExists: refuse fails with conflict')

	log('\n4. remove from alice (server adapter)')
	const removedAlice = await removeSite({ repo: agentSiteRepo(aliceAgent, alice.did), siteName: SITE })
	log('   removed', removedAlice)
	const aliceAfter = await siteRecordCounts(alice, SITE)
	check(
		aliceAfter.fs === 0 && aliceAfter.settings === 0 && aliceAfter.subfs === aliceSubfsBefore,
		'alice has no root, settings or SubFS records of the site left',
	)
	check(sameMap(await servedFiles(bob, SITE), aliceServed), 'bob still serves the copy')
} finally {
	log('\n5. clean up bob')
	const removedBob = await removeSite({ repo: fetchRepo(bob), siteName: SITE }).catch((error) => error)
	log('   removed', removedBob)
	const bobAfter = await siteRecordCounts(bob, SITE)
	await removeSite({ repo: agentSiteRepo(aliceAgent, alice.did), siteName: SITE }).catch(() => undefined)
	await bobMain.com.atproto.server.revokeAppPassword({ name: appPasswordName })
	check(
		bobAfter.fs === 0 && bobAfter.settings === 0 && bobAfter.subfs === bobSubfsBefore,
		'bob has no records of the site left',
	)
	log(`   revoked bob's app password "${appPasswordName}"`)
}
log('\nALL CHECKS PASSED')
