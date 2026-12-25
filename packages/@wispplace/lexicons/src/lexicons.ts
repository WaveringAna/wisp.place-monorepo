/**
 * GENERATED CODE - DO NOT MODIFY
 */
import {
  type LexiconDoc,
  Lexicons,
  ValidationError,
  type ValidationResult,
} from '@atproto/lexicon'
import { type $Typed, is$typed, maybe$typed } from './util.js'

export const schemaDict = {
  PlaceWispV2AccountGetStatus: {
    lexicon: 1,
    id: 'place.wisp.v2.account.getStatus',
    defs: {
      main: {
        type: 'query',
        description:
          "The caller's account standing and the limits that apply to it.",
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['did', 'supporter', 'limits'],
            properties: {
              did: {
                type: 'string',
                format: 'did',
              },
              supporter: {
                type: 'boolean',
              },
              limits: {
                type: 'ref',
                ref: 'lex:place.wisp.v2.account.getStatus#limits',
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
        ],
      },
      limits: {
        type: 'object',
        required: [
          'siteBytes',
          'fileBytes',
          'fileCount',
          'privateSiteBytes',
          'privateSiteFileCount',
        ],
        properties: {
          siteBytes: {
            type: 'integer',
            minimum: 0,
            description: 'Largest total size of one site, in bytes.',
          },
          fileBytes: {
            type: 'integer',
            minimum: 0,
            description: 'Largest single file, in bytes.',
          },
          fileCount: {
            type: 'integer',
            minimum: 0,
            description: 'Most files in one site.',
          },
          privateSiteBytes: {
            type: 'integer',
            minimum: 0,
            description: 'Largest total size of one private site, in bytes.',
          },
          privateSiteFileCount: {
            type: 'integer',
            minimum: 0,
            description: 'Most files in one private site.',
          },
          wispSubdomains: {
            type: 'integer',
            minimum: 0,
            description:
              'Most wisp subdomains the account may hold. Absent when there is no limit.',
          },
        },
      },
    },
  },
  PlaceWispV2DomainAddSite: {
    lexicon: 1,
    id: 'place.wisp.v2.domain.addSite',
    defs: {
      main: {
        type: 'procedure',
        description: 'Map an owned domain to one owned site record.',
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['domain', 'siteRkey'],
            properties: {
              domain: {
                type: 'string',
                description: 'Fully-qualified domain to map.',
                minLength: 3,
                maxLength: 253,
              },
              siteRkey: {
                type: 'string',
                format: 'record-key',
                description:
                  'Owned place.wisp.fs record key to map this domain to.',
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['domain', 'kind', 'status', 'siteRkey', 'mapped'],
            properties: {
              domain: {
                type: 'string',
              },
              kind: {
                type: 'string',
                enum: ['wisp', 'custom'],
              },
              status: {
                type: 'string',
                enum: ['pendingVerification', 'verified'],
              },
              siteRkey: {
                type: 'string',
                format: 'record-key',
              },
              mapped: {
                type: 'boolean',
                const: true,
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidDomain',
          },
          {
            name: 'InvalidRequest',
          },
          {
            name: 'NotFound',
          },
        ],
      },
    },
  },
  PlaceWispV2DomainClaimSubdomain: {
    lexicon: 1,
    id: 'place.wisp.v2.domain.claimSubdomain',
    defs: {
      main: {
        type: 'procedure',
        description:
          'Claim a wisp.place subdomain handle for the authenticated DID.',
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['handle'],
            properties: {
              handle: {
                type: 'string',
                description: 'Subdomain label only (for example, alice).',
                minLength: 3,
                maxLength: 63,
              },
              siteRkey: {
                type: 'string',
                format: 'record-key',
                description:
                  'Optional place.wisp.fs rkey to map immediately after claim.',
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['domain', 'kind', 'status'],
            properties: {
              domain: {
                type: 'string',
              },
              kind: {
                type: 'string',
                enum: ['wisp'],
              },
              status: {
                type: 'string',
                enum: ['verified', 'alreadyClaimed'],
              },
              siteRkey: {
                type: 'string',
                format: 'record-key',
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidDomain',
          },
          {
            name: 'AlreadyClaimed',
          },
          {
            name: 'DomainLimitReached',
          },
          {
            name: 'RateLimitExceeded',
          },
        ],
      },
    },
  },
  PlaceWispV2DomainClaim: {
    lexicon: 1,
    id: 'place.wisp.v2.domain.claim',
    defs: {
      main: {
        type: 'procedure',
        description:
          'Claim a custom domain for the authenticated DID. Returns DNS setup instructions.',
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['domain'],
            properties: {
              domain: {
                type: 'string',
                description:
                  'Custom domain FQDN to claim (for example, example.com).',
                minLength: 3,
                maxLength: 253,
              },
              siteRkey: {
                type: 'string',
                format: 'record-key',
                description:
                  'Optional place.wisp.fs rkey to map immediately after claim.',
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['domain', 'status'],
            properties: {
              domain: {
                type: 'string',
              },
              kind: {
                type: 'string',
                enum: ['custom'],
              },
              status: {
                type: 'string',
                enum: ['alreadyClaimed', 'pendingVerification', 'verified'],
              },
              challengeId: {
                type: 'string',
                description:
                  'Identifier used to construct DNS challenge targets for custom domains.',
                minLength: 8,
                maxLength: 64,
              },
              txtName: {
                type: 'string',
                description:
                  'TXT hostname to set for ownership proof (custom domains).',
                minLength: 3,
                maxLength: 253,
              },
              txtValue: {
                type: 'string',
                format: 'did',
                description:
                  'TXT value to set for ownership proof (custom domains).',
              },
              cnameTarget: {
                type: 'string',
                description: 'Advisory CNAME target (custom domains).',
                minLength: 3,
                maxLength: 253,
              },
              siteRkey: {
                type: 'string',
                format: 'record-key',
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidDomain',
          },
          {
            name: 'AlreadyClaimed',
          },
          {
            name: 'DomainLimitReached',
          },
          {
            name: 'RateLimitExceeded',
          },
        ],
      },
    },
  },
  PlaceWispV2DomainDelete: {
    lexicon: 1,
    id: 'place.wisp.v2.domain.delete',
    defs: {
      main: {
        type: 'procedure',
        description: 'Delete a claimed domain owned by the authenticated DID.',
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['domain'],
            properties: {
              domain: {
                type: 'string',
                description:
                  'Fully-qualified domain to delete (wisp subdomain or custom domain).',
                minLength: 3,
                maxLength: 253,
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['domain', 'deleted'],
            properties: {
              domain: {
                type: 'string',
              },
              deleted: {
                type: 'boolean',
                const: true,
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidDomain',
          },
          {
            name: 'NotFound',
          },
        ],
      },
    },
  },
  PlaceWispV2DomainGetList: {
    lexicon: 1,
    id: 'place.wisp.v2.domain.getList',
    defs: {
      main: {
        type: 'query',
        description:
          'List domains for the authenticated DID (wisp subdomains + custom).',
        parameters: {
          type: 'params',
          properties: {
            fresh: {
              type: 'boolean',
              description:
                'Read the primary database instead of a replica, for a client waiting to see its own change.',
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['domains'],
            properties: {
              domains: {
                type: 'array',
                description: 'Domains owned by the caller DID.',
                items: {
                  type: 'ref',
                  ref: 'lex:place.wisp.v2.domain.getList#domainSummary',
                },
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidRequest',
          },
        ],
      },
      domainSummary: {
        type: 'object',
        description: 'Summary of a claimed domain for list views.',
        required: ['domain', 'kind', 'status', 'verified'],
        properties: {
          domain: {
            type: 'string',
            minLength: 3,
            maxLength: 253,
          },
          kind: {
            type: 'string',
            enum: ['wisp', 'custom'],
          },
          status: {
            type: 'string',
            enum: ['pendingVerification', 'verified'],
          },
          verified: {
            type: 'boolean',
          },
          siteRkey: {
            type: 'string',
            format: 'record-key',
          },
          lastCheckedAt: {
            type: 'string',
            format: 'datetime',
          },
          sitesDefault: {
            type: 'boolean',
            description:
              "Wisp subdomains only: whether this is the default address for the caller's sites.",
          },
          sitesHost: {
            type: 'string',
            description:
              'Wisp subdomains only: the host its site addresses are under, such as sites.wisp.place for my-blog--bunny.sites.wisp.place.',
          },
          challengeId: {
            type: 'string',
            description:
              'Custom domains only: identifier used to construct the DNS challenge targets.',
            minLength: 8,
            maxLength: 64,
          },
          txtName: {
            type: 'string',
            description:
              'Custom domains only: TXT hostname to set for ownership proof.',
            minLength: 3,
            maxLength: 253,
          },
          txtValue: {
            type: 'string',
            format: 'did',
            description:
              'Custom domains only: TXT value to set for ownership proof.',
          },
          cnameTarget: {
            type: 'string',
            description: 'Custom domains only: advisory CNAME target.',
            minLength: 3,
            maxLength: 253,
          },
          createdAt: {
            type: 'string',
            format: 'datetime',
            description: 'Custom domains only: when the domain was claimed.',
          },
          warning: {
            type: 'string',
            maxLength: 1000,
            description:
              'Custom domains only: the warning stored by the last DNS check, such as extra TXT records.',
          },
        },
      },
    },
  },
  PlaceWispV2DomainGetStatus: {
    lexicon: 1,
    id: 'place.wisp.v2.domain.getStatus',
    defs: {
      main: {
        type: 'query',
        description: 'Get current claim and verification status for a domain.',
        parameters: {
          type: 'params',
          required: ['domain'],
          properties: {
            domain: {
              type: 'string',
              description: 'Domain to inspect (FQDN, lowercase preferred).',
              minLength: 3,
              maxLength: 253,
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['domain', 'status'],
            properties: {
              domain: {
                type: 'string',
              },
              status: {
                type: 'string',
                enum: [
                  'unclaimed',
                  'pendingVerification',
                  'verified',
                  'alreadyClaimed',
                ],
              },
              kind: {
                type: 'string',
                enum: ['wisp', 'custom'],
              },
              verified: {
                type: 'boolean',
              },
              lastCheckedAt: {
                type: 'string',
                format: 'datetime',
              },
              lastError: {
                type: 'string',
                maxLength: 1000,
              },
              siteRkey: {
                type: 'string',
                format: 'record-key',
              },
            },
          },
        },
      },
    },
  },
  PlaceWispV2DomainRemoveSite: {
    lexicon: 1,
    id: 'place.wisp.v2.domain.removeSite',
    defs: {
      main: {
        type: 'procedure',
        description:
          'Unmap an owned domain from its site. The domain stays claimed and serves nothing until it is mapped again.',
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['domain'],
            properties: {
              domain: {
                type: 'string',
                minLength: 3,
                maxLength: 253,
                description: 'Fully-qualified domain to unmap.',
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['domain', 'kind', 'status', 'mapped'],
            properties: {
              domain: {
                type: 'string',
              },
              kind: {
                type: 'string',
                enum: ['wisp', 'custom'],
              },
              status: {
                type: 'string',
                enum: ['pendingVerification', 'verified'],
              },
              mapped: {
                type: 'boolean',
                const: false,
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidDomain',
          },
          {
            name: 'NotFound',
          },
        ],
      },
    },
  },
  PlaceWispV2DomainSetDefault: {
    lexicon: 1,
    id: 'place.wisp.v2.domain.setDefault',
    defs: {
      main: {
        type: 'procedure',
        description:
          "Make one of the caller's wisp subdomains the default address for their sites. Sites that have not chosen a subdomain of their own move to it; their previous address redirects.",
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['domain'],
            properties: {
              domain: {
                type: 'string',
                minLength: 3,
                maxLength: 253,
                description:
                  'A wisp subdomain the caller holds, such as bunny.wisp.place.',
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['domain', 'sitesHost'],
            properties: {
              domain: {
                type: 'string',
              },
              sitesHost: {
                type: 'string',
                description:
                  'The host site addresses of the default subdomain are under, such as sites.wisp.place for my-blog--bunny.sites.wisp.place.',
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidRequest',
          },
          {
            name: 'InvalidDomain',
          },
          {
            name: 'NotFound',
          },
        ],
      },
    },
  },
  PlaceWispV2DomainVerify: {
    lexicon: 1,
    id: 'place.wisp.v2.domain.verify',
    defs: {
      main: {
        type: 'procedure',
        description:
          'Run DNS verification for a custom domain owned by the authenticated DID and update its verified status.',
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['domain'],
            properties: {
              domain: {
                type: 'string',
                description:
                  'Custom domain FQDN to verify (for example, example.com).',
                minLength: 3,
                maxLength: 253,
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['domain', 'kind', 'status', 'verified'],
            properties: {
              domain: {
                type: 'string',
              },
              kind: {
                type: 'string',
                enum: ['custom'],
              },
              status: {
                type: 'string',
                enum: ['pendingVerification', 'verified'],
              },
              verified: {
                type: 'boolean',
              },
              error: {
                type: 'string',
                description:
                  'Human-readable reason verification did not pass (when not verified).',
              },
              warning: {
                type: 'string',
                description:
                  'Non-fatal advisory (for example, CNAME could not be confirmed due to flattening).',
              },
              txtFound: {
                type: 'string',
                description:
                  'The TXT value observed during verification, if any.',
              },
              cnameFound: {
                type: 'string',
                description:
                  'The CNAME target observed during verification, if any.',
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidDomain',
          },
          {
            name: 'NotFound',
          },
        ],
      },
    },
  },
  PlaceWispV2Domains: {
    lexicon: 1,
    id: 'place.wisp.v2.domains',
    defs: {
      main: {
        type: 'record',
        description:
          'Domain registration metadata for wisp.place subdomains and custom domains.',
        key: 'any',
        record: {
          type: 'object',
          required: ['domain', 'registration', 'createdAt', 'updatedAt'],
          properties: {
            domain: {
              type: 'string',
              description:
                'Lowercase FQDN for this registration (for example, alice.wisp.place or example.com).',
              minLength: 3,
              maxLength: 253,
            },
            registration: {
              type: 'union',
              refs: [
                'lex:place.wisp.v2.domains#wispRegistration',
                'lex:place.wisp.v2.domains#customRegistration',
              ],
            },
            siteRkey: {
              type: 'string',
              format: 'record-key',
              description:
                'Optional place.wisp.fs record key currently mapped to this domain.',
            },
            createdAt: {
              type: 'string',
              format: 'datetime',
            },
            updatedAt: {
              type: 'string',
              format: 'datetime',
            },
          },
        },
      },
      wispRegistration: {
        type: 'object',
        description:
          'Registration for a first-party subdomain under the wisp.place base host.',
        required: ['kind', 'handle'],
        properties: {
          kind: {
            type: 'string',
            const: 'wisp',
          },
          handle: {
            type: 'string',
            description: 'Subdomain label only (for example, alice).',
            minLength: 3,
            maxLength: 63,
          },
        },
      },
      customRegistration: {
        type: 'object',
        description: 'Registration metadata for a custom domain.',
        required: ['kind', 'challengeId', 'verification'],
        properties: {
          kind: {
            type: 'string',
            const: 'custom',
          },
          challengeId: {
            type: 'string',
            description:
              'Challenge identifier used to derive DNS setup instructions.',
            minLength: 8,
            maxLength: 64,
          },
          verification: {
            type: 'ref',
            ref: 'lex:place.wisp.v2.domains#verification',
          },
        },
      },
      verification: {
        type: 'object',
        description: 'Latest verification state for a custom domain.',
        required: ['status', 'method'],
        properties: {
          status: {
            type: 'string',
            enum: ['pending', 'verified', 'failed'],
          },
          method: {
            type: 'string',
            enum: ['txt-did-v1'],
          },
          lastCheckedAt: {
            type: 'string',
            format: 'datetime',
          },
          verifiedAt: {
            type: 'string',
            format: 'datetime',
          },
          lastError: {
            type: 'string',
            maxLength: 1000,
          },
        },
      },
    },
  },
  PlaceWispFs: {
    lexicon: 1,
    id: 'place.wisp.fs',
    defs: {
      main: {
        type: 'record',
        description: 'Virtual filesystem manifest for a Wisp site',
        record: {
          type: 'object',
          required: ['site', 'root', 'createdAt'],
          properties: {
            site: {
              type: 'string',
            },
            root: {
              type: 'ref',
              ref: 'lex:place.wisp.fs#directory',
            },
            fileCount: {
              type: 'integer',
              minimum: 0,
              maximum: 1000,
            },
            createdAt: {
              type: 'string',
              format: 'datetime',
            },
          },
        },
      },
      file: {
        type: 'object',
        required: ['type', 'blob'],
        properties: {
          type: {
            type: 'string',
            const: 'file',
          },
          blob: {
            type: 'blob',
            accept: ['*/*'],
            maxSize: 1000000000,
            description: 'Content blob ref',
          },
          encoding: {
            type: 'string',
            enum: ['gzip'],
            description: 'Content encoding (e.g., gzip for compressed files)',
          },
          mimeType: {
            type: 'string',
            description: 'Original MIME type before compression',
          },
          base64: {
            type: 'boolean',
            description:
              'True if blob content is base64-encoded (used to bypass PDS content sniffing)',
          },
        },
      },
      directory: {
        type: 'object',
        required: ['type', 'entries'],
        properties: {
          type: {
            type: 'string',
            const: 'directory',
          },
          entries: {
            type: 'array',
            maxLength: 500,
            items: {
              type: 'ref',
              ref: 'lex:place.wisp.fs#entry',
            },
          },
        },
      },
      entry: {
        type: 'object',
        required: ['name', 'node'],
        properties: {
          name: {
            type: 'string',
            maxLength: 255,
          },
          node: {
            type: 'union',
            refs: [
              'lex:place.wisp.fs#file',
              'lex:place.wisp.fs#directory',
              'lex:place.wisp.fs#subfs',
            ],
          },
        },
      },
      subfs: {
        type: 'object',
        required: ['type', 'subject'],
        properties: {
          type: {
            type: 'string',
            const: 'subfs',
          },
          subject: {
            type: 'string',
            format: 'at-uri',
            description:
              'AT-URI pointing to a place.wisp.subfs record containing this subtree.',
          },
          flat: {
            type: 'boolean',
            description:
              "If true (default), the subfs record's root entries are merged (flattened) into the parent directory, replacing the subfs entry. If false, the subfs entries are placed in a subdirectory with the subfs entry's name. Flat merging is useful for splitting large directories across multiple records while maintaining a flat structure.",
          },
        },
      },
    },
  },
  PlaceWispV2PrivateSiteCreateShare: {
    lexicon: 1,
    id: 'place.wisp.v2.privateSite.createShare',
    defs: {
      main: {
        type: 'procedure',
        description:
          "Create a share link for an owned private site. The returned token is the access credential and is shown exactly once; only its hash is stored. A share can never outlive its site, so its expiry is clamped to the site's expiry.",
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['siteId'],
            properties: {
              siteId: {
                type: 'string',
                format: 'record-key',
              },
              label: {
                type: 'string',
                maxLength: 128,
                description: 'Optional human label for this link.',
              },
              expiryMinutes: {
                type: 'integer',
                minimum: 0,
                description:
                  'Minutes until this link expires. Omit for the configured default; 0 for no expiry of its own.',
              },
              audienceDid: {
                type: 'string',
                format: 'did',
                description:
                  'Restrict this link to a single account. The recipient must be signed in as this DID; the link alone grants nothing. Omit for a bearer link that anyone holding the URL can open, including people without an atproto account.',
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['shareId', 'siteId', 'url', 'createdAt'],
            properties: {
              shareId: {
                type: 'string',
              },
              siteId: {
                type: 'string',
                format: 'record-key',
              },
              url: {
                type: 'string',
                description:
                  'Short, human-friendly share link (wisp.place/p/<token>). Contains the credential and is returned exactly once.',
              },
              expiresAt: {
                type: 'string',
                format: 'datetime',
              },
              createdAt: {
                type: 'string',
                format: 'datetime',
              },
              audienceDid: {
                type: 'string',
                format: 'did',
                description:
                  'Set when this link is restricted to a single account.',
              },
              directUrl: {
                type: 'string',
                format: 'uri',
                description:
                  "The same credential on the site's own origin. Equivalent to `url`; useful when a link should not route through wisp.place.",
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidRequest',
          },
          {
            name: 'NotFound',
          },
        ],
      },
    },
  },
  PlaceWispV2PrivateSiteCreate: {
    lexicon: 1,
    id: 'place.wisp.v2.privateSite.create',
    defs: {
      main: {
        type: 'procedure',
        description:
          "Create a private site from an uploaded archive. Private sites are stored only by the wisp hosting service and are never written to the owner's PDS, because atproto repo records and blobs are publicly readable and broadcast over the firehose. Access is granted to the owner's authenticated account and to any share links they create.",
        input: {
          encoding: 'multipart/form-data',
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: [
              'siteId',
              'name',
              'fileCount',
              'totalBytes',
              'createdAt',
              'url',
            ],
            properties: {
              siteId: {
                type: 'string',
                format: 'record-key',
                description:
                  'Stable identifier for this private site. Record-key syntax so it can become a permissioned-space key in v2.',
              },
              name: {
                type: 'string',
                description: 'Display name. Not an identifier.',
              },
              fileCount: {
                type: 'integer',
              },
              totalBytes: {
                type: 'integer',
              },
              expiresAt: {
                type: 'string',
                format: 'datetime',
                description: 'Absent when the site never expires.',
              },
              createdAt: {
                type: 'string',
                format: 'datetime',
              },
              url: {
                type: 'string',
                description:
                  'Owner-facing URL. Requires an authenticated session.',
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidRequest',
          },
          {
            name: 'PayloadTooLarge',
          },
        ],
      },
    },
  },
  PlaceWispV2PrivateSiteDelete: {
    lexicon: 1,
    id: 'place.wisp.v2.privateSite.delete',
    defs: {
      main: {
        type: 'procedure',
        description:
          'Delete an owned private site, its stored files, and all of its share links.',
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['siteId'],
            properties: {
              siteId: {
                type: 'string',
                format: 'record-key',
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['siteId', 'deleted'],
            properties: {
              siteId: {
                type: 'string',
                format: 'record-key',
              },
              deleted: {
                type: 'boolean',
                const: true,
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidRequest',
          },
          {
            name: 'NotFound',
          },
        ],
      },
    },
  },
  PlaceWispV2PrivateSiteListShares: {
    lexicon: 1,
    id: 'place.wisp.v2.privateSite.listShares',
    defs: {
      main: {
        type: 'query',
        description:
          'List share links for an owned private site. Never returns share tokens, only their non-secret display prefix.',
        parameters: {
          type: 'params',
          required: ['siteId'],
          properties: {
            siteId: {
              type: 'string',
              format: 'record-key',
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['shares'],
            properties: {
              shares: {
                type: 'array',
                items: {
                  type: 'ref',
                  ref: 'lex:place.wisp.v2.privateSite.listShares#share',
                },
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'NotFound',
          },
        ],
      },
      share: {
        type: 'object',
        required: ['shareId', 'tokenPrefix', 'createdAt', 'status'],
        properties: {
          shareId: {
            type: 'string',
          },
          tokenPrefix: {
            type: 'string',
            description:
              'Non-secret leading fragment, for identification only.',
          },
          label: {
            type: 'string',
          },
          expiresAt: {
            type: 'string',
            format: 'datetime',
          },
          revokedAt: {
            type: 'string',
            format: 'datetime',
          },
          createdAt: {
            type: 'string',
            format: 'datetime',
          },
          lastUsedAt: {
            type: 'string',
            format: 'datetime',
          },
          status: {
            type: 'string',
            enum: ['active', 'expired', 'revoked'],
          },
          audienceDid: {
            type: 'string',
            format: 'did',
            description:
              'Set when this link is restricted to a single account.',
          },
        },
      },
    },
  },
  PlaceWispV2PrivateSiteList: {
    lexicon: 1,
    id: 'place.wisp.v2.privateSite.list',
    defs: {
      main: {
        type: 'query',
        description:
          "List private sites owned by the authenticated account. Only ever returns the caller's own sites.",
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['sites'],
            properties: {
              sites: {
                type: 'array',
                items: {
                  type: 'ref',
                  ref: 'lex:place.wisp.v2.privateSite.list#privateSiteSummary',
                },
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
        ],
      },
      privateSiteSummary: {
        type: 'object',
        required: [
          'siteId',
          'name',
          'fileCount',
          'totalBytes',
          'createdAt',
          'shareCount',
          'expired',
        ],
        properties: {
          siteId: {
            type: 'string',
            format: 'record-key',
          },
          name: {
            type: 'string',
          },
          fileCount: {
            type: 'integer',
          },
          totalBytes: {
            type: 'integer',
          },
          expiresAt: {
            type: 'string',
            format: 'datetime',
          },
          createdAt: {
            type: 'string',
            format: 'datetime',
          },
          shareCount: {
            type: 'integer',
            description: 'Number of share links that currently grant access.',
          },
          expired: {
            type: 'boolean',
          },
          url: {
            type: 'string',
            description:
              'Owner-facing URL. Opening it needs an owner session; place.wisp.v2.privateSite.open returns a link that starts one.',
          },
        },
      },
    },
  },
  PlaceWispV2PrivateSiteOpen: {
    lexicon: 1,
    id: 'place.wisp.v2.privateSite.open',
    defs: {
      main: {
        type: 'procedure',
        description:
          'Get a short-lived, single-use link that signs the owner in to an owned private site.',
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['siteId'],
            properties: {
              siteId: {
                type: 'string',
                format: 'record-key',
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['url'],
            properties: {
              url: {
                type: 'string',
                format: 'uri',
                description:
                  'Open it promptly: it expires within minutes and works once.',
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'NotFound',
          },
        ],
      },
    },
  },
  PlaceWispV2PrivateSiteRevokeShare: {
    lexicon: 1,
    id: 'place.wisp.v2.privateSite.revokeShare',
    defs: {
      main: {
        type: 'procedure',
        description:
          'Revoke a share link. Revocation takes effect immediately and is permanent.',
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['siteId', 'shareId'],
            properties: {
              siteId: {
                type: 'string',
                format: 'record-key',
              },
              shareId: {
                type: 'string',
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['shareId', 'revoked'],
            properties: {
              shareId: {
                type: 'string',
              },
              revoked: {
                type: 'boolean',
                const: true,
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidRequest',
          },
          {
            name: 'NotFound',
          },
        ],
      },
    },
  },
  PlaceWispV2SecretCreate: {
    lexicon: 1,
    id: 'place.wisp.v2.secret.create',
    defs: {
      main: {
        type: 'procedure',
        description:
          'Create a named webhook signing secret. The server generates a random token unless the caller supplies one; the token is returned once in the response. Reference the secret by name via secretId in place.wisp.v2.wh.',
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['name'],
            properties: {
              name: {
                type: 'string',
                format: 'record-key',
                maxLength: 64,
                description:
                  'Unique 1–64 character secret ID scoped to the caller DID. Use ASCII letters, digits, dots, underscores, and hyphens only.',
              },
              token: {
                type: 'string',
                minLength: 32,
                maxLength: 256,
                description:
                  'Optional caller-supplied signing token: 32–256 printable ASCII characters, no whitespace. Omit it to have the server generate one. Use this to register a secret the receiving system already generated.',
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['name', 'token', 'createdAt'],
            properties: {
              name: {
                type: 'string',
              },
              token: {
                type: 'string',
                description:
                  'The signing token. Only returned at creation time — store it now.',
              },
              createdAt: {
                type: 'string',
                format: 'datetime',
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidRequest',
          },
          {
            name: 'AlreadyExists',
          },
        ],
      },
    },
  },
  PlaceWispV2SecretDelete: {
    lexicon: 1,
    id: 'place.wisp.v2.secret.delete',
    defs: {
      main: {
        type: 'procedure',
        description: 'Delete a webhook signing secret by name.',
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['name'],
            properties: {
              name: {
                type: 'string',
                format: 'record-key',
                maxLength: 64,
                description:
                  '1–64 character server-managed secret ID. Use ASCII letters, digits, dots, underscores, and hyphens only.',
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidRequest',
          },
          {
            name: 'NotFound',
          },
        ],
      },
    },
  },
  PlaceWispV2SecretList: {
    lexicon: 1,
    id: 'place.wisp.v2.secret.list',
    defs: {
      main: {
        type: 'query',
        description:
          'List webhook signing secrets for the caller DID. Token values are never returned.',
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['secrets'],
            properties: {
              secrets: {
                type: 'array',
                items: {
                  type: 'ref',
                  ref: 'lex:place.wisp.v2.secret.list#secretMeta',
                },
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
        ],
      },
      secretMeta: {
        type: 'object',
        required: ['name', 'createdAt'],
        properties: {
          name: {
            type: 'string',
          },
          createdAt: {
            type: 'string',
            format: 'datetime',
          },
          lastRotatedAt: {
            type: 'string',
            format: 'datetime',
          },
        },
      },
    },
  },
  PlaceWispV2SecretRotate: {
    lexicon: 1,
    id: 'place.wisp.v2.secret.rotate',
    defs: {
      main: {
        type: 'procedure',
        description:
          'Rotate a webhook signing secret to a newly generated token, or to a caller-supplied one. The old token stops working immediately. The new token is only returned in this response.',
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['name'],
            properties: {
              name: {
                type: 'string',
                format: 'record-key',
                maxLength: 64,
                description:
                  '1–64 character server-managed secret ID. Use ASCII letters, digits, dots, underscores, and hyphens only.',
              },
              token: {
                type: 'string',
                minLength: 32,
                maxLength: 256,
                description:
                  'Optional caller-supplied signing token: 32–256 printable ASCII characters, no whitespace. Omit it to have the server generate one.',
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['name', 'token', 'rotatedAt'],
            properties: {
              name: {
                type: 'string',
              },
              token: {
                type: 'string',
                description:
                  'The new signing token. Only returned here — store it now.',
              },
              rotatedAt: {
                type: 'string',
                format: 'datetime',
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidRequest',
          },
          {
            name: 'NotFound',
          },
        ],
      },
    },
  },
  PlaceWispSettings: {
    lexicon: 1,
    id: 'place.wisp.settings',
    defs: {
      main: {
        type: 'record',
        description:
          'Configuration settings for a static site hosted on wisp.place',
        key: 'any',
        record: {
          type: 'object',
          properties: {
            directoryListing: {
              type: 'boolean',
              description:
                'Enable directory listing mode for paths that resolve to directories without an index file. Incompatible with spaMode.',
              default: false,
            },
            spaMode: {
              type: 'string',
              description:
                "File to serve for all routes (e.g., 'index.html'). When set, enables SPA mode where all non-file requests are routed to this file. Incompatible with directoryListing and custom404.",
              maxLength: 500,
            },
            custom404: {
              type: 'string',
              description:
                'Custom 404 error page file path. Incompatible with directoryListing and spaMode.',
              maxLength: 500,
            },
            indexFiles: {
              type: 'array',
              description:
                "Ordered list of files to try when serving a directory. Defaults to ['index.html'] if not specified.",
              items: {
                type: 'string',
                maxLength: 255,
              },
              maxLength: 10,
            },
            cleanUrls: {
              type: 'boolean',
              description:
                "Enable clean URL routing. When enabled, '/about' will attempt to serve '/about.html' or '/about/index.html' automatically.",
              default: false,
            },
            headers: {
              type: 'array',
              description: 'Custom HTTP headers to set on responses',
              items: {
                type: 'ref',
                ref: 'lex:place.wisp.settings#customHeader',
              },
              maxLength: 50,
            },
          },
        },
      },
      customHeader: {
        type: 'object',
        description: 'Custom HTTP header configuration',
        required: ['name', 'value'],
        properties: {
          name: {
            type: 'string',
            description:
              "HTTP header name (e.g., 'Cache-Control', 'X-Frame-Options')",
            maxLength: 100,
          },
          value: {
            type: 'string',
            description: 'HTTP header value',
            maxLength: 1000,
          },
          path: {
            type: 'string',
            description:
              "Optional glob pattern to apply this header to specific paths (e.g., '*.html', '/assets/*'). If not specified, applies to all paths.",
            maxLength: 500,
          },
        },
      },
    },
  },
  PlaceWispV2SiteAwaitRecord: {
    lexicon: 1,
    id: 'place.wisp.v2.site.awaitRecord',
    defs: {
      main: {
        type: 'query',
        description:
          'Read deployment progress for one public site revision. With after, wait up to five seconds for the snapshot to change. An unchanged result is not a failure.',
        parameters: {
          type: 'params',
          required: ['uri', 'cid'],
          properties: {
            uri: {
              type: 'string',
              format: 'at-uri',
              description:
                "The caller's place.wisp.fs record URI, with a DID authority.",
            },
            cid: {
              type: 'string',
              format: 'cid',
              description: 'Manifest CID returned by the PDS write.',
            },
            after: {
              type: 'integer',
              minimum: 0,
              description:
                'Revision from the previous response. Omit for an immediate snapshot.',
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['uri', 'cid', 'status', 'revision'],
            properties: {
              uri: {
                type: 'string',
                format: 'at-uri',
                description:
                  "The caller's place.wisp.fs record URI, with a DID authority.",
              },
              cid: {
                type: 'string',
                format: 'cid',
                description: 'Manifest CID returned by the PDS write.',
              },
              status: {
                type: 'string',
                knownValues: [
                  'waiting',
                  'processing',
                  'propagating',
                  'live',
                  'rejected',
                  'superseded',
                ],
                description:
                  'Only live confirms that all configured edges applied the update.',
              },
              revision: {
                type: 'integer',
                minimum: 0,
                description: 'Opaque change cursor for this URI and CID.',
              },
              filesCompleted: {
                type: 'integer',
                minimum: 0,
              },
              filesTotal: {
                type: 'integer',
                minimum: 0,
              },
              pendingEdges: {
                type: 'array',
                maxLength: 32,
                items: {
                  type: 'string',
                  maxLength: 32,
                },
              },
              reason: {
                type: 'string',
                maxLength: 64,
                description:
                  'Stable reason for rejection, without upstream error text.',
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidRequest',
          },
          {
            name: 'Overloaded',
          },
          {
            name: 'Unavailable',
          },
        ],
      },
    },
  },
  PlaceWispV2SiteDelete: {
    lexicon: 1,
    id: 'place.wisp.v2.site.delete',
    defs: {
      main: {
        type: 'procedure',
        description:
          'Delete one owned site metadata entry and unmap any domains pointing to it.',
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['siteRkey'],
            properties: {
              siteRkey: {
                type: 'string',
                format: 'record-key',
                description:
                  'Owned place.wisp.fs record key to delete from wisp metadata.',
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['siteRkey', 'deleted', 'unmappedDomains'],
            properties: {
              siteRkey: {
                type: 'string',
                format: 'record-key',
              },
              deleted: {
                type: 'boolean',
                const: true,
              },
              unmappedDomains: {
                type: 'array',
                description:
                  'Domains that were detached from this site before deletion.',
                items: {
                  type: 'ref',
                  ref: 'lex:place.wisp.v2.site.delete#unmappedDomain',
                },
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidRequest',
          },
          {
            name: 'NotFound',
          },
        ],
      },
      unmappedDomain: {
        type: 'object',
        required: ['domain', 'kind', 'status'],
        properties: {
          domain: {
            type: 'string',
            minLength: 3,
            maxLength: 253,
          },
          kind: {
            type: 'string',
            enum: ['wisp', 'custom'],
          },
          status: {
            type: 'string',
            enum: ['pendingVerification', 'verified'],
          },
        },
      },
    },
  },
  PlaceWispV2SiteGetDomains: {
    lexicon: 1,
    id: 'place.wisp.v2.site.getDomains',
    defs: {
      main: {
        type: 'query',
        description: 'List domains currently mapped to a specific site.',
        parameters: {
          type: 'params',
          required: ['did', 'rkey'],
          properties: {
            did: {
              type: 'string',
              format: 'did',
            },
            rkey: {
              type: 'string',
              format: 'record-key',
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['domains'],
            properties: {
              domains: {
                type: 'array',
                items: {
                  type: 'ref',
                  ref: 'lex:place.wisp.v2.site.getDomains#siteDomain',
                },
              },
            },
          },
        },
      },
      siteDomain: {
        type: 'object',
        required: ['domain', 'kind', 'status', 'verified'],
        properties: {
          domain: {
            type: 'string',
            minLength: 3,
            maxLength: 253,
          },
          kind: {
            type: 'string',
            enum: ['wisp', 'custom'],
          },
          status: {
            type: 'string',
            enum: ['pendingVerification', 'verified'],
          },
          verified: {
            type: 'boolean',
          },
        },
      },
    },
  },
  PlaceWispV2SiteGetList: {
    lexicon: 1,
    id: 'place.wisp.v2.site.getList',
    defs: {
      main: {
        type: 'query',
        description:
          'List owned sites and the domains currently mapped to each site.',
        parameters: {
          type: 'params',
          properties: {
            fresh: {
              type: 'boolean',
              description:
                'Read the primary database instead of a replica, for a client waiting to see its own change.',
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['sites'],
            properties: {
              sites: {
                type: 'array',
                items: {
                  type: 'ref',
                  ref: 'lex:place.wisp.v2.site.getList#siteSummary',
                },
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
        ],
      },
      siteSummary: {
        type: 'object',
        required: ['siteRkey', 'domains'],
        properties: {
          siteRkey: {
            type: 'string',
            format: 'record-key',
          },
          displayName: {
            type: 'string',
            maxLength: 200,
          },
          createdAt: {
            type: 'string',
            format: 'datetime',
          },
          updatedAt: {
            type: 'string',
            format: 'datetime',
          },
          domains: {
            type: 'array',
            items: {
              type: 'ref',
              ref: 'lex:place.wisp.v2.site.getList#siteDomain',
            },
          },
          address: {
            type: 'ref',
            ref: 'lex:place.wisp.v2.site.getList#siteAddress',
            description:
              'Where the site answers on a wisp subdomain. Absent when the caller holds no wisp subdomain; the site is then served at sites.<base host>/<did>/<siteRkey>/ only.',
          },
          recordCid: {
            type: 'string',
            format: 'cid',
            description:
              'CID of the place.wisp.fs record the cached site was built from, so a client can tell when its own deploy has landed.',
          },
          needsAttention: {
            type: 'boolean',
            description:
              "True when the host gave up fetching some of the site's files; it answers 503 for them until the site is deployed again.",
          },
        },
      },
      siteAddress: {
        type: 'object',
        required: ['siteRkey', 'domain', 'url', 'pinned'],
        properties: {
          siteRkey: {
            type: 'string',
            format: 'record-key',
          },
          domain: {
            type: 'string',
            description:
              'The wisp subdomain the site answers under, such as bunny.wisp.place.',
          },
          url: {
            type: 'string',
            format: 'uri',
            description:
              "The site's canonical URL, such as https://my-blog--bunny.sites.wisp.place/.",
          },
          pinned: {
            type: 'boolean',
            description:
              'True when the site chose this subdomain itself; false when it follows the account default.',
          },
        },
      },
      siteDomain: {
        type: 'object',
        required: ['domain', 'kind', 'status', 'verified'],
        properties: {
          domain: {
            type: 'string',
            minLength: 3,
            maxLength: 253,
          },
          kind: {
            type: 'string',
            enum: ['wisp', 'custom'],
          },
          status: {
            type: 'string',
            enum: ['pendingVerification', 'verified'],
          },
          verified: {
            type: 'boolean',
          },
        },
      },
    },
  },
  PlaceWispV2SiteSetAddress: {
    lexicon: 1,
    id: 'place.wisp.v2.site.setAddress',
    defs: {
      main: {
        type: 'procedure',
        description:
          "Choose which of the caller's wisp subdomains a site answers at (<siteRkey>--<label>.sites.<base host>/). Every other subdomain of the caller, and the shared sites host path, redirect there.",
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['siteRkey'],
            properties: {
              siteRkey: {
                type: 'string',
                format: 'record-key',
                description:
                  "The caller's place.wisp.fs record key. The site does not have to be cached yet.",
              },
              domain: {
                type: 'string',
                minLength: 3,
                maxLength: 253,
                description:
                  "A wisp subdomain the caller holds, such as bunny.wisp.place. Omit to follow the account's default subdomain.",
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['siteRkey'],
            properties: {
              siteRkey: {
                type: 'string',
                format: 'record-key',
              },
              address: {
                type: 'ref',
                ref: 'lex:place.wisp.v2.site.getList#siteAddress',
                description:
                  'Where the site now answers. Absent only when the domain was omitted and the caller holds no wisp subdomain.',
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidRequest',
          },
          {
            name: 'InvalidDomain',
          },
          {
            name: 'NotFound',
            description:
              'The domain is not a wisp subdomain held by the caller.',
          },
        ],
      },
    },
  },
  PlaceWispV2SiteSync: {
    lexicon: 1,
    id: 'place.wisp.v2.site.sync',
    defs: {
      main: {
        type: 'procedure',
        description:
          "Queue every place.wisp.fs record on the caller's PDS that the host is missing or holds at an older CID. Records are listed through the caller's public repo; the host then fetches the files as it does for any update.",
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['found', 'queued'],
            properties: {
              found: {
                type: 'integer',
                minimum: 0,
                description: "place.wisp.fs records found on the caller's PDS.",
              },
              queued: {
                type: 'integer',
                minimum: 0,
                description: 'Sites handed to the host to fetch.',
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'RateLimitExceeded',
            description: 'The caller synced moments ago; try again shortly.',
          },
          {
            name: 'UpstreamFailure',
            description:
              "The caller's PDS could not be resolved or did not answer.",
          },
        ],
      },
    },
  },
  PlaceWispSubfs: {
    lexicon: 1,
    id: 'place.wisp.subfs',
    defs: {
      main: {
        type: 'record',
        description:
          'Virtual filesystem subtree referenced by place.wisp.fs records. When a subfs entry is expanded, its root entries are merged (flattened) into the parent directory, allowing large directories to be split across multiple records while maintaining a flat structure.',
        record: {
          type: 'object',
          required: ['root', 'createdAt'],
          properties: {
            root: {
              type: 'ref',
              ref: 'lex:place.wisp.subfs#directory',
            },
            fileCount: {
              type: 'integer',
              minimum: 0,
              maximum: 1000,
            },
            createdAt: {
              type: 'string',
              format: 'datetime',
            },
          },
        },
      },
      file: {
        type: 'object',
        required: ['type', 'blob'],
        properties: {
          type: {
            type: 'string',
            const: 'file',
          },
          blob: {
            type: 'blob',
            accept: ['*/*'],
            maxSize: 1000000000,
            description: 'Content blob ref',
          },
          encoding: {
            type: 'string',
            enum: ['gzip'],
            description: 'Content encoding (e.g., gzip for compressed files)',
          },
          mimeType: {
            type: 'string',
            description: 'Original MIME type before compression',
          },
          base64: {
            type: 'boolean',
            description:
              'True if blob content is base64-encoded (used to bypass PDS content sniffing)',
          },
        },
      },
      directory: {
        type: 'object',
        required: ['type', 'entries'],
        properties: {
          type: {
            type: 'string',
            const: 'directory',
          },
          entries: {
            type: 'array',
            maxLength: 500,
            items: {
              type: 'ref',
              ref: 'lex:place.wisp.subfs#entry',
            },
          },
        },
      },
      entry: {
        type: 'object',
        required: ['name', 'node'],
        properties: {
          name: {
            type: 'string',
            maxLength: 255,
          },
          node: {
            type: 'union',
            refs: [
              'lex:place.wisp.subfs#file',
              'lex:place.wisp.subfs#directory',
              'lex:place.wisp.subfs#subfs',
            ],
          },
        },
      },
      subfs: {
        type: 'object',
        required: ['type', 'subject'],
        properties: {
          type: {
            type: 'string',
            const: 'subfs',
          },
          subject: {
            type: 'string',
            format: 'at-uri',
            description:
              "AT-URI pointing to another place.wisp.subfs record for nested subtrees. When expanded, the referenced record's root entries are merged (flattened) into the parent directory, allowing recursive splitting of large directory structures.",
          },
        },
      },
    },
  },
  PlaceWispV2TransferAccept: {
    lexicon: 1,
    id: 'place.wisp.v2.transfer.accept',
    defs: {
      main: {
        type: 'procedure',
        description:
          'Accept a live offer made to the caller. The subject changes owner at once. A custom domain moves only when its _wisp TXT record already names the recipient; it may name both accounts during the move.',
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['subject'],
            properties: {
              subject: {
                type: 'union',
                refs: [
                  'lex:place.wisp.v2.transfer.defs#domainSubject',
                  'lex:place.wisp.v2.transfer.defs#privateSiteSubject',
                ],
                closed: true,
              },
              siteRkey: {
                type: 'string',
                format: 'record-key',
                description:
                  'Domains only: map the domain to this site of the caller on arrival.',
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['subject', 'sender'],
            properties: {
              subject: {
                type: 'union',
                refs: [
                  'lex:place.wisp.v2.transfer.defs#domainSubject',
                  'lex:place.wisp.v2.transfer.defs#privateSiteSubject',
                ],
                closed: true,
              },
              sender: {
                type: 'string',
                format: 'did',
              },
              siteRkey: {
                type: 'string',
                format: 'record-key',
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'NotFound',
            description:
              'No live offer to the caller, or the sender no longer holds the subject.',
          },
          {
            name: 'DomainLimitReached',
          },
          {
            name: 'SiteNotReady',
            description: 'The site named by siteRkey is still being processed.',
          },
          {
            name: 'OwnershipNotProven',
            description:
              "The custom domain's _wisp TXT record does not name the caller yet; the message names the record to add.",
          },
        ],
      },
    },
  },
  PlaceWispV2TransferCancel: {
    lexicon: 1,
    id: 'place.wisp.v2.transfer.cancel',
    defs: {
      main: {
        type: 'procedure',
        description:
          'Withdraw an offer the caller made, or decline one made to the caller.',
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['subject'],
            properties: {
              subject: {
                type: 'union',
                refs: [
                  'lex:place.wisp.v2.transfer.defs#domainSubject',
                  'lex:place.wisp.v2.transfer.defs#privateSiteSubject',
                ],
                closed: true,
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['subject', 'cancelled'],
            properties: {
              subject: {
                type: 'union',
                refs: [
                  'lex:place.wisp.v2.transfer.defs#domainSubject',
                  'lex:place.wisp.v2.transfer.defs#privateSiteSubject',
                ],
                closed: true,
              },
              cancelled: {
                type: 'boolean',
                const: true,
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'NotFound',
          },
        ],
      },
    },
  },
  PlaceWispV2TransferDefs: {
    lexicon: 1,
    id: 'place.wisp.v2.transfer.defs',
    defs: {
      domainSubject: {
        type: 'object',
        required: ['domain'],
        properties: {
          domain: {
            type: 'string',
            minLength: 3,
            maxLength: 253,
            description: 'A wisp subdomain or custom domain the sender holds.',
          },
        },
      },
      privateSiteSubject: {
        type: 'object',
        required: ['siteId'],
        properties: {
          siteId: {
            type: 'string',
            format: 'record-key',
          },
        },
      },
      offerView: {
        type: 'object',
        description:
          'An offer to hand a domain or private site to another account.',
        required: ['subject', 'sender', 'recipient', 'createdAt', 'expiresAt'],
        properties: {
          subject: {
            type: 'union',
            refs: [
              'lex:place.wisp.v2.transfer.defs#domainSubject',
              'lex:place.wisp.v2.transfer.defs#privateSiteSubject',
            ],
            closed: true,
          },
          sender: {
            type: 'string',
            format: 'did',
          },
          recipient: {
            type: 'string',
            format: 'did',
          },
          createdAt: {
            type: 'string',
            format: 'datetime',
          },
          expiresAt: {
            type: 'string',
            format: 'datetime',
          },
        },
      },
    },
  },
  PlaceWispV2TransferList: {
    lexicon: 1,
    id: 'place.wisp.v2.transfer.list',
    defs: {
      main: {
        type: 'query',
        description:
          'Live offers made to and by the caller. Offers whose sender no longer holds the subject are left out.',
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['incoming', 'outgoing'],
            properties: {
              incoming: {
                type: 'array',
                items: {
                  type: 'ref',
                  ref: 'lex:place.wisp.v2.transfer.defs#offerView',
                },
              },
              outgoing: {
                type: 'array',
                items: {
                  type: 'ref',
                  ref: 'lex:place.wisp.v2.transfer.defs#offerView',
                },
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
        ],
      },
    },
  },
  PlaceWispV2TransferOffer: {
    lexicon: 1,
    id: 'place.wisp.v2.transfer.offer',
    defs: {
      main: {
        type: 'procedure',
        description:
          'Offer a domain or private site the caller holds to another account. A new offer for the same subject replaces the old one; offers expire after 7 days.',
        input: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['subject', 'recipient'],
            properties: {
              subject: {
                type: 'union',
                refs: [
                  'lex:place.wisp.v2.transfer.defs#domainSubject',
                  'lex:place.wisp.v2.transfer.defs#privateSiteSubject',
                ],
                closed: true,
              },
              recipient: {
                type: 'string',
                format: 'did',
                description: 'The account to offer it to; not the caller.',
              },
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'ref',
            ref: 'lex:place.wisp.v2.transfer.defs#offerView',
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
          {
            name: 'InvalidRequest',
            description: 'The recipient is the caller.',
          },
          {
            name: 'NotFound',
            description: 'The caller does not hold the subject.',
          },
        ],
      },
    },
  },
  PlaceWispV2WebhookListDeliveries: {
    lexicon: 1,
    id: 'place.wisp.v2.webhook.listDeliveries',
    defs: {
      main: {
        type: 'query',
        description:
          "The caller's most recent webhook deliveries, newest first.",
        parameters: {
          type: 'params',
          properties: {
            limit: {
              type: 'integer',
              minimum: 1,
              maximum: 100,
              default: 100,
            },
          },
        },
        output: {
          encoding: 'application/json',
          schema: {
            type: 'object',
            required: ['deliveries'],
            properties: {
              deliveries: {
                type: 'array',
                items: {
                  type: 'ref',
                  ref: 'lex:place.wisp.v2.webhook.listDeliveries#delivery',
                },
              },
            },
          },
        },
        errors: [
          {
            name: 'AuthenticationRequired',
          },
        ],
      },
      delivery: {
        type: 'object',
        required: [
          'rkey',
          'url',
          'eventKind',
          'eventDid',
          'eventCollection',
          'eventRkey',
          'status',
          'deliveredAt',
        ],
        properties: {
          rkey: {
            type: 'string',
            format: 'record-key',
            description: 'The place.wisp.v2.wh record that made the delivery.',
          },
          url: {
            type: 'string',
            description: 'Where the delivery was sent.',
          },
          eventKind: {
            type: 'string',
            description: 'create, update or delete.',
          },
          eventDid: {
            type: 'string',
            format: 'did',
          },
          eventCollection: {
            type: 'string',
            format: 'nsid',
          },
          eventRkey: {
            type: 'string',
          },
          cid: {
            type: 'string',
            description:
              'CID of the record the event carried; absent for deletes.',
          },
          status: {
            type: 'string',
            description:
              'The delivery outcome as the webhook service recorded it.',
          },
          deliveredAt: {
            type: 'string',
            format: 'datetime',
          },
        },
      },
    },
  },
  PlaceWispV2Wh: {
    lexicon: 1,
    id: 'place.wisp.v2.wh',
    defs: {
      main: {
        type: 'record',
        description:
          'Webhook configuration for AT Protocol record events. Fires an HTTP POST to a URL when a matching record event is observed on the firehose.',
        key: 'any',
        record: {
          type: 'object',
          required: ['scope', 'url', 'createdAt'],
          properties: {
            scope: {
              type: 'ref',
              ref: 'lex:place.wisp.v2.wh#atUri',
              description:
                'What to watch. An AT-URI scopes to a specific DID, collection, or record.',
            },
            url: {
              type: 'string',
              format: 'uri',
              maxLength: 2048,
              description: 'HTTPS endpoint to POST the webhook payload to.',
            },
            events: {
              type: 'array',
              items: {
                type: 'string',
                enum: ['create', 'update', 'delete'],
              },
              description:
                'Which record events to trigger on. Defaults to all events if omitted.',
              maxLength: 3,
            },
            secret: {
              type: 'string',
              minLength: 1,
              maxLength: 256,
              description:
                'Optional raw secret used to sign the webhook payload with HMAC-SHA256. Prefer secretId to avoid embedding plaintext values in PDS records.',
            },
            secretId: {
              type: 'string',
              format: 'record-key',
              maxLength: 64,
              description:
                '1–64 character server-managed signing secret ID. Use ASCII letters, digits, dots, underscores, and hyphens only.',
            },
            enabled: {
              type: 'boolean',
              description:
                'Whether the webhook is active. Defaults to true if omitted.',
            },
            createdAt: {
              type: 'string',
              format: 'datetime',
              description: 'Timestamp of when the webhook was created.',
            },
          },
        },
      },
      atUri: {
        type: 'object',
        description:
          'Watch by AT-URI. at://did watches all collections for a DID. at://did/collection watches all records of that collection for a DID. at://did/collection/record watches a specific record.',
        required: ['aturi'],
        properties: {
          aturi: {
            type: 'string',
          },
          backlinks: {
            type: 'boolean',
            description:
              'If true, also watch for records in any repo that reference this DID and collection.',
          },
          backlinksOnly: {
            type: 'boolean',
            description:
              "If true, fire only for records in other repos that reference this scope. Events from the scope DID's own repo never fire, including records that reference itself. Implies backlinks.",
          },
        },
      },
    },
  },
} as const satisfies Record<string, LexiconDoc>
export const schemas = Object.values(schemaDict) satisfies LexiconDoc[]
export const lexicons: Lexicons = new Lexicons(schemas)

export function validate<T extends { $type: string }>(
  v: unknown,
  id: string,
  hash: string,
  requiredType: true,
): ValidationResult<T>
export function validate<T extends { $type?: string }>(
  v: unknown,
  id: string,
  hash: string,
  requiredType?: false,
): ValidationResult<T>
export function validate(
  v: unknown,
  id: string,
  hash: string,
  requiredType?: boolean,
): ValidationResult {
  return (requiredType ? is$typed : maybe$typed)(v, id, hash)
    ? lexicons.validate(`${id}#${hash}`, v)
    : {
        success: false,
        error: new ValidationError(
          `Must be an object with "${hash === 'main' ? id : `${id}#${hash}`}" $type property`,
        ),
      }
}

export const ids = {
  PlaceWispV2AccountGetStatus: 'place.wisp.v2.account.getStatus',
  PlaceWispV2DomainAddSite: 'place.wisp.v2.domain.addSite',
  PlaceWispV2DomainClaimSubdomain: 'place.wisp.v2.domain.claimSubdomain',
  PlaceWispV2DomainClaim: 'place.wisp.v2.domain.claim',
  PlaceWispV2DomainDelete: 'place.wisp.v2.domain.delete',
  PlaceWispV2DomainGetList: 'place.wisp.v2.domain.getList',
  PlaceWispV2DomainGetStatus: 'place.wisp.v2.domain.getStatus',
  PlaceWispV2DomainRemoveSite: 'place.wisp.v2.domain.removeSite',
  PlaceWispV2DomainSetDefault: 'place.wisp.v2.domain.setDefault',
  PlaceWispV2DomainVerify: 'place.wisp.v2.domain.verify',
  PlaceWispV2Domains: 'place.wisp.v2.domains',
  PlaceWispFs: 'place.wisp.fs',
  PlaceWispV2PrivateSiteCreateShare: 'place.wisp.v2.privateSite.createShare',
  PlaceWispV2PrivateSiteCreate: 'place.wisp.v2.privateSite.create',
  PlaceWispV2PrivateSiteDelete: 'place.wisp.v2.privateSite.delete',
  PlaceWispV2PrivateSiteListShares: 'place.wisp.v2.privateSite.listShares',
  PlaceWispV2PrivateSiteList: 'place.wisp.v2.privateSite.list',
  PlaceWispV2PrivateSiteOpen: 'place.wisp.v2.privateSite.open',
  PlaceWispV2PrivateSiteRevokeShare: 'place.wisp.v2.privateSite.revokeShare',
  PlaceWispV2SecretCreate: 'place.wisp.v2.secret.create',
  PlaceWispV2SecretDelete: 'place.wisp.v2.secret.delete',
  PlaceWispV2SecretList: 'place.wisp.v2.secret.list',
  PlaceWispV2SecretRotate: 'place.wisp.v2.secret.rotate',
  PlaceWispSettings: 'place.wisp.settings',
  PlaceWispV2SiteAwaitRecord: 'place.wisp.v2.site.awaitRecord',
  PlaceWispV2SiteDelete: 'place.wisp.v2.site.delete',
  PlaceWispV2SiteGetDomains: 'place.wisp.v2.site.getDomains',
  PlaceWispV2SiteGetList: 'place.wisp.v2.site.getList',
  PlaceWispV2SiteSetAddress: 'place.wisp.v2.site.setAddress',
  PlaceWispV2SiteSync: 'place.wisp.v2.site.sync',
  PlaceWispSubfs: 'place.wisp.subfs',
  PlaceWispV2TransferAccept: 'place.wisp.v2.transfer.accept',
  PlaceWispV2TransferCancel: 'place.wisp.v2.transfer.cancel',
  PlaceWispV2TransferDefs: 'place.wisp.v2.transfer.defs',
  PlaceWispV2TransferList: 'place.wisp.v2.transfer.list',
  PlaceWispV2TransferOffer: 'place.wisp.v2.transfer.offer',
  PlaceWispV2WebhookListDeliveries: 'place.wisp.v2.webhook.listDeliveries',
  PlaceWispV2Wh: 'place.wisp.v2.wh',
} as const
