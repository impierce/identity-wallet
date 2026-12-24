# ADR 0004: Connections Verified with DIDs and X.509 Certificates

## Status

Proposed. Supersedes [ADR 0001](0001-did-based-client-identification.md). Amends
[ADR 0005](0005-unverified-oid4vci-issuers.md), [ADR 0006](0006-issuers-sharing-a-did.md) and
[ADR 0007](0007-verifiers-identified-by-entity-identifier.md) where noted.

## Context

ADR 0001 identifies every connection by a DID and rejects a party whose identifier cannot be parsed as one. An
OID4VCI credential issuer has to publish a DID document at `/.well-known/did.json`, so that the wallet can show a
verified issuer before the user accepts the connection.

A growing part of the ecosystem verifies parties with X.509 certificates instead:

- The OpenID4VC High Assurance Interoperability Profile (HAIP) 1.0, which the EUDI wallet ecosystem builds on, signs
  SD-JWT VCs, Status List Tokens, signed issuer metadata and OpenID4VP requests with an `x5c` certificate chain. The
  chain is validated against trust anchors from the ecosystem's trust lists.
- SD-JWT VC §3.5 (inline X.509 certificates) makes the subject of the leaf certificate the issuer.
- OID4VCI 1.0 §11.2.3 lets an issuer sign its metadata (`signed_metadata`), and OpenID4VP 1.0 §5.9.3 identifies a
  verifier as `x509_san_dns:<DNS name>` or `x509_hash:<certificate hash>`.

identity-kit validates `x5c` chains (`resolver::X509Resolver`, impierce/identity-kit#172). It binds an issuer claim
only as an `https` URL whose host is a DNS name of the leaf certificate, and refuses a DID `iss` under a certificate
chain: a CA can only be trusted for the DNS names its name constraints cover. A party verified with a certificate
therefore has no DID that UniMe could store, and ADR 0001's connection model cannot represent it.

A party can also show several pieces of evidence: a DID document at its domain, signed metadata under a certificate,
domain linkage, credentials signed by a DID. Making one of them "the identity" of a connection forces the wallet to pick
one, and loses the connection when the party moves from one to another. The user thinks of the party, not of its
identifiers.

## Decision

### A connection is a party, found by a key and verified by proofs

A **connection** is the party the user interacts with. It has:

- a **key**, what the connection is found by: the Entity Identifier of a party verified with its Entity
  Configuration, the DNS name of the party when a proof binds it to one, otherwise its DID;
- **proofs**: each an identity of the party, and how the wallet verified it.

An **identity** is a DID, the DNS name a certificate chain certifies, written `x509_san_dns:<DNS name>`, or an OpenID
Federation Entity Identifier, written `openid_federation:<Entity Identifier>` (the client identifier syntax of OpenID4VP
1.0 §5.9.3). For a certificate, the DNS name and not the certificate is the identity:
certificates are renewed and re-keyed while the name stays, and the name is what a trust anchor's name constraints
cover.

| Method                    | Identity                 | Verified by                                                                                                                                           | Key                      |
| ------------------------- | ------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------ |
| `well_known_did_document` | DID                      | its DID document, served at `/.well-known/did.json` of the party's DNS name                                                                           | DNS name                 |
| `signed_metadata`         | DNS name                 | `signed_metadata` under an `x5c` chain that validates against a trust anchor                                                                          | DNS name                 |
| `signed_request`          | DID or DNS name          | a SIOPv2 or OpenID4VP request signed with a key of the DID, or an OpenID4VP request signed under an `x5c` chain that validates against a trust anchor | DID or DNS name          |
| `entity_configuration`    | Entity Identifier        | an OpenID4VP request signed with a key of its Entity Configuration (ADR 0007)                                                                         | Entity Identifier        |
| `credential_certificate`  | DNS name                 | the issuer's credentials, signed under an `x5c` chain that validates against a trust anchor                                                           | DNS name                 |
| `credential_signature`    | DID                      | nothing: the DID that signs the credentials of an issuer not verified otherwise                                                                       | DNS name                 |
| `migrated`                | DID or Entity Identifier | a version of UniMe that did not record how (`AppState` version 1)                                                                                     | DID or Entity Identifier |

A proof joins a connection only when it binds its identity to the connection's key, or is found under the key. The
wallet never links two identities because they merely occur together. A `credential_signature` verifies nobody: it
records which DID an unverified issuer signs with, so that its later credentials are held to it (ADR 0005).

A connection is found by its key, or else by an identity it shares with the party, so that a connection stored under
its DID is found by a party now keyed by its DNS name. Each interaction replaces the connection's key and proofs with the
ones just verified; the connection keeps its id.

Among the connections found, the issuer's Entity Identifier picks one (amends ADR 0006): the tenants of a multi-tenant
agent share a DNS name and may sign with one DID, and each is a connection of its own. An issuer takes the connection
with its Entity Identifier, else one without (stored before it was recorded, or created for a verifier). A party without
one, a verifier identified by a DID, takes the most recently used connection found; when that is an issuer's, it stays
the issuer's: its key, proofs, name, URL, Entity Identifier and ecosystems are kept, and only the interaction time
changes.

### Trust anchors

X.509 identities are verified only against trust anchors the wallet holds, in `AppState::trust_anchors` (CA
certificates, PEM). UniMe ships none yet, so until anchors are added the wallet behaves as under ADR 0001 and ADR 0005:
an issuer verified with neither a DID document nor a certificate is accepted as unverified. Where the
anchors of a release come from is open: an ecosystem's trusted list (for the EUDI wallet ecosystem, the trusted lists
of ETSI TS 119 612), a list Impierce curates, or anchors the user adds. Revocation (CRL, OCSP) is not checked;
identity-kit leaves it out of `X509Resolver`, and keeping the anchors current is the mitigation.

