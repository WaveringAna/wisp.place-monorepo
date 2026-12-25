// Resolves the AT Protocol libraries through the shared firehose package.

import { createRequire } from 'node:module'
import { computeCID } from '../../packages/@wispplace/atproto-utils/src/blob.ts'

const stream = createRequire(`${process.cwd()}/packages/@wispplace/bun-firehose/package.json`)
const at = createRequire(stream.resolve('@atproto/repo'))
const { Secp256k1Keypair } = at('@atproto/crypto')
const { Repo, MemoryBlockstore, blocksToCarFile, cidForRecord } = stream('@atproto/repo')
const { encode } = stream('@atproto/lex-cbor')
const { jsonToLex } = at('@atproto/lexicon')

export const did = 'did:plc:aaaaaaaaaaaaaaaaaaaaaaaa'
export const site = 'demo'
export const fs = 'place.wisp.fs'
export const settings = 'place.wisp.settings'
const subfs = 'place.wisp.subfs'
const createdAt = '2026-01-01T00:00:00.000Z'
// 'p { color: green; }' as Bun 1.4.4 gzips it on Linux. The header differs on other systems, and with it the CID.
const stylesheet = Buffer.from('H4sIAAAAAAAAAytQqFZIzs/JL7JSSC9KTc2zVqgFAJIjr8UTAAAA', 'base64')
export const config = {
	$type: settings,
	directoryListing: true,
	cleanUrls: true,
	headers: [
		{ name: 'X-Site', value: 'test' },
		{ name: 'Set-Cookie', value: 'a=b' },
		{ $type: 'place.wisp.settings#customHeader', name: 'X-Asset', value: 'yes', path: '/*.css', extra: 'kept' },
	],
}
export async function fixture({ recovery = false, holdSite, holdBlob } = {}) {
	const key = await Secp256k1Keypair.create()
	const storage = new MemoryBlockstore()
	const blobs = new Map()
	const records = new Map()
	const peers = new Set()
	const cursors = []
	const gets = []
	const frames = []
	let failedLookups = 0
	let repo
	const server = Bun.serve({
		hostname: '127.0.0.1',
		port: 0,
		async fetch(req, server) {
			const { pathname, searchParams: args } = new URL(req.url)
			if (server.upgrade(req, { data: Number(args.get('cursor') || 0) })) return
			if (holdSite && decodeURIComponent(pathname) === `/${did}` && failedLookups < 2) {
				failedLookups++
				return new Response(null, { status: 503 })
			}
			if (decodeURIComponent(pathname) === `/${did}`)
				return Response.json({
					id: did,
					alsoKnownAs: ['at://fixture.test'],
					verificationMethod:
						recovery && frames.length === 1
							? []
							: [
									{
										id: `${did}#atproto`,
										type: 'Multikey',
										controller: did,
										publicKeyMultibase: key.did().slice(8),
									},
								],
					service: [{ id: '#atproto_pds', type: 'AtprotoPersonalDataServer', serviceEndpoint: server.url.origin }],
				})
			if (pathname.endsWith('.getBlob')) {
				const cid = args.get('cid')
				gets.push(cid)
				await holdBlob?.(blobs.get(cid))
				if (blobs.has(cid)) return new Response(blobs.get(cid))
			}
			if (pathname.endsWith('.getRecord')) {
				if (holdSite && args.get('collection') === fs && args.get('rkey') === site) await holdSite()
				const row = records.get(`${args.get('collection')}/${args.get('rkey')}`)
				if (row) return Response.json(row)
			}
			return Response.json({ error: 'RecordNotFound', message: 'Could not locate record' }, { status: 400 })
		},
		websocket: {
			open(ws) {
				peers.add(ws)
				cursors.push(ws.data)
				for (const frame of frames.slice(ws.data)) ws.send(frame)
			},
			close(ws) {
				peers.delete(ws)
			},
			message() {},
		},
	})
	function file(name, data, mimeType, encoding) {
		const content = Buffer.from(data)
		const cid = computeCID(content)
		blobs.set(cid, content)
		const blob = { $type: 'blob', ref: { $link: cid }, mimeType, size: content.byteLength }
		return { name, node: { type: 'file', blob, mimeType, ...(encoding ? { encoding } : {}) } }
	}
	function manifest(version) {
		const entries = [
			file('index.html', `<a href="/about">home ${version}</a>`, 'text/html'),
			file('about.html', 'about', 'text/html'),
			file('file.bin', Buffer.alloc(65536, 42), 'application/octet-stream'),
			file('theme.css', stylesheet, 'text/css', 'gzip'),
			file('café.txt', 'café', 'text/plain'),
			file('_redirects', version === 3 ? '/move / 302\n' : '/move /about 301\n/inside /about.html 200\n', 'text/plain'),
			{ name: 'sub', node: { type: 'subfs', flat: false, subject: `at://${did}/${subfs}/child` } },
		]
		if (recovery) {
			const movie = Buffer.alloc(2 * 1024 * 1024)
			movie.write('tail', movie.length - 4)
			entries.push(
				file('movie.bin', movie, 'application/octet-stream'),
				file('404.html', 'whole error page', 'text/html'),
			)
		}
		if (version === 1) entries.push(file('gone.txt', 'gone', 'text/plain'))
		for (const entry of entries) entry.node.$type = `${fs}#${entry.node.type}`
		return { $type: fs, site, createdAt, root: { type: 'directory', entries } }
	}
	const child = {
		$type: subfs,
		createdAt,
		root: { type: 'directory', entries: [file('a.txt', 'nested', 'text/plain')] },
	}
	async function commit(writes) {
		const ops = [],
			changes = []
		for (const [collection, value, rkey = site] of writes) {
			const path = `${collection}/${rkey}`
			const action = !value ? 'delete' : records.has(path) ? 'update' : 'create'
			const record = value && jsonToLex(value)
			const cid = record ? await cidForRecord(record) : null
			if (record) records.set(path, { uri: `at://${did}/${path}`, cid: String(cid), value })
			else records.delete(path)
			changes.push({ collection, rkey, action, record })
			ops.push({ action, path, cid })
		}
		const data = repo ? await repo.formatCommit(changes, key) : await Repo.formatInitCommit(storage, did, key, changes)
		repo = repo ? await repo.applyCommit(data) : await Repo.createFromCommit(storage, data)
		const blocks = await blocksToCarFile(data.cid, data.relevantBlocks)
		const payload = {
			seq: frames.length + 1,
			repo: did,
			commit: data.cid,
			rev: data.rev,
			rebase: false,
			tooBig: false,
			since: data.since,
			blobs: [],
			time: new Date().toISOString(),
			blocks,
			ops:
				recovery && frames.length === 1 ? [{ action: 'create', path: 'app.bsky.feed.post', cid: null }, ...ops] : ops,
		}
		const frame = Buffer.concat([encode({ op: 1, t: '#commit' }), encode(payload)])
		frames.push(frame)
		for (const ws of peers) ws.send(frame)
		return ops.map((op) => String(op.cid))
	}
	return {
		url: server.url.origin,
		connected: () => peers.size > 0,
		failedLookups: () => failedLookups,
		cursors,
		stop: () => server.stop(true),
		gets,
		commit,
		deploy: () =>
			commit([
				[fs, manifest(1)],
				[settings, config],
				[subfs, child, 'child'],
			]),
		shared: (version = 1) =>
			commit([
				[fs, { ...manifest(version), site: 'doc.v2' }, 'doc.v2'],
				[settings, config, 'doc.v2'],
			]),
		update: (version = 2) => commit([[fs, manifest(version)]]),
	}
}
