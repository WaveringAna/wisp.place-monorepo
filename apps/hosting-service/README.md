# Wisp Hosting Service

Minimal microservice for hosting static sites from the AT Protocol. Built with Hono and Bun.

## Features

- **Custom Domain Hosting**: Serve verified custom domains
- **Wisp.place Subdomains**: Serve registered `*.wisp.place` subdomains
- **DNS Hash Routing**: Support DNS verification via `hash.dns.wisp.place`
- **Site Addresses**: Serve each account's sites at `:label.sites.wisp.place/:site/*`, one origin per account
- **Direct File Serving**: Access sites via `sites.wisp.place/:identifier/:site/*`
- **Automatic Caching**: Downloads and caches sites locally on first access or via invalidation events from the firehose service
- **SSRF Protection**: Hardened fetch with timeout, size limits, and private IP blocking

## Routes

1. **Custom Domains** (`/*`)
   - Serves verified custom domains (example.com)
   - DB lookup: `custom_domains` table

2. **Wisp Subdomains** (`/*.wisp.place/*`)
   - Serves registered subdomains (alice.wisp.place)
   - DB lookup: `domains` table

3. **DNS Hash Routing** (`/hash.dns.wisp.place/*`)
   - DNS verification routing for custom domains
   - DB lookup: `custom_domains` by hash

4. **Site Addresses** (`/:label.sites.wisp.place/:site/*`)
   - Serves the sites of the account that claimed `:label.wisp.place`
   - DB lookup: `domains` for the owner, then the owner's claims, default claim and site pins (`domains` joined to `site_addresses`)
   - Each site has one canonical address: the claim it is pinned to, else the account's default claim, else its oldest claim. The owner's other claims 308 there, keeping path and query
   - An unclaimed label is a 404; `/:site` without a trailing slash 301s to `/:site/`
   - If the address lookup fails, answers 503 rather than guess the canonical address
   - **Automatic HTML path rewriting** with base `/:site/`

5. **Direct Serving** (`/sites.wisp.place/:identifier/:site/*`)
   - `:identifier` can be DID or handle
   - When the owner holds a claim, 308s to the site's canonical address, keeping the path below `:site` and the query. Owners without a claim, and any `place.wisp.fs` record from anyone, are served here
   - **Automatic HTML path rewriting** with base `/:identifier/:site/`

## Setup

```bash
# Install dependencies
bun install

# Copy environment file
cp .env.example .env

# Run in development
bun run dev

# Run in production
bun run start
```

## Environment Variables

- `DATABASE_URL` - PostgreSQL connection string
- `PORT` - HTTP server port (default: 3001)
- `BASE_HOST` - Base domain (default: wisp.place)

## Architecture

- **Hono**: Minimal web framework
- **Postgres**: Database for domain/site lookups
- **AT Protocol**: Decentralized storage
- **Redis**: Cache invalidation events from the firehose service
- **Bun**: Runtime and file serving

## Cache Structure

```
cache/sites/
  did:plc:abc123/
    sitename/
      index.html
      style.css
      assets/
        logo.png
```

## Health Check

```bash
curl http://localhost:3001/health
```

Returns firehose connection status and last event time.

## HTML Path Rewriting

When serving sites under a path prefix (`sites.wisp.place/:identifier/:site/` or `:label.sites.wisp.place/:site/`), HTML files are processed to rewrite absolute paths to work correctly in the subdirectory context.

The firehose service writes one pre-rewritten copy of each HTML file per address: `{did}/{rkey}/.rewritten/{path}` with base `/{did}/{rkey}/` for the shared host, and `{did}/{rkey}/.rewritten-rkey/{path}` with base `/{rkey}/` for site addresses. Each host reads only its own copy. When it is missing, the file is rewritten on demand and a `rewrite-miss` revalidation asks the firehose to write it.

**What gets rewritten:**
- `src` attributes (images, scripts, iframes)
- `href` attributes (links, stylesheets)
- `action` attributes (forms)
- `poster`, `data` attributes (media)
- `srcset` attributes (responsive images)

**What's preserved:**
- External URLs (`https://example.com/style.css`)
- Protocol-relative URLs (`//cdn.example.com/script.js`)
- Data URIs (`data:image/png;base64,...`)
- Anchors (`/#section`)
- Already relative paths (`./style.css`, `../images/logo.png`)

**Example:**
```html
<!-- Original HTML -->
<link rel="stylesheet" href="/style.css">
<img src="/images/logo.png">

<!-- Served at sites.wisp.place/did:plc:abc123/mysite/ becomes -->
<link rel="stylesheet" href="/did:plc:abc123/mysite/style.css">
<img src="/did:plc:abc123/mysite/images/logo.png">

<!-- Served at mysite--alice.sites.wisp.place/ stays -->
<link rel="stylesheet" href="/style.css">
<img src="/images/logo.png">
```

This ensures sites work correctly when served from subdirectories without requiring manual path adjustments.

## Security

### SSRF Protection

All external HTTP requests are protected against Server-Side Request Forgery (SSRF) attacks:

- **5-second timeout** on all requests
- **Size limits**: 1MB for JSON, 10MB default, 100MB for file blobs
- **Blocked private IP ranges**:
  - Loopback (127.0.0.0/8, ::1)
  - Private networks (10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16)
  - Link-local (169.254.0.0/16, fe80::/10)
  - Cloud metadata endpoints (169.254.169.254)
- **Protocol validation**: Only HTTP/HTTPS allowed
- **Streaming with size enforcement**: Prevents memory exhaustion from large responses
