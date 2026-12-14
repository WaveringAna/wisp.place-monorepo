import { useId, useState } from 'react'
import { type RowProps, useRovingList } from '../keys'
import { WISPCTL_VERSION as VERSION } from '../recipes'
import { CHEVRON, CodeBlock, type Column, CopyButton, DetailRow, ExternalLink, Row, Section, Sheet, Tag } from '../ui'
import { ActingAsField, useActingAs } from './acting-as'
import { PreviewsSection } from './previews'

const BINARY_BASE = 'https://sites.wisp.place/nekomimi.pet/wisp-cli-binaries'

// Checksums are duplicated in binaries/index.html and docs/src/content/docs/cli.md; keep them in step.
const BINARIES = [
	{
		platform: 'macos · apple silicon',
		filename: 'wisp-cli-aarch64-darwin',
		sha256: 'afcd2434aa785a755850c91160fd6a198ae793903ccf8cea90aaa80200ca3222',
	},
	{
		platform: 'macos · intel',
		filename: 'wisp-cli-x86_64-darwin',
		sha256: 'bbda83c70e3560b07a3919cbcad745365d7132171f2ba4a5956fb1d42fe32a9c',
	},
	{
		platform: 'linux · arm64',
		filename: 'wisp-cli-aarch64-linux',
		sha256: '84743b688123d111593f80a87ce37ad1223fdace2721b1f0d89906823d97dd23',
	},
	{
		platform: 'linux · x86_64',
		filename: 'wisp-cli-x86_64-linux',
		sha256: 'df336962365008746223ac4e3d9648fc4d4ef5fcc542b856a3c13d05926cd42d',
	},
	{
		platform: 'windows · x86_64',
		filename: 'wisp-cli-x86_64-windows.exe',
		sha256: 'f694acae90276a8df83b4c2b0b3fe2c958b8edaeab72e7b96e1362442bff2b74',
	},
] as const

const LINKS = [
	{ label: 'docs', href: 'https://docs.wisp.place/cli/' },
	{ label: 'source', href: 'https://tangled.org/nekomimi.pet/wisp.place-monorepo/tree/main/cli-rs' },
	{ label: 'spindle ci', href: 'https://blog.tangled.org/ci' },
] as const

const DEPLOY_STEP = `npx --yes wispctl@${VERSION} deploy "$WISP_HANDLE" \\
        --path "$SITE_PATH" \\
        --site "$SITE_NAME" \\
        --password "$WISP_APP_PASSWORD" \\
        --yes`

const recipesFor = (handle: string) => [
	{
		title: 'deploy · pull · serve',
		snippets: [
			{
				label: 'deploy',
				code: `wispctl deploy ${handle} \\
  --path ./dist \\
  --site my-site

# https://sites.wisp.place/${handle}/my-site`,
			},
			{
				label: 'pull',
				code: `wispctl pull ${handle} \\
  --site my-site --path ./my-site`,
			},
			{
				label: 'serve with live updates',
				code: `wispctl serve ${handle} --site my-site
wispctl serve ${handle} --site my-site --port 3000
wispctl serve ${handle} --site my-site --spa`,
			},
		],
	},
	{
		title: 'domains · sites',
		snippets: [
			{
				label: 'manage',
				code: `wispctl domain claim ${handle} --domain example.com
wispctl domain claim-subdomain ${handle} --subdomain alice
wispctl domain status ${handle} --domain example.com
wispctl domain add-site ${handle} --domain example.com --site mysite
wispctl domain delete ${handle} --domain example.com
wispctl site delete ${handle} --site mysite
wispctl list domains ${handle}
wispctl list sites ${handle}`,
			},
		],
	},
	{
		title: 'deploy on push · tangled spindle',
		snippets: [
			{
				label: 'deploy on push',
				code: `steps:
  - name: deploy to wisp
    command: |
      ${DEPLOY_STEP}`,
			},
			{
				label: 'build with vite, then deploy',
				code: `when:
  - event: ['push']
    branch: ['main']

engine: 'nixery'
dependencies:
  nixpkgs: [nodejs, coreutils, curl, glibc]
  github:NixOS/nixpkgs/nixpkgs-unstable: [bun]

environment:
  SITE_PATH: 'dist'
  SITE_NAME: 'my-site'
  WISP_HANDLE: '${handle}'

steps:
  - name: build
    command: |
      export PATH="$HOME/.nix-profile/bin:$PATH"
      bun install --frozen-lockfile
      bun node_modules/.bin/vite build
  - name: deploy
    command: |
      ${DEPLOY_STEP}`,
			},
		],
		note: "add WISP_APP_PASSWORD (an app password) to the repo's spindle secrets on tangled",
	},
]

