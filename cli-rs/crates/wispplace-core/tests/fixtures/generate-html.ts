/**
 * Writes html.json: `[html, basePath, rewritten | null]`, null where the TypeScript rewriter throws.
 * Run from the repository root: bun cli-rs/crates/wispplace-core/tests/fixtures/generate-html.ts
 */
import { join } from 'node:path'
import { rewriteHtmlPaths } from '../../../../../packages/@wispplace/fs-utils/src/html-rewriter'

const BASE = '/did:plc:abc123/mysite/'
const URLS = [
	'/a.png',
	'/',
	'//cdn/x',
	'/a b',
	'/a?b=1&c',
	'/a?',
	'/a#',
	'/a#b c',
	'/a?q#h',
	'/../x',
	'/a/./b/../c',
	'/%2e%2e/x',
	'/%zz',
	'/\\evil',
	'/\\',
	'/a\\b',
	'/a^b|c`d',
	'/{x}[y]',
	'/é/☃',
	'/😀.png',
	'/a\tb\nc',
	'/a"b',
	"/a'b",
	'/a&amp;b',
	'/a;b,c',
	'/did:plc:abc123/mysite/x',
	'/did:plc:abc123/mysite',
	'/.well-known/x',
	'/a/..',
	'/x?é="q"',
	"/x?it's",
	'/x#`<',
	'./r',
	'../r',
	'r',
	'#h',
	'https://x/y',
	'data:,x',
	'',
	'/\u007f',
	'/a%20b',
	'/a//b',
	'/@v/~u/(1)/$!*+=',
	'/a:80',
	'/x?a^b|{}',
]
const ATTRS = [
	'src',
	'href',
	'action',
	'data',
	'poster',
	'srcset',
	'SRC',
	'HrEf',
	'data-src',
	'xlink:href',
	'xsrc',
	'data-href',
	'class',
	'ſrc',
	'éhref',
]
const SPACES = ['', ' ', '\n', '\u00a0', '\ufeff', '\u0085']
const TEXTS = [
	'',
	'text',
	'<!-- <a href="/c"> -->',
	'<!-->',
	'<script>f("/x"); a = "<a href=\\"/y\\">"</script >',
	'<STYLE>url(/x)</style\n>',
	'<script src="/s.js" /><img src="/after">',
	'<script/>',
	'</script>',
	'< a href="/sp">',
	'<script>',
	'<scripty src=/z>',
	'</ script>',
	'<a',
	'>',
	'=',
	'é',
]

let state = 0x2545f491
const random = (limit: number): number => {
	state ^= state << 13
	state ^= state >>> 17
	state ^= state << 5
	return (state >>> 0) % limit
}
const pick = <T>(values: readonly T[]): T => values[random(values.length)] as T

function attribute(): string {
	const name = pick(ATTRS)
	const srcset = name.toLowerCase() === 'srcset' && random(3) > 0
	const value = srcset
		? Array.from({ length: 1 + random(3) }, () => pick(URLS) + pick(['', ' 2x', '  100w ', '\t1x'])).join(
				pick([',', ', ', ' ,']),
			)
		: pick(URLS)
	const quote = pick(['"', '"', '"', "'", ''])
	return `${name}${pick(SPACES)}=${pick(SPACES)}${quote}${value}${random(40) ? quote : ''}`
}

const inputs = URLS.flatMap((url) => [`<a href="${url}">`, `<img srcset='${url} 2x'>`, `<a href=${url}>`])
for (let i = 0; i < 1500; i++) {
	const parts = Array.from({ length: 1 + random(4) }, () =>
		random(3) === 0
			? pick(TEXTS)
			: `<${pick(['a', 'img', 'x-y'])}${pick([' ', '\n', '/'])}${attribute()} ${attribute()}${pick(['', ' /'])}>`,
	)
	inputs.push(parts.join(''))
}

const cases = await Promise.all(
	inputs.map(async (html, index) => {
		const base = index % 7 === 0 ? '/bunny.test/site' : BASE
		return [html, base, await rewriteHtmlPaths(html, base).catch(() => null)]
	}),
)
await Bun.write(
	join(import.meta.dir, 'html.json'),
	`[\n${cases.map((entry) => JSON.stringify(entry)).join(',\n')}\n]\n`,
)
