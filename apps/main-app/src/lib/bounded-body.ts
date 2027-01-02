/** The body as text, or null when it is longer than `maxBytes`. */
export const readBoundedBody = async (request: Request, maxBytes: number): Promise<string | null> => {
	const declared = Number(request.headers.get('content-length') ?? '0')
	if (declared > maxBytes) return null
	const reader = request.body?.getReader()
	if (!reader) return ''
	const chunks: Uint8Array[] = []
	let total = 0
	for (;;) {
		const { done, value } = await reader.read()
		if (done) break
		total += value.byteLength
		if (total > maxBytes) {
			await reader.cancel()
			return null
		}
		chunks.push(value)
	}
	return Buffer.concat(chunks).toString('utf8')
}
