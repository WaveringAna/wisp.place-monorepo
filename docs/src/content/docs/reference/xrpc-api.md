---
title: XRPC API
description: AT Protocol XRPC endpoints served by the main app
---

The main app serves AT Protocol XRPC endpoints at `/xrpc/{nsid}`. These methods are the API
for everything wisp.place holds itself rather than in your repo: domains, site addresses,
private sites, signing secrets, webhook delivery history and transfers. The browser dashboard
and `wispctl` both use them; neither uses the cookie-authenticated `/api/*` routes.

## Calling the API

Methods marked 🔒 need a service JWT for the caller's account in `Authorization: Bearer <token>`.
The caller is the account that signed it (`iss`), and every 🔒 method acts only on that
account's own domains, sites and secrets. There are two ways to get one:

- Send the call to your PDS with the header `atproto-proxy: did:web:wisp.place#wisp_xrpc`. The
  PDS mints the token and forwards the call. This is what the dashboard and `wispctl` do.
- Mint a token with `com.atproto.server.getServiceAuth` and call `https://wisp.place/xrpc/{nsid}`
  directly.

The token must name the called method in `lxm`. Its `aud` must be the service DID
(`did:web:wisp.place`) or the DID with a service id the DID document publishes
(`did:web:wisp.place#wisp_xrpc`). It may live for at most 300 seconds. A self-hosted
instance uses its own `SERVICE_DID` and `SERVICE_IDS`.

Every method answers errors as `{ "error": "<Name>", "message": "<text>" }`. Besides the errors
listed for each method:

- A missing, expired, malformed or wrongly addressed token is `401 AuthenticationRequired`, with
  a `WWW-Authenticate: Bearer` header.
- Params or input that do not match the method's lexicon are `400 InvalidRequest`.
- The wrong HTTP method is `405 InvalidRequest`, with an `Allow` header. Queries take `GET` or
  `HEAD`; procedures take `POST`.
- A method the server does not serve is `404`, and its credentials are not checked.

A few older methods also answer at legacy spellings, such as `place.wisp.v2.domain.add-site` and
`place.wisp.v2.domain.addsite` for `place.wisp.v2.domain.addSite`. New clients should use the
canonical NSIDs; methods added since have no aliases.

---

## Domain

### `place.wisp.v2.domain.getStatus` — query

Returns the registration status of any domain. Anyone may call it. A token is optional; with
one, a domain another account holds is reported as `alreadyClaimed`.

**Params:**

| Field | Type | Required |
|---|---|---|
| `domain` | `string` | ✅ |

**Response:**

| Field | Type | Notes |
|---|---|---|
| `domain` | `string` | |
| `status` | `"unclaimed" \| "pendingVerification" \| "verified" \| "alreadyClaimed"` | `alreadyClaimed` only for a caller with a token, for a wisp subdomain or verified custom domain held by another account |
| `kind` | `"wisp" \| "custom"` | Absent when `unclaimed` |
| `verified` | `boolean` | Absent when `unclaimed` |
| `siteRkey` | `string` | The site the domain is mapped to, if any |
| `lastCheckedAt` | `string` (datetime) | Custom domains: when DNS was last checked |

**Errors:** `InvalidDomain`

---

### `place.wisp.v2.domain.getList` — query 🔒

Returns all domains (wisp subdomains and custom domains) owned by the authenticated DID.

**Params:**

| Field | Type | Required | Notes |
|---|---|---|---|
| `fresh` | `boolean` | | Read the primary database instead of a replica, to see a change you just made |

**Response:**

```json
{
  "domains": [
    {
      "domain": "alice.wisp.place",
      "kind": "wisp",
      "status": "verified",
      "verified": true,
      "siteRkey": "my-site",
      "sitesDefault": true,
      "sitesHost": "sites.wisp.place"
    },
    {
      "domain": "example.com",
      "kind": "custom",
      "status": "pendingVerification",
      "verified": false,
      "lastCheckedAt": "2024-01-15T10:30:00.000Z",
      "createdAt": "2024-01-14T08:00:00.000Z",
      "challengeId": "3f2a9c1e7b6d4a05",
      "txtName": "_wisp.example.com",
      "txtValue": "did:plc:...",
      "cnameTarget": "3f2a9c1e7b6d4a05.dns.wisp.place"
    }
  ]
}
```

