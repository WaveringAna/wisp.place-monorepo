import { aborted } from './errors'

/**
 * Run `operation` over `items` with at most `limit` in flight. The first
 * failure stops new items from starting; in-flight ones finish, then it is
 * rethrown.
 */
export async function runBounded<T>(
	items: readonly T[],
	limit: number,
	operation: (item: T, index: number) => Promise<void>,
): Promise<void> {
	let nextIndex = 0
	let failure: { error: unknown } | undefined
	const workerCount = Math.min(Math.max(1, Math.floor(limit) || 1), items.length)
	const worker = async () => {
		while (!failure) {
			const index = nextIndex++
			if (index >= items.length) return
			try {
				await operation(items[index]!, index)
			} catch (error) {
				failure ??= { error }
			}
		}
	}
	await Promise.all(Array.from({ length: workerCount }, worker))
	if (failure) throw failure.error
}

/** Resolve after `ms`, or reject with an `aborted` error as soon as `signal` fires. */
export function sleep(ms: number, signal?: AbortSignal): Promise<void> {
	return new Promise((resolve, reject) => {
		if (signal?.aborted) return reject(aborted())
		const onAbort = () => {
			clearTimeout(timer)
			reject(aborted())
		}
		const timer = setTimeout(() => {
			signal?.removeEventListener('abort', onAbort)
			resolve()
		}, ms)
		signal?.addEventListener('abort', onAbort, { once: true })
	})
}

const S32 = '234567abcdefghijklmnopqrstuvwxyz'
let lastTimestamp = 0
const clockId = Math.floor(Math.random() * 1024)

function s32(value: number, length: number): string {
	let encoded = ''
	let remaining = value
	while (remaining > 0) {
		encoded = S32[remaining % 32] + encoded
		remaining = Math.floor(remaining / 32)
	}
	return encoded.padStart(length, '2')
}

/**
 * A fresh record key in the AT Protocol TID format (what `@atproto/common-web`
 * `TID.nextStr()` returns): 53 bits of microseconds, strictly increasing within
 * this process, then a 10-bit clock id, base32-sortable.
 */
export function nextTid(): string {
	const now = Date.now() * 1000
	lastTimestamp = now > lastTimestamp ? now : lastTimestamp + 1
	return s32(lastTimestamp, 11) + s32(clockId, 2)
}
