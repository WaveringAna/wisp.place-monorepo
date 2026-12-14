/**
 * What main-app tells the browser dashboard about the deployment it is served from. main-app builds
 * it from its environment and writes it into the page; the dashboard reads it once at startup.
 * Types only, so either side can import it without pulling anything else in.
 */
export interface DashboardConfig {
	/** The wisp service the PDS proxies `place.wisp.v2.*` calls to, e.g. `did:web:wisp.place`. */
	serviceDid: `did:${'plc' | 'web'}:${string}`
	/** `wisp.place`: claims are `<label>.<baseHost>`. */
	baseHost: string
	/** `sites.wisp.place`: where sites without a domain of their own are served. */
	sitesHost: string
	/** How served sites are reached: `https`, or `http` on a local devnet. */
	scheme: 'http' | 'https'
	oauth: {
		clientId: string
		redirectUri: string
		/** Asks for the published permission sets; the consent screen then reads in plain words. */
		scope: string
		/** The same permissions spelled out, for servers that do not resolve permission sets. */
		legacyScope: string
		/** Signs client assertions so sessions outlive a public client's; null where the client is public. */
		assertionEndpoint: string | null
	}
	identity: {
		/** Base URL of the service that turns a handle into a DID; the same one main-app trusts. */
		handleResolverUrl: string
		/** Null means the public PLC directory; a local devnet has its own. */
		plcDirectoryUrl: string | null
	}
	/** The PDS new accounts are made on. */
	signupPds: string
	previews: {
		/** Null when this deployment has pull-request previews turned off. */
		host: string | null
		botUrl: string
	}
}