Wisp subdomains also carry `sitesHost`, the host their site addresses are under (a site answers at
`<siteRkey>--<label>.<sitesHost>`), and `sitesDefault`, true for the one claim the caller's sites live
under unless they chose another (see `setDefault`).
Custom domains carry the same DNS instructions `domain.claim` returned (`challengeId`, `txtName`,
`txtValue`, `cnameTarget`), when they were claimed (`createdAt`), and `warning`, the warning the
last DNS check stored, such as extra TXT records.

**Errors:** `AuthenticationRequired`

---

### `place.wisp.v2.domain.setDefault` — procedure 🔒

Makes one of the caller's wisp subdomains the default address for their sites. Every site that has
not chosen a subdomain of its own (`site.setAddress`) moves to it, and its previous address redirects.
Without an explicit default, the oldest claim is the default.

**Input:**

| Field | Type | Required |
|---|---|---|
| `domain` | `string` | ✅ |

**Response:**

```json
{ "domain": "alice.wisp.place", "sitesHost": "sites.wisp.place" }
```

**Errors:** `AuthenticationRequired`, `InvalidDomain`, `NotFound`

---

### `place.wisp.v2.domain.claimSubdomain` — procedure 🔒

Claims a `*.wisp.place` subdomain for the authenticated DID. An account holds at most 3 unless
it is a supporter; `account.getStatus` reports the limit. Claiming a subdomain you already hold
succeeds again and, with `siteRkey`, maps it.

**Input:**

| Field | Type | Required | Notes |
|---|---|---|---|
| `handle` | `string` | ✅ | Subdomain label only, e.g. `alice` (3–63 chars, `a-z0-9-`) |
| `siteRkey` | `string` | | Map a site immediately after claim. The host waits briefly for a site deployed moments ago |

**Response:**

| Field | Type |
|---|---|
| `domain` | `string` |
| `kind` | `"wisp"` |
| `status` | `"verified"` |
| `siteRkey` | `string` |

**Errors:** `AuthenticationRequired`, `InvalidDomain`, `AlreadyClaimed`, `DomainLimitReached`,
`SiteNotReady` (503: the host has not seen the site named by `siteRkey` yet; retry)

---

### `place.wisp.v2.domain.claim` — procedure 🔒

Claims a custom domain for the authenticated DID and returns the DNS records that prove
ownership. The domain serves nothing until `domain.verify` finds the TXT record. A domain another
account has verified cannot be claimed; another account's unverified claim is replaced. Claiming a domain you already hold returns its
instructions again and, with `siteRkey`, maps it.

**Input:**

| Field | Type | Required | Notes |
|---|---|---|---|
| `domain` | `string` | ✅ | Custom FQDN (3–253 chars) |
| `siteRkey` | `string` | | Map a site immediately after claim |

**Response:**

| Field | Type | Notes |
|---|---|---|
| `domain` | `string` | |
| `kind` | `"custom"` | |
| `status` | `"alreadyClaimed" \| "pendingVerification" \| "verified"` | |
| `challengeId` | `string` | Used to derive DNS targets |
| `txtName` | `string` | TXT record hostname for ownership proof |
| `txtValue` | `string` | TXT record value (your DID) |
| `cnameTarget` | `string` | Advisory CNAME target |
| `siteRkey` | `string` | |

**Errors:** `AuthenticationRequired`, `InvalidDomain` (also for a wisp subdomain, which
`claimSubdomain` claims), `AlreadyClaimed`

---

### `place.wisp.v2.domain.verify` — procedure 🔒

Checks DNS for one of the caller's custom domains now and records the result. The TXT record at
`_wisp.<domain>` must hold the caller's DID; the CNAME is advisory and is only reported, since
some DNS providers flatten it. The host also rechecks pending domains on its own.

**Input:**

| Field | Type | Required |
|---|---|---|
| `domain` | `string` | ✅ |

**Response:**

| Field | Type | Notes |
|---|---|---|
| `domain` | `string` | |
| `kind` | `"custom"` | |
| `status` | `"pendingVerification" \| "verified"` | |
| `verified` | `boolean` | |
| `error` | `string` | Why the check failed, when it did |
| `warning` | `string` | Set when verified but other TXT records are present at `_wisp.<domain>` |
| `txtFound` | `string` | The TXT values found, comma-separated |
| `cnameFound` | `string` | The CNAME found, when the TXT record matched |

