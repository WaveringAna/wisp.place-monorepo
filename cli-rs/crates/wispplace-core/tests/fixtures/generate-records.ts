// Run from the repository root: bun cli-rs/crates/wispplace-core/tests/fixtures/generate-records.ts
import { createRequire } from 'node:module'
import { join } from 'node:path'
import { parseLexiconJson, parseWispTreeJson } from '../../../../../packages/@wispplace/lexicons/src/public-json'
import * as fs from '../../../../../packages/@wispplace/lexicons/src/types/place/wisp/fs'
import * as settings from '../../../../../packages/@wispplace/lexicons/src/types/place/wisp/settings'
import * as subfs from '../../../../../packages/@wispplace/lexicons/src/types/place/wisp/subfs'

const scale = Number(process.argv[2] ?? 1)
const stream = createRequire(`${process.cwd()}/packages/@wispplace/bun-firehose/package.json`)
const lexicons = createRequire(`${process.cwd()}/packages/@wispplace/lexicons/package.json`)
const syntax = createRequire(lexicons.resolve('@atproto/lexicon'))('@atproto/syntax')
const { isDatetimeStringLenient, isAtUriString } = syntax
const { CID } = stream('@atproto/lex-data')

let seed = 20261223
const random = () => {
	seed = (Math.imul(seed, 1103515245) + 12345) & 0x7fffffff
	return seed / 0x7fffffff
}
const pick = <T>(items: readonly T[]): T => items[Math.floor(random() * items.length)] as T
const attempt = (check: () => boolean) => {
	try {
		return check()
	} catch {
		return false
	}
}
const mutate = (text: string, alphabet: string) => {
	const at = Math.floor(random() * (text.length + 1))
	const char = pick([...alphabet])
	const kind = random()
	if (kind < 0.4) return text.slice(0, at) + char + text.slice(at + 1)
	if (kind < 0.7) return text.slice(0, at) + text.slice(at + 1)
	return text.slice(0, at) + char + text.slice(at)
}
const fuzz = (seeds: string[], alphabet: string, rounds: number) => {
	const all = new Set(seeds)
	for (let i = 0; i < rounds * scale; i++) {
		let text = pick(seeds)
		for (let n = 1 + Math.floor(random() * 2); n > 0; n--) text = mutate(text, alphabet)
		all.add(text)
	}
	return [...all]
}

const dates = [
	'2026-01-31',
	'2024-02-29',
	'2023-02-29',
	'1900-02-29',
	'2000-02-29',
	'0000-01-01',
	'0000-02-29',
	'9999-12-31',
	'2024.02.29',
	'20240229',
	'2024/04/31',
	'2024-13-01',
	'2024-00-10',
	'2024-06-00',
]
const times = [
	'00:00:00',
	'23:59:59.999',
	'24:00:00',
	'24:00:59',
	'24:01:00',
	'12:30',
	'1230',
	'123059',
	'12:30:60',
	'12:30:61',
	'12:30:59.1234567890123',
	'12:30:59,5',
	'12.30.59',
	'12:30:99',
]
const zones = [
	'',
	'Z',
	'z',
	'+00:00',
	'-00:00',
	'+05:30',
	'+0530',
	'+05:45',
	'+01:45',
	'-10:00',
	'-03:30',
	'+14:00',
	'+14:30',
	'-12:00',
	'-13:00',
	'+23:59',
	'+24:00',
	'+02:40',
	'+02:45',
	'ZT',
]
const datetime = fuzz(
	dates.flatMap((d) => times.flatMap((t) => zones.map((z) => `${d}T${t}${z}`))).filter(() => random() < 0.05 * scale),
	'0123456789:-+.TZ /',
	250,
)
datetime.push('', 'T', '2026-01-01', '2026-01-01 00:00:00Z', 'yesterday')

const did = 'did:plc:abcdefghijklmnopqrstuvwx'
const atUri = fuzz(
	[
		`at://${did}/place.wisp.subfs/abc`,
		'at://alice.test/place.wisp.subfs/abc',
		`at://${did}`,
		`at://${did}/place.wisp.subfs`,
		'at://did:web:host%3A443/a.b.c/r',
		`at://${did}/a.b.c/r#/x/y`,
		`at://${did}/a.b.c/r#/%E2%82%AC`,
		`at://${did}/a.b.c/r#/%FF`,
		`at://${did}/a.b.c/r?q=1`,
		`at://${did}/a.b.c/r/`,
		`at://${did}/a.b.c/..`,
		'at://a.1b/a.b.c/r',
		`at://${did}/a.b/r`,
		`at://${did}/a.b.c-d/r`,
	],
	"abcZ019._~:@!$&'()*+,;=%/\\[]#?-é ",
	250,
)
const raw = 'bafkreie56uer6qjm7mqckb52xtd3mecy77t5axnumzdcnhjzpcwiin6zue'
const cid = fuzz(
	[
		raw,
		'bafyreib2rxk3rybloqtqwbohwaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
		'QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWWjwfv',
		raw.toUpperCase(),
		`f${raw}`,
		'',
	],
	'abcxyz234567QZ01',
	60,
)