The trust anchors of the public Web PKI are not trust anchors for identities: a TLS certificate only certifies control
of a domain, which fetching the issuer's metadata over HTTPS already shows, and its CAs are not chosen by the wallet.

### OID4VCI credential issuers

The issuer is verified, where it can be, before the user accepts the connection, as ADR 0001 requires; ADR 0005 covers
the one that cannot be:

1. A DID document at `/.well-known/did.json`, found as ADR 0001 describes, gives a `well_known_did_document` proof.
   This comes first, so the proof of an existing connection does not change.
2. Otherwise, the credential issuer metadata's `signed_metadata` gives a `signed_metadata` proof when its `x5c` chain
   validates against a trust anchor, its signature verifies with the leaf's key, its `sub` is the
   `credential_issuer` URL, and the leaf certificate has that URL's host as a DNS name.
   When the signed metadata verifies, its values take precedence over the unsigned metadata, as OID4VCI 1.0
   §11.2.3 requires: UniMe uses its endpoints and credential configurations, whatever proof it ends up with.
   Signed metadata that verifies but gives no valid metadata is an error, not replaced by the unsigned values: the
   issuer is refused when its offer is scanned, before the user is asked to accept anything. An
   issuer with a `signed_metadata` proof gets no presentation in an Interactive Authorization unless the metadata
   loaded for the offer is signed, since its authorization server is taken from that metadata.