A failed check is an ordinary `200` answer with `verified: false`.

**Errors:** `AuthenticationRequired`, `InvalidDomain`, `NotFound` (not a custom domain the caller holds)

---

### `place.wisp.v2.domain.addSite` — procedure 🔒

Maps a site to a domain you own.

**Input:**

| Field | Type | Required |
|---|---|---|
| `domain` | `string` | ✅ |
| `siteRkey` | `string` | ✅ |

**Response:**

| Field | Type |
|---|---|
| `domain` | `string` |
| `kind` | `"wisp" \| "custom"` |
| `status` | `"pendingVerification" \| "verified"` |
| `siteRkey` | `string` |
| `mapped` | `true` |

**Errors:** `AuthenticationRequired`, `InvalidDomain`, `InvalidRequest`, `NotFound`

---

### `place.wisp.v2.domain.removeSite` — procedure 🔒

Unmaps a domain you own from its site. The domain stays claimed and serves nothing until it is
mapped again.

**Input:**

| Field | Type | Required |
|---|---|---|
| `domain` | `string` | ✅ |

**Response:**

```json
{ "domain": "alice.wisp.place", "kind": "wisp", "status": "verified", "mapped": false }
```

**Errors:** `AuthenticationRequired`, `InvalidDomain`, `NotFound`

---

### `place.wisp.v2.domain.delete` — procedure 🔒

Releases a domain (wisp subdomain or custom domain) owned by the authenticated DID. Any open
transfer offer for it is dropped. Sites that answered at a released wisp subdomain fall back to
the account's default subdomain.

**Input:**

| Field | Type | Required |
|---|---|---|
| `domain` | `string` | ✅ |

**Response:**

```json
{ "domain": "alice.wisp.place", "deleted": true }
```

**Errors:** `AuthenticationRequired`, `InvalidDomain`, `NotFound`

---

## Site

### `place.wisp.v2.site.getList` — query 🔒

Returns all sites owned by the authenticated DID, with their mapped domains and, when the caller holds a
wisp subdomain, the `address` each site answers at. Without one, sites are served at
`sites.wisp.place/<did>/<siteRkey>/` only and `address` is absent.

**Params:**

| Field | Type | Required | Notes |
|---|---|---|---|
| `fresh` | `boolean` | | Read the primary database instead of a replica, to see a deploy or delete you just made |

**Response:**

```json
{
  "sites": [
    {
      "siteRkey": "my-site",
      "displayName": "My Site",
      "createdAt": "2024-01-15T10:30:00.000Z",
      "updatedAt": "2024-01-15T10:30:00.000Z",
      "domains": [
        { "domain": "alice.wisp.place", "kind": "wisp", "status": "verified", "verified": true }
      ],
      "address": {
        "siteRkey": "my-site",
        "domain": "alice.wisp.place",
        "url": "https://my-site--alice.sites.wisp.place/",
        "pinned": false
      },
      "recordCid": "bafyrei..."
    }
  ]
}
```

`pinned` is false while the site follows the account's default subdomain. `recordCid` is the CID of
the `place.wisp.fs` record the host built the site from; compare it with the record you just wrote
to see when the listing has changed. Use `site.awaitRecord` to check the edges. `needsAttention` is `true` when the host gave up fetching some of
the site's files; it answers 503 for them until the site is deployed again.

**Errors:** `AuthenticationRequired`

---

### `place.wisp.v2.site.awaitRecord` (authenticated query)

Pass the `uri` and `cid` returned by the PDS write. The URI must name a `place.wisp.fs` record
under the caller's DID. The query does not start a deploy. It returns a snapshot immediately.
On subsequent calls, pass the last `revision` as `after` to wait up to five seconds for a change.
A repeated snapshot is normal. Use a bounded overall deadline and back off on `Overloaded` (429)
or `Unavailable` (503).

```json
{
  "uri": "at://did:plc:untyra7qun43gbecoft5cglc/place.wisp.fs/blog",
  "cid": "bafyreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku",
  "status": "propagating",
  "revision": 115083772151105,
  "filesCompleted": 4,
  "filesTotal": 4,
  "pendingEdges": ["west"]
}
```

