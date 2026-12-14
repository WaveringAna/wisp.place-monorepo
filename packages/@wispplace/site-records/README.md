# @wispplace/site-records

The one implementation of writing a wisp site to an AT Protocol repository:
deploy, copy and remove. It runs under Bun/Node and in a browser bundle;
nothing reachable from `src/index.ts` imports node built-ins, `Buffer`,
`@atproto/api` or mime-types (`src/browser-bundle.test.ts` bundles it with
`Bun.build({ target: 'browser' })` and fails otherwise).

## Operations

```ts
const files = prepareSiteFiles(fileList, { maxTotalBytes })   // sync; validates paths, sizes, count
const { files: selected, skipped } = await selectSiteFiles(files)  // .wispignore + default ignores
await deploySite({ repo, codec, siteName, files: selected, signal, onProgress, onWarning, concurrency })
await createEmptySite({ repo, siteName })
await copySite({ source, destination, siteName, targetSiteName, ifExists: 'refuse' | 'replace', ... })
await removeSite({ repo, siteName, settings: true })
```

Every failure is a `SiteRecordsError` with `kind` (`invalid` + `rule`,
`too_large`, `conflict`, `not_found`, `aborted`, `failed` + `step`) and, when
an upstream response caused it, `status`. Messages never contain user paths or
upstream text. Recoverable problems are reported through `onWarning`.

## Ports

`SiteRepo<Blob>` (see `src/ports.ts`) is the repository the session owns:
`getRecord`, `putRecord` (with `swapRecord`: a CID, or `null` for "must not
exist"), `deleteRecord` (idempotent, optional `swapRecord`), `uploadBlob`
(returns the adapter's blob ref and its CID). `SiteRepoReader<Blob>` is the
read half; `SiteBlobSource.getBlob(cid)` downloads from a source repo for
copies. Adapters throw transport errors as they are: the library reads
`status` and `error` (the XRPC error name) from whatever is thrown, which both
`@atproto/api` and atcute errors carry. A missing record must surface as
`error: 'RecordNotFound'`.

`Blob` is the adapter's blob ref representation, opaque to the library:
`BlobRef` instances for `@atproto/api`, plain `{ $type: 'blob', ref: { $link },
mimeType, size }` JSON (`JsonBlobRef`) for atcute. Record values returned by
`getRecord` must use the same representation.

`SiteCodec` provides `gzip` and `sha256`. Blob reuse across deploys compares
CIDs of the gzip output, so a client only reuses blobs another client wrote
when its gzip produces the same bytes (zlib level 9, default strategy, the
header Node writes).

`src/testing.ts` (`@wispplace/site-records/testing`) has `MemoryRepo`, an
in-memory repo with the PDS behaviour the library depends on, for adapter and
client tests. `scripts/devnet-e2e.ts` runs everything against the local devnet
PDS.
