import {
	MARQUE_DNS_SETUP_SCOPES,
	marqueDnsCapabilities,
	missingCapabilities,
	previewSetupCapabilities,
	TANGLED_PREVIEW_SETUP_SCOPES,
	type WispCapability,
} from '@wispplace/constants/oauth-scopes'

/**
 * Permissions an account grants on top of the usual ones, one feature at a time, so an ordinary
 * sign-in never asks for them.
 */
const ADD_ONS = {
	/** Set deploy secrets on tangled spindles, for pull-request previews. */
	ci: { scopes: TANGLED_PREVIEW_SETUP_SCOPES, capabilities: previewSetupCapabilities },
	/** Add a custom domain's records to its marque.at zone. */
	marque: { scopes: MARQUE_DNS_SETUP_SCOPES, capabilities: marqueDnsCapabilities },
} as const satisfies Record<string, { scopes: readonly string[]; capabilities: () => WispCapability[] }>

export type ScopeAddOn = keyof typeof ADD_ONS

const NAMES = Object.keys(ADD_ONS) as ScopeAddOn[]

export const isScopeAddOn = (value: unknown): value is ScopeAddOn => NAMES.includes(value as ScopeAddOn)

/** The add-ons a granted scope covers. An unknown scope covers none. */
export const grantedAddOns = (scope: string | undefined): ScopeAddOn[] =>
	scope === undefined
		? []
		: NAMES.filter((addOn) => missingCapabilities(scope, ADD_ONS[addOn].capabilities()).length === 0)

/** `scope` with the add-ons asked for on top. */
export const withAddOns = (scope: string, addOns: readonly ScopeAddOn[]): string =>
	[scope, ...new Set(addOns.flatMap((addOn) => ADD_ONS[addOn].scopes))].join(' ')