`waiting` means there is no recent snapshot. `processing` may include counts of files, including
reused files. `propagating` may name edges that still owe an acknowledgement. Stop on `live`,
`rejected` (optional `reason` code) or `superseded`. Only `live` confirms both a current, stored
manifest on the primary and a successful cache invalidation on every configured edge. It does not
test DNS, certificates or the freshness of a read replica. Snapshots expire after an hour. An
unconfirmed result does not undo the PDS write. Private uploads and deletes are not supported.

**Errors:** `AuthenticationRequired`, `InvalidRequest`, `Overloaded`, `Unavailable`

---

### `place.wisp.v2.site.sync` — procedure 🔒

Asks the host to fetch every `place.wisp.fs` record in your repo that it is missing or holds at an
older CID. The host lists the records through your PDS's public `com.atproto.repo.listRecords`, so
it needs no session for you. No input. One call per account every 30 seconds.

**Response:**

```json
{ "found": 3, "queued": 1 }
```

`found` counts the records on your PDS, `queued` the sites handed to the host to fetch.

**Errors:** `AuthenticationRequired`, `RateLimitExceeded`, `UpstreamFailure` (your PDS could not be
resolved or did not answer)

---

### `place.wisp.v2.site.setAddress` — procedure 🔒

Chooses which of the caller's wisp subdomains a site answers at, `<siteRkey>--<label>.sites.wisp.place/`.
The caller's other subdomains and the shared `sites.wisp.place/<did>/<siteRkey>/` path redirect (308)
there. Omit `domain` to let the site follow the account's default again. The site does not have to be
cached yet, so this can follow a deploy straight away.

**Input:**

| Field | Type | Required |
|---|---|---|
| `siteRkey` | `string` | ✅ |
| `domain` | `string` | |

**Response:**

```json
{
  "siteRkey": "my-site",
  "address": {
    "siteRkey": "my-site",
    "domain": "alice.wisp.place",
    "url": "https://my-site--alice.sites.wisp.place/",
    "pinned": true
  }
}
```

**Errors:** `AuthenticationRequired`, `InvalidRequest`, `InvalidDomain`, `NotFound`

---

### `place.wisp.v2.site.getDomains` — query

Returns all domains mapped to a specific site. Anyone may call it; no token is needed.

**Params:**

| Field | Type | Required |
|---|---|---|
| `did` | `string` | ✅ |
| `rkey` | `string` | ✅ |

**Response:**

```json
{
  "domains": [
    { "domain": "alice.wisp.place", "kind": "wisp", "status": "verified", "verified": true }
  ]
}
```

---

### `place.wisp.v2.site.delete` — procedure 🔒

Deletes a site and detaches all mapped domains.

**Input:**

| Field | Type | Required |
|---|---|---|
| `siteRkey` | `string` | ✅ |

**Response:**

```json
{
  "siteRkey": "my-site",
  "deleted": true,
  "unmappedDomains": [
    { "domain": "alice.wisp.place", "kind": "wisp", "status": "verified" }
  ]
}
```

**Errors:** `AuthenticationRequired`, `InvalidRequest`, `NotFound`

---

## Account

### `place.wisp.v2.account.getStatus` — query 🔒

Returns whether the account is a supporter and the limits that apply to it, so a client does not
have to hardcode them.

**Response:**

```json
{
  "did": "did:plc:...",
  "supporter": false,
  "limits": {
    "siteBytes": 314572800,
    "fileBytes": 209715200,
    "fileCount": 1000,
    "privateSiteBytes": 104857600,
    "privateSiteFileCount": 500,
    "wispSubdomains": 3
  }
}
```

`wispSubdomains` is absent when the account may hold any number of wisp subdomains.

**Errors:** `AuthenticationRequired`

---

## Private Sites

Private-site methods are authenticated and only operate on sites owned by the calling DID.
Private-site files are stored by wisp.place and are not written to the caller's PDS. See
[Private Sites](/private-sites) for the feature's access and expiry rules.

### `place.wisp.v2.privateSite.create` — procedure 🔒

Creates a private site from a `multipart/form-data` upload.

**Input:**