3. Otherwise an issuer that publishes no DID document is accepted as unverified. Once its credentials arrive:
   - when UniMe has trust anchors and they are signed under an `x5c` chain (SD-JWT VC §3.5, HAIP 1.0), every one of
     them must validate against a trust anchor, verify with the leaf's key, have its disclosures match its digests, and
     have a leaf with the `credential_issuer` URL's host as a DNS name (no wildcard). Its `iss`, when present, must be
     the `credential_issuer` URL; without `iss` the `credential_issuer` URL must be an origin (no path, port or query),
     so a credential of one tenant or port of a host cannot vouch for another. The issuer then gets a
     `credential_certificate` proof of that DNS name. When one credential fails, nothing is stored, unless its `kid`
     names a DID key: then it is verified with the DID as below. The chain is validated at the wallet's clock; the
     credential's own `exp`, `nbf` and `iat` are judged as for a DID-signed credential of its format: an SD-JWT is
     stored whatever they say and shown as expired or not yet valid, a `jwt_vc_json` credential is refused once its
     `exp` has passed by more than 60 seconds. Signed metadata is refused when its times miss the wallet's clock by more
     than 60 seconds. Most HAIP issuers publish no `signed_metadata` (the
     Findynet demo's Authbound and Paradym issuers, 17 Dec 2026), so this is how they are verified;
   - otherwise, also without trust anchors, it is bound to the DID that signs its credential with a
     `credential_signature` proof ([ADR 0005](0005-unverified-oid4vci-issuers.md)). A credential with an `x5c` chain
     and no DID key then fails, as before.

   One whose DID document is unavailable is rejected.

The issuer's connection is keyed by its DNS name in each case.

The connection's proof decides how its credentials are checked. Every credential of an issuer verified with
`signed_metadata`, whatever its format, must be signed under an `x5c` chain that validates against a trust anchor and
whose leaf has the identity's DNS name. The credentials of an issuer verified with its DID document, or of an
unverified one, are verified with the DID that signs them, as ADR 0005 describes.

An unverified issuer is held to the DIDs of the connection found under its DNS name: a credential signed with another
DID is refused (amends ADR 0005). The party at that name signs with another key than the one the user connected to
before.

### Verifiers

A verifier identified as `x509_san_dns:<DNS name>` is verified by a `signed_request` proof of that DNS name, and
keyed by it. Its OpenID4VP request must be a Request Object signed with the key of its `x5c` leaf, the chain must
validate against a trust anchor, and the leaf must have the DNS name (no wildcard), which openid4vc checks
(`ProviderManager::validate_request_with_x509`, impierce/openid4vc#243). The host of its `response_uri` or
`redirect_uri` must be the DNS name (OpenID4VP 1.0 §5.9.3), and UniMe requires `https` for it. Without trust anchors,
the request is refused before it is fetched. A key the Request Object names (`kid`, `jwk`) is not looked at, and a
request signed with a DID under an X.509 prefix is refused (impierce/openid4vc#255). A SIOPv2 request with an X.509
prefix is refused, as the prefixes are OpenID4VP's.

A verifier identified as `x509_hash:` names a certificate, not a party UniMe can show and find a connection by: its
request is refused before it is fetched. Any other client identifier that is not a DID is rejected as before.

A verifier identified as `openid_federation:` (ADR 0007) is verified by an `entity_configuration` proof of its Entity
Identifier, and keyed by it (amends ADR 0007, which identified it by `ClientMetadata.identified_by_entity_id` and stored
its connection without a DID). An Entity Identifier under a path, as for a tenant of a shared host, does not stand for
the DNS name, so it is not keyed by the DNS name.

### Domain linkage and linked verifiable presentations

Both stay DID-only, and are kept on the connection beside its proofs. A DNS name certified by a certificate is already
bound to its domain.

### Showing a connection

The name and logo of a party come from its own metadata, unless signed metadata vouches for them, so they are claims.
The UI keeps what a party claims apart from what the wallet verified:

- The title is the party's name. Without one, it is the connection's DNS name, or else its DID shortened.
- Without a logo, the avatar is a monogram of the title.
- The connection's key is always shown next to the name, also when the name is the party's own claim.
- The verification shown applies to the key, never to the name.
- The connection's details list its proofs.

## Consequences

- Issuers that follow HAIP can be accepted without publishing a DID document, and their identity is still verified
  before the user accepts the connection when they sign their metadata. One that does not is verified by the
  certificate of its credentials, after the user accepted: the prompt shows it as not verified, as under ADR 0005.
- An issuer keeps its connection when it moves from a DID document to a certificate for the same DNS name, or the other
  way around.
- The wallet decides which certificate authorities may vouch for an identity. Shipping and updating trust anchors
  becomes part of a release, and an anchor that is compromised or too broad vouches for identities it should not.
- `AppState` version 2 replaces a connection's `did` with `key` and `proofs`, and the pending connection's
  `ClientMetadata.client_id` and `identified_by_entity_id` with `proofs`. A version 1 DID becomes a `migrated` proof,
  keyed by the DID until the connection is verified again. A version 1 connection without a DID, a verifier identified
  by its Entity Identifier, gets a `migrated` proof of its `entity_id` and is keyed by it. Older versions of UniMe cannot
  read a state written by version 2.
- An unverified issuer that signs with a new DID under the same DNS name is refused, where ADR 0005 gave it a
  connection of its own. A version 1 state with two such connections keeps both; the second is refused at its next
  issuance.
- An X.509 verifier's connection is keyed by its DNS name, as an issuer at that name is: a party that verifies and
  issues under one DNS name is one connection. Its proofs are merged by role (`ProofMethod::is_verifiers`): a new
  verification replaces the proofs of its own role and keeps those of the other, and a `migrated` proof gives way to
  any verification. An unverified issuer at that name is held only to the DIDs of issuer proofs; without one, its DID
  is bound.
- UniMe depends on identity-kit 0.5.1, the first release with `x5c` support (impierce/identity-kit#172).
- Follow-ups: collect every proof an issuer offers rather than the first, and accept its credentials under any of them;
  record the trust anchor that vouched for a `signed_metadata` proof; show in the prompt when a known connection's
  proofs changed; derive a verification level (ecosystem, domain, not verified) for the UI; verify Status List Tokens
  signed under `x5c`.
