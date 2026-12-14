/** A WebAssembly module imported `with { type: 'file' }`: the URL the build gave it (a path on disk under Bun). */
declare module '*.wasm' {
	const url: string
	export default url
}