| Field | Type | Required | Notes |
|---|---|---|---|
| `name` | `string` | ✅ | Display name, up to 128 characters |
| `files` | `file` | ✅ | Repeat for each file; the filename is used as its path |
| `expiryMinutes` | `integer` | | Omit for seven days, `0` for no expiry, maximum 525600 |

Uploads are limited to 500 files and 100 MB in total.

**Response:**

| Field | Type | Notes |
|---|---|---|
| `siteId` | `string` (record-key) | Stable private-site identifier |
| `name` | `string` | Display name |
| `fileCount` | `integer` | |
| `totalBytes` | `integer` | |
| `expiresAt` | `string` (datetime) | Omitted when the site does not expire |
| `createdAt` | `string` (datetime) | |
| `url` | `string` | Requires an account with access or a share link |

**Errors:** `AuthenticationRequired`, `InvalidRequest`, `PayloadTooLarge`

---

### `place.wisp.v2.privateSite.list` — query 🔒

Lists private sites owned by the authenticated DID.

**Response:**

```json
{
  "sites": [
    {
      "siteId": "3mabc...",
      "name": "review",
      "fileCount": 12,
      "totalBytes": 48321,
      "expiresAt": "2026-08-22T12:00:00.000Z",
      "createdAt": "2026-08-15T12:00:00.000Z",
      "shareCount": 1,
      "expired": false,
      "url": "https://3mabc....priv.wisp.place/"
    }
  ]
}
```

`expiresAt` is omitted when the site does not expire. `shareCount` includes only active
shares. Opening `url` needs an owner session; `privateSite.open` returns a link that starts one.

**Errors:** `AuthenticationRequired`

---

### `place.wisp.v2.privateSite.open` — procedure 🔒

Returns a short-lived, single-use link that signs the owner in to an owned private site.

**Input:**

| Field | Type | Required |
|---|---|---|
| `siteId` | `string` (record-key) | ✅ |

**Response:**

```json
{ "url": "https://3mabc....priv.wisp.place/..." }
```

Open it promptly: it expires within minutes and works once.

**Errors:** `AuthenticationRequired`, `NotFound`

---

### `place.wisp.v2.privateSite.delete` — procedure 🔒

Deletes an owned private site, its files, and all of its share links.

**Input:**

| Field | Type | Required |
|---|---|---|
| `siteId` | `string` (record-key) | ✅ |

**Response:**

```json
{ "siteId": "3mabc...", "deleted": true }
```

**Errors:** `AuthenticationRequired`, `InvalidRequest`, `NotFound`

---

### `place.wisp.v2.privateSite.createShare` — procedure 🔒

Creates a share link for an owned private site. The returned URL contains the credential
and is only returned once.

**Input:**

| Field | Type | Required | Notes |
|---|---|---|---|
| `siteId` | `string` (record-key) | ✅ | |
| `label` | `string` | | Human label, up to 128 characters |
| `expiryMinutes` | `integer` | | Omit for seven days; `0` for no independent expiry |
| `audienceDid` | `string` (DID) | | Restricts the link to this account; omit for an unrestricted link |

A share's expiry is clamped to the site's expiry.

**Response:**

| Field | Type | Notes |
|---|---|---|
| `shareId` | `string` | |
| `siteId` | `string` (record-key) | |
| `url` | `string` | Short share URL; returned once |
| `directUrl` | `string` (URI) | Equivalent URL on the private-site origin |
| `expiresAt` | `string` (datetime) | Omitted when the share does not expire |
| `createdAt` | `string` (datetime) | |
| `audienceDid` | `string` (DID) | Present for account-restricted links |

**Errors:** `AuthenticationRequired`, `InvalidRequest`, `NotFound`

---

### `place.wisp.v2.privateSite.listShares` — query 🔒

Lists share links for an owned private site. Share credentials are never returned.

**Params:**

| Field | Type | Required |
|---|---|---|
| `siteId` | `string` (record-key) | ✅ |

**Response:**

```json
{
  "shares": [
    {
      "shareId": "3mdef...",
      "tokenPrefix": "wss_abcd",
      "label": "review",
      "audienceDid": "did:plc:...",
      "expiresAt": "2026-08-22T12:00:00.000Z",
      "createdAt": "2026-08-15T12:00:00.000Z",
      "lastUsedAt": "2026-08-16T09:00:00.000Z",
      "status": "active"
    }
  ]
}
```

