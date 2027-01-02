import { expect, test } from 'bun:test'
import { parseLink } from './links'

const DID = 'did:plc:aaaaaaaaaaaaaaaaaaaaaaaa'

test('parseLink knows every address a site answers at, however it was typed', () => {
	const cases: [string, ReturnType<typeof parseLink>][] = [
		['https://bad.wisp.place/a/b.jpg?x=1#y', { by: 'claim', domain: 'bad.wisp.place', rkey: null, path: 'a/b.jpg' }],
		['  BAD.wisp.place. ', { by: 'claim', domain: 'bad.wisp.place', rkey: null, path: '' }],
		['http://shop.example:8080/%C3%A9.png', { by: 'custom', domain: 'shop.example', path: 'é.png' }],
		['shop.example/%zz', { by: 'custom', domain: 'shop.example', path: '%zz' }],
		[`https://sites.wisp.place/${DID}/shop/img/1.png`, { by: 'owner', owner: DID, rkey: 'shop', path: 'img/1.png' }],
		['sites.wisp.place/alice.test', { by: 'owner', owner: 'alice.test', rkey: null, path: '' }],
		[
			'https://my-blog--alice.sites.wisp.place/x',
			{ by: 'claim', domain: 'alice.wisp.place', rkey: 'my-blog', path: 'x' },
		],
		[
			'https://pr-ab12cd3-alice.preview.example/x',
			{ by: 'claim', domain: 'alice.wisp.place', rkey: 'pr-ab12cd3', path: 'x' },
		],
		['https://0123456789abcdef.dns.wisp.place/', { by: 'hash', hash: '0123456789abcdef', path: '' }],
		[`at://${DID}/place.wisp.fs/shop`, { by: 'owner', owner: DID, rkey: 'shop', path: '' }],
		[DID, { by: 'owner', owner: DID, rkey: null, path: '' }],
	]
	for (const [typed, target] of cases) expect([typed, parseLink(typed)]).toEqual([typed, target])
	for (const typed of [
		'',
		'the casino one',
		'javascript:alert(1)',
		'ftp://a.example/',
		'localhost',
		'https://',
		'sites.wisp.place/a%00/b',
	])
		expect([typed, parseLink(typed)]).toEqual([typed, null])
})