const RECIPE_COLUMNS: readonly Column[] = [
	CHEVRON,
	{ name: 'recipe' },
	{ name: 'snippets', width: '45%', className: 'max-sm:hidden' },
]

const BINARY_COLUMNS: readonly Column[] = [
	{ name: 'platform', width: '13rem' },
	{ name: 'file', width: '18rem' },
	{ name: 'sha256', className: 'max-sm:hidden' },
	{ name: 'actions', label: '', width: '8rem' },
]

const installCommand = (handle: string) => `npm install -g wispctl
wispctl deploy ${handle} --path ./dist --site my-site`

const CREATE_COMMAND = 'npm create wisp@latest'

export function CliView() {
	const acting = useActingAs()
	const [open, setOpen] = useState<string | null>(null)
	// The handle fills every example, so each one can be pasted as-is; with several accounts it is the one picked.
	const handle = acting.actor?.handle ?? 'your-handle.bsky.social'
	const recipes = recipesFor(handle)
	const rowProps = useRovingList(recipes.length)

	return (
		<>
			<Section
				title="wispctl"
				meta={`v${VERSION}`}
				actions={LINKS.map((link) => (
					<ExternalLink key={link.href} href={link.href} className="text-xs">
						{link.label}
					</ExternalLink>
				))}
			>
				<ActingAsField acting={acting} className="mb-4 w-52" />
				<div className="grid gap-4 sm:grid-cols-2">
					<div>
						<p className="field-label">
							<span className="text-ink">install</span> · node 20+
						</p>
						<CodeBlock title="bash" code={installCommand(handle)} />
					</div>
					<div>
						<p className="field-label">
							<span className="text-ink">or without installing</span> · asks for handle, directory and site
						</p>
						<CodeBlock title="bash" code={CREATE_COMMAND} />
					</div>
				</div>
			</Section>

			<PreviewsSection />

			<Section title="recipes">
				<Sheet columns={RECIPE_COLUMNS}>
					{recipes.map((recipe, index) => (
						<RecipeRow
							key={recipe.title}
							recipe={recipe}
							expanded={open === recipe.title}
							onToggle={() => setOpen((current) => (current === recipe.title ? null : recipe.title))}
							rowProps={rowProps(index)}
						/>
					))}
				</Sheet>
			</Section>

			<Section title="binaries" meta={`v${VERSION} · static builds, no runtime needed`}>
				<Sheet columns={BINARY_COLUMNS}>
					{BINARIES.map(({ platform, filename, sha256 }) => (
						<tr key={filename}>
							<td className="name">{platform}</td>
							<td className="whitespace-nowrap">
								<a href={`${BINARY_BASE}/${filename}`} download>
									{filename} ↓
								</a>
							</td>
							<td className="max-w-0 truncate text-xs max-sm:hidden" title={sha256}>
								{sha256}
							</td>
							<td className="acts">
								<CopyButton text={sha256} label="copy sha" />
							</td>
						</tr>
					))}
				</Sheet>
			</Section>
		</>
	)
}

interface RecipeRowProps {
	recipe: ReturnType<typeof recipesFor>[number]
	expanded: boolean
	onToggle: () => void
	rowProps: RowProps
}

function RecipeRow({ recipe, expanded, onToggle, rowProps }: RecipeRowProps) {
	const detailId = useId()
	return (
		<>
			<Row rowProps={rowProps} onActivate={onToggle} expanded={expanded} controls={detailId}>
				<td className="chev" />
				<td className="name">{recipe.title}</td>
				<td className="max-sm:hidden">
					<span className="flex flex-wrap gap-1">
						{recipe.snippets.map((snippet) => (
							<Tag key={snippet.label}>{snippet.label}</Tag>
						))}
					</span>
				</td>
			</Row>
			{expanded && (
				<DetailRow id={detailId} span={RECIPE_COLUMNS.length}>
					<div className="space-y-4">
						{recipe.snippets.map((snippet) => (
							<CodeBlock key={snippet.label} title={snippet.label} code={snippet.code} />
						))}
						{recipe.note && <p className="hint">{recipe.note}</p>}
					</div>
				</DetailRow>
			)}
		</>
	)
}