`status` is `active`, `expired`, or `revoked`. `tokenPrefix` is for identification only
and does not grant access. `audienceDid` is present for account-restricted links.

**Errors:** `AuthenticationRequired`, `NotFound`

---

### `place.wisp.v2.privateSite.revokeShare` — procedure 🔒

Permanently revokes a share link.

**Input:**

| Field | Type | Required |
|---|---|---|
| `siteId` | `string` (record-key) | ✅ |
| `shareId` | `string` | ✅ |

**Response:**

```json
{ "shareId": "3mdef...", "revoked": true }
```

**Errors:** `AuthenticationRequired`, `InvalidRequest`, `NotFound`

---

## Signing Secrets

Server-managed HMAC signing secrets for webhooks. The server generates the token unless you supply your own on create or rotate, for example a secret your receiving system already generated. The token is returned **once** at creation time and is stored only as an AES-256-GCM encrypted server-side envelope. It cannot be retrieved again, only rotated. Operators must configure the webhook secret encryption key on both the main and delivery services; see [Self-Hosting](/deployment#server-managed-webhook-secret-encryption) for deployment, rotation, and backup caveats.

All four endpoints require authentication (`AuthenticationRequired` on failure).

### `place.wisp.v2.secret.create` — procedure 🔒

Creates a new signing secret scoped to the authenticated DID.

**Input:**

| Field | Type | Required | Notes |
|---|---|---|---|
| `name` | `string` | ✅ | Unique per DID; 1–64 ASCII letters, digits, `.`, `_`, or `-` |
| `token` | `string` | | Your own signing token: 32–256 printable ASCII characters, no whitespace. Omit it to have the server generate a `wsk_` token |

**Response:**

| Field | Type | Notes |
|---|---|---|
| `name` | `string` | |
| `token` | `string` | The generated `wsk_` token, or the one you supplied — store this now, never shown again |
| `createdAt` | `string` (datetime) | |

**Errors:** `AuthenticationRequired`, `InvalidRequest`, `AlreadyExists`, `WebhookSecretEncryptionUnavailable`

`WebhookSecretEncryptionUnavailable` is a stable generic `503` response. It does not reveal whether a key is missing, malformed, or unavailable.

---

### `place.wisp.v2.secret.list` — query 🔒

Lists all secrets for the authenticated DID. Token values are never returned.

**Response:**

```json
{
  "secrets": [
    {
      "name": "my-secret",
      "createdAt": "2024-01-15T10:30:00.000Z",
      "lastRotatedAt": "2024-02-01T09:00:00.000Z"
    }
  ]
}
```

**Errors:** `AuthenticationRequired`

---

### `place.wisp.v2.secret.rotate` — procedure 🔒

Replaces the token of an existing secret with a newly generated one, or with the token you supply. The old token is invalidated immediately.

**Input:**

| Field | Type | Required | Notes |
|---|---|---|---|
| `name` | `string` | ✅ | 1–64 ASCII letters, digits, `.`, `_`, or `-` |
| `token` | `string` | | Your own signing token: 32–256 printable ASCII characters, no whitespace. Omit it to have the server generate one |

**Response:**

| Field | Type | Notes |
|---|---|---|
| `name` | `string` | |
| `token` | `string` | New token — store this now, never shown again |
| `rotatedAt` | `string` (datetime) | |

**Errors:** `AuthenticationRequired`, `InvalidRequest`, `NotFound`, `WebhookSecretEncryptionUnavailable`

---

### `place.wisp.v2.secret.delete` — procedure 🔒

Deletes a signing secret. Any webhooks referencing this `secretId` will stop being signed.

**Input:**

| Field | Type | Required |
|---|---|---|
| `name` | `string` | ✅ | 1–64 ASCII letters, digits, `.`, `_`, or `-` |

**Response:** `{}`

**Errors:** `AuthenticationRequired`, `InvalidRequest`, `NotFound`

---

## Webhook Deliveries

### `place.wisp.v2.webhook.listDeliveries` — query 🔒

Lists the most recent deliveries your `place.wisp.v2.wh` webhooks made, newest first.

**Params:**

| Field | Type | Required | Notes |
|---|---|---|---|
| `limit` | `integer` | | 1–100, default 100 |

**Response:**

```json
{
  "deliveries": [
    {
      "rkey": "3mwh...",
      "url": "https://hooks.example/wisp",
      "eventKind": "create",
      "eventDid": "did:plc:...",
      "eventCollection": "place.wisp.fs",
      "eventRkey": "my-site",
      "cid": "bafyrei...",
      "status": "delivered",
      "deliveredAt": "2026-08-15T12:00:00.000Z"
    }
  ]
}
```

`rkey` names the webhook record that made the delivery. `cid` is absent for deletes.

**Errors:** `AuthenticationRequired`

---

## Transfers

Hands a domain (wisp subdomain or custom domain) or a private site to another account. These are
the things wisp.place holds itself rather than in your repo. The sender offers, the recipient
accepts, and the subject changes owner at once. One offer per subject: a new offer replaces the
old one. Offers expire after seven days, and releasing a domain or deleting a private site drops
its offer.

A subject is one of:

| `$type` | Field |
|---|---|
| `place.wisp.v2.transfer.defs#domainSubject` | `domain` |
| `place.wisp.v2.transfer.defs#privateSiteSubject` | `siteId` (record-key) |

An offer is returned as:

```json
{
  "subject": { "$type": "place.wisp.v2.transfer.defs#domainSubject", "domain": "alice.wisp.place" },
  "sender": "did:plc:alice...",
  "recipient": "did:plc:bob...",
  "createdAt": "2026-08-15T12:00:00.000Z",
  "expiresAt": "2026-08-22T12:00:00.000Z"
}
```

What moves with each subject:

- **Wisp subdomain.** It counts against the recipient's subdomain limit. It arrives unmapped (or
  mapped to `siteRkey`) and not as the recipient's default, so none of the recipient's sites move.
  The sender's sites that answered at it fall back to the sender's default subdomain.
