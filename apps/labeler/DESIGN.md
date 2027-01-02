# Moderation service

`apps/labeler` is wisp.place's moderation service at `moderation.wisp.place`: the
atproto labeler (signed label log, `subscribeLabels`, `queryLabels`) plus the queue
and interface a moderator works in. It replaces the `wisp-patrol` scratch page.

## What it does

1. **Tracks every published site.** Every 30 s it reads `site_cache` rows updated
   since its last pass (the firehose service writes a row once a site version is
   cached, so the site is servable by then) and upserts a subject per site, with its
   wisp subdomains and verified custom domains. No jetstream connection and no
   per-request scanning: opening the page reads only moderation tables.
2. **First pass by a local model.** A worker takes subjects in state `pending`
   and reads the whole site, not only `/`: the candidate paths are the site's
   cached manifest (`site_cache.file_cids`, written by the firehose after expanding
   subfs records). It fetches `/` and then up to 16 files, HTML first (top-level
   and login-looking pages ahead of deep ones), then scripts, text and CSS; images
   and other binaries are listed but never fetched. Bounds: 512 KiB for `/`,
   256 KiB per file, 2 MiB and 90 s per site. Every fetch goes to
   `sites.wisp.place/<did>/<rkey>/<path>`, and redirects are followed only within
   that prefix, so neither a custom domain nor a `_redirects` rule can point the
   service elsewhere; an off-site redirect is recorded as a signal. Each file is
   reduced to its title, forms (action, method, input names and types), scripts,
   shortened absolute URLs (tokens and ids dropped), visible text and pattern
   signals (password or card field, webhook/bot endpoint, sends data, keystroke
   capture, IP lookup, anti-inspection, off-site form or redirect). The model
   (bonsai, llama.cpp OpenAI API on valefar, `TRIAGE_URL`, over the wisp mesh)
   gets the path list and one `== <path>` section per file within 16k characters,
   and answers `{flag, category, reason, confidence, files}`; the stored reason
   names the files. A password or card field plus a webhook/bot endpoint anywhere
   in the site is flagged as phishing even if the model lets it through or is
   down (`reason` starts with `rules:`). A `/` that answers 404 does not end the
   pass when other files answer. If a file answers 5xx or times out the site is
   retried a few times; if nothing answers it is marked `clear` with each file's
   status as the reason. Result: `flagged` or `clear`. The model never labels.
3. **A moderator decides.** Verdicts (fine / empty / mass-created / spam) are
   private notes on a site or a whole account. Takedowns and hides are labels
   (`!takedown`, `!hide`, negated to restore), signed into the label log and obeyed
   by hosting within ~10 s. A takedown says what it is for (see "Reasons").
4. **Everything is logged** in `moderation_events`: seen, triaged, verdict, label,
   with the actor (moderator DID, `model:<name>`, `system`).

## Reasons

`src/reasons.ts` has them all. `phishing`, `malware`, `spam` and `mass-created` are labels,
emitted beside the `!takedown` and negated with it, whoever emitted them.

The others are private: intimate pictures without consent, child sexual abuse material,
and anything else. They are rows in `moderation_reasons`, named as Bluesky's Ozone names
them, and in public such a takedown is a bare `!takedown`. Anybody can download the
labels, and the owner's PDS may still serve the files, so a label that gave one of the
first two as the reason would be a list of where to find them. The third is there so that
a bare `!takedown` does not point to the other two. The label's note and the logged event
are empty for all three, because the briefing token can read events.

Child sexual abuse material also goes on hold (README, "Holds"): a plain takedown would
let the firehose service purge what has to be preserved.

## Reports

`wisp.place/report` is main-app's. It writes one row in `moderation_reports` and never
reads one. Every 10 s this service

1. finds the sites the links name (`src/moderation/links.ts`), from the database alone. A
   reported link is never fetched. The result is stored, because a domain can point
   elsewhere by the time a moderator looks.
