import { type Gzip, instantiateGzip } from './wasm-gzip'
import moduleUrl from './wispplace-gzip.wasm' with { type: 'file' }

export type { Gzip } from './wasm-gzip'

let loading: Promise<Gzip> | undefined

async function fetchGzip(): Promise<Gzip> {
	const response = await fetch(moduleUrl)
	if (!response.ok) throw new Error(`could not load the compressor (${response.status})`)
	return instantiateGzip(await response.arrayBuffer())
}

/** The compressor, fetched and compiled on first use and kept. A failed load is tried again on the next call. */
export function loadGzip(): Promise<Gzip> {
	loading ??= fetchGzip().catch((error: unknown) => {
		loading = undefined
		throw error
	})
	return loading
}