- **Custom domain.** It moves only when its `_wisp.<domain>` TXT record already names the
  recipient's DID. The record may name both accounts while the move happens; remove the sender's
  value afterwards. The domain keeps its CNAME target.
- **Private site.** Share links keep working. Links and sessions the sender opened as owner stop
  working.

### `place.wisp.v2.transfer.offer` — procedure 🔒

**Input:**

| Field | Type | Required | Notes |
|---|---|---|---|
| `subject` | subject | ✅ | Something you hold |
| `recipient` | `string` (DID) | ✅ | Not yourself |

**Response:** the offer.

**Errors:** `AuthenticationRequired`, `InvalidRequest`, `NotFound`

---

### `place.wisp.v2.transfer.accept` — procedure 🔒

Accepts a live offer made to you.

**Input:**

| Field | Type | Required | Notes |
|---|---|---|---|
| `subject` | subject | ✅ | |
| `siteRkey` | `string` (record-key) | | Domains only: map the domain to this site of yours on arrival |

**Response:**

```json
{
  "subject": { "$type": "place.wisp.v2.transfer.defs#domainSubject", "domain": "alice.wisp.place" },
  "sender": "did:plc:alice...",
  "siteRkey": "my-site"
}
```

**Errors:** `AuthenticationRequired`, `InvalidRequest`, `NotFound` (no live offer, or the sender no
longer holds the subject), `DomainLimitReached`, `SiteNotReady`, `OwnershipNotProven` (the message
names the TXT record to add)

---

### `place.wisp.v2.transfer.cancel` — procedure 🔒

Withdraws an offer you made, or declines one made to you.

**Input:**

| Field | Type | Required |
|---|---|---|
| `subject` | subject | ✅ |

**Response:**

```json
{ "subject": { "$type": "place.wisp.v2.transfer.defs#privateSiteSubject", "siteId": "3mabc..." }, "cancelled": true }
```

**Errors:** `AuthenticationRequired`, `NotFound`

---

### `place.wisp.v2.transfer.list` — query 🔒

Lists live offers made to you (`incoming`) and by you (`outgoing`). Offers whose sender no longer
holds the subject are left out.

**Response:**

```json
{ "incoming": [], "outgoing": [] }
```

Both are lists of offers.

**Errors:** `AuthenticationRequired`
