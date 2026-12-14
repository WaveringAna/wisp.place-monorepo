/**
 * The gzip the dashboard uploads with: the Rust CLI's own compressor (cli-rs/crates/wispplace-gzip)
 * built to WebAssembly. A deploy uploads a file only when its compressed bytes are not already in
 * the site, so every client has to produce the same bytes for the same file. A JavaScript deflate
 * does not (measured: fflate and pako differ from zlib on nearly every real file), which would
 * upload every text file again whenever someone switched between the CLI and this page.
 *
 * The module is built by cli-rs/scripts/build-gzip-wasm.sh and committed beside this file.
 */

/** What the module exports: see cli-rs/crates/wispplace-gzip-wasm. */
export interface GzipExports {
	memory: WebAssembly.Memory
	wisp_alloc(len: number): number
	wisp_free(pointer: number, len: number): void
	wisp_gzip(input: number, len: number, outputLen: number): number
}

export type Gzip = (bytes: Uint8Array) => Uint8Array

/** Bytes of a `usize` in the module's 32-bit address space. */
const USIZE = 4

/** `gzip` over an instantiated module. Everything it allocates in the module it releases before returning. */
export const gzipWith =
	({ memory, wisp_alloc, wisp_free, wisp_gzip }: GzipExports): Gzip =>
	(bytes) => {
		const input = wisp_alloc(bytes.length) >>> 0
		const lengthSlot = wisp_alloc(USIZE) >>> 0
		try {
			new Uint8Array(memory.buffer, input, bytes.length).set(bytes)
			const output = wisp_gzip(input, bytes.length, lengthSlot) >>> 0
			if (output === 0) throw new Error('could not compress the file')
			// Read only now: the call may have grown the memory, which replaces its buffer.
			const length = new DataView(memory.buffer).getUint32(lengthSlot, true)
			try {
				return new Uint8Array(memory.buffer, output, length).slice()
			} finally {
				wisp_free(output, length)
			}
		} finally {
			wisp_free(input, bytes.length)
			wisp_free(lengthSlot, USIZE)
		}
	}

/** Compiles the module from its bytes. */
export async function instantiateGzip(module: BufferSource): Promise<Gzip> {
	const instance = await WebAssembly.instantiate(await WebAssembly.compile(module))
	return gzipWith(instance.exports as unknown as GzipExports)
}
