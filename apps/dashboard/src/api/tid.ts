const BASE32_SORTABLE = '234567abcdefghijklmnopqrstuvwxyz'

let lastMicros = 0
const clockId = BigInt(Math.floor(Math.random() * 1024))

/**
 * A record key in the TID format a PDS uses for its own keys: microseconds since the epoch and a
 * clock id, written so keys made later sort later. Two keys made in the same microsecond still differ.
 */
export function nextTid(now = Date.now()): string {
	lastMicros = Math.max(now * 1000, lastMicros + 1)
	let value = (BigInt(lastMicros) << 10n) | clockId
	let tid = ''
	for (let index = 0; index < 13; index++) {
		tid = (BASE32_SORTABLE[Number(value & 31n)] ?? '2') + tid
		value >>= 5n
	}
	return tid
}