const values = [
	null,
	0,
	1,
	-1,
	1.5,
	5.0,
	1000,
	1001,
	1e9 + 1,
	'',
	'x',
	'é'.repeat(128),
	'x'.repeat(256),
	'x'.repeat(501),
	'x'.repeat(1001),
	true,
	false,
	[],
	{},
	'gzip',
	'br',
	'file',
	'directory',
	'subfs',
	'place.wisp.fs#file',
	'place.wisp.subfs#file',
	'lex:place.wisp.fs#file',
	'place.wisp.fs#directory',
	'#file',
	'a#b#c',
	'com.example.later',
	{ $link: raw },
	{ $link: 'nope' },
	{ $link: raw, extra: 1 },
	{ cid: raw, mimeType: 'text/plain' },
	{ cid: 'nope', mimeType: 'text/plain' },
	`at://${did}/place.wisp.subfs/abc`,
	'2026-01-01T00:00:00',
	Array(11).fill('a'),
	Array(51).fill({ name: 'a', value: 'b' }),
]
const paths = (value: any, at: string[] = []): string[][] =>
	value && typeof value === 'object'
		? [...(at.length ? [at] : []), ...Object.keys(value).flatMap((key) => paths(value[key], [...at, key]))]
		: [at]
const mutants = (base: any, rounds: number) => {
	const all = [base]
	for (let i = 0; i < rounds * scale; i++) {
		const copy = structuredClone(base)
		const at = pick(paths(copy))
		const key = at.pop() as string
		const parent = at.reduce((node, step) => node[step], copy)
		const kind = random()
		if (kind < 0.25) Array.isArray(parent) ? parent.splice(Number(key), 1) : delete parent[key]
		else if (kind < 0.35)
			parent[pick(['$type', 'type', 'extra', 'flat', 'size', '__proto_', 'encoding'])] = pick(values)
		else parent[key] = pick(values)
		all.push(copy)
	}
	return all
}
const tree = (ns: string, typed: boolean) => {
	const node = (kind: string, rest: object) => ({ ...(typed ? { $type: `${ns}#${kind}` } : {}), type: kind, ...rest })
	const file = (name: string, rest = {}) => ({
		name,
		node: node('file', { blob: { $type: 'blob', ref: { $link: raw }, mimeType: 'text/html', size: 12 }, ...rest }),
	})
	return {
		$type: ns,
		...(ns === 'place.wisp.fs' ? { site: 'example' } : {}),
		createdAt: '2026-01-01T00:00:00.000Z',
		fileCount: 2,
		root: {
			type: 'directory',
			entries: [
				file('index.html', { encoding: 'gzip', mimeType: 'text/html', base64: true }),
				{ name: 'docs', node: node('directory', { entries: [file('a.txt')] }) },
				{ name: 'more', node: node('subfs', { subject: `at://${did}/place.wisp.subfs/abc`, flat: false }) },
			],
		},
	}
}
const treeVectors = (ns: 'place.wisp.fs' | 'place.wisp.subfs', validate: (v: unknown) => { success: boolean }) =>
	[true, false]
		.flatMap((typed) => mutants(tree(ns, typed), 50))
		.map((v) => {
			const text = JSON.stringify(v)
			return [JSON.parse(text), attempt(() => validate(parseWispTreeJson(JSON.parse(text), ns)).success)]
		})
const settingsBase = {
	$type: 'place.wisp.settings',
	directoryListing: false,
	spaMode: 'index.html',
	custom404: '404.html',
	indexFiles: ['index.html', 'a.html'],
	cleanUrls: true,
	headers: [
		{ name: 'X-A', value: 'b', path: '*.html' },
		{ name: 'X-B', value: 'c' },
	],
}

const pair = <T>(items: T[], check: (item: T) => boolean) => items.map((item) => [item, attempt(() => check(item))])
await Bun.write(
	join(import.meta.dir, 'records.json'),
	JSON.stringify({
		datetime: pair(datetime, (v) => isDatetimeStringLenient(v)),
		atUri: pair(atUri, (v) => isAtUriString(v)),
		cid: pair(cid, (v) => Boolean(CID.parse(v))),
		fs: treeVectors('place.wisp.fs', fs.validateRecord),
		subfs: treeVectors('place.wisp.subfs', subfs.validateRecord),
		settings: mutants(settingsBase, 80).map((v) => {
			const text = JSON.stringify(v)
			return [JSON.parse(text), attempt(() => settings.validateRecord(parseLexiconJson(JSON.parse(text))).success)]
		}),
	}).replaceAll('],[[', '],\n[[') + '\n',
)