2. mails each new report once to contact@wisp.place, at most 20 an hour, most urgent
   first. `claimMail` marks the row right before the final dot of `DATA`. A failure
   before it is tried again, after 1 minute and then up to every 30, while the report is
   open. Without an answer after it the mail may have arrived: the row becomes `unsure`,
   the report says so, and it is not sent again. The mail has the number, the kind, the
   deadline, a link to the report and the reported links in a form no mail program
   turns into a link. It has no name or contact, and for a child no reported link.

Open reports are ordered child first, then by deadline, then by age. A report about an
intimate picture has 48 hours from when it came in (47 USC 223a) and lists the other
sites with the same file, compared by CID in `site_cache.file_cids` and, for what was
purged, `takedown_purged_files`. Pages, styles, scripts and fonts are left out, unless a
link names one, because unrelated sites share them. A file that was changed or encoded
again has another CID and is not found.

A site in a report about a child is sealed until the report is closed as anything but
removed: the API gives a moderator no address, title or text of it, and the model does not
read it. Its report places the hold and only closes as removed once the CyberTipline
number is saved.

## Data (postgres, schema in @wispplace/database)

- `moderation_sites`: one row per site record (`uri` = at://did/place.wisp.fs/rkey),
  with handle, url, domains, title, excerpt, outbound, files, first_seen, updated
  (site version), deleted, state, triage (jsonb), triage_attempts.
- `moderation_verdicts`: one row per subject (site URI or account DID): verdict,
  note, by, at. A site's effective verdict is its own, else its account's.
- `moderation_events`: append-only audit log.
- `moderation_holds`, `moderation_reasons`: created with the label log. Private: the admin token reads holds,
  a signed-in moderator sees both, and nobody else either. Lifting the takedown of a held subject is refused
  without saying why.
- `moderation_reports`: one row per report, with the reporter's words and contact. Created by main-app or by
  this service, whichever starts first. Private like the two above. The reporter's name and contact are
  emptied a year after the report is closed, as `privacy.html` says. Nothing deletes a row.
- `moderation_cursor`: the `site_cache.updated_at` high-water mark.
- `moderation_oauth_states`, `moderation_oauth_sessions`, `moderation_logins`:
  sign-in state.

## Interface and API

React app served by the same Bun server at `/`. Sign-in is atproto OAuth (public
client, scope `atproto`, used only to learn the DID; tokens are revoked at once);
`MODERATOR_DIDS` lists who may enter. The login is a 7-day HttpOnly, Secure,
SameSite=Lax cookie. Writes must be JSON.

| route | |
| --- | --- |
| `GET /api/me` | `Me`, or 401 |
| `GET /api/queue?view=flagged\|pending\|recent\|reviewed&cursor=&limit=` | `QueueResponse` |
| `GET /api/account/:did` | `AccountView`: verdict, labels, all sites, recent events |
| `GET /api/search?q=` | `{ items: SiteSummary[] }` by handle, domain, DID or title |
| `GET /api/events?cursor=` | `{ items: ModerationEvent[], cursor }` |
| `POST /api/verdict` | `VerdictRequest` -> `{ site: SiteSummary \| null }` |
| `POST /api/label` | `LabelRequest` -> `{ labels: ActiveLabel[] }` (moderators only) |
| `GET /api/reports?state=open\|closed&cursor=` | `ReportsResponse` (moderators only, as all below) |
| `GET /api/reports/:number` | `{ report: Report }` |
| `GET /api/reports/:number/copies` | `CopiesResponse`, for an intimate picture |
| `POST /api/report/close` | `CloseReportRequest` -> `{ report }`; `outcome: null` opens it again |
| `POST /api/report/hold` | `HoldReportRequest` -> `{ report, purges }`, for a report about a child |
| `POST /api/report/cybertip` | `CybertipRequest` -> `{ report }` |

Types are in `src/moderation/types.ts`. A bearer token (`MODERATION_API_TOKEN`)
may read and record verdicts, for the daily briefing; it can never label. What it reads has no
private reason, hold, seal or report in it: `store.confide` adds those for a moderator only.

Queue views: `flagged` is flagged, unreviewed and not taken down; `pending` is not
yet triaged; `recent` is everything by publish time; `reviewed` has a verdict.
