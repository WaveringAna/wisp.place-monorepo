import { defineLexiconConfig } from '@atcute/lex-cli'

export default defineLexiconConfig({
	generate: {
		files: ['../../../lexicons/*.json'],
		outdir: 'src/atcute/lexicons',
		// The output directory holds nothing but generated modules.
		clean: true,
	},
})
