# ADR 0007: Verifiers Identified by Their OpenID Federation Entity Identifier

## Status

Accepted. Amends [ADR 0001](0001-did-based-client-identification.md) and
[ADR 0006](0006-issuers-sharing-a-did.md): a Verifier with the `openid_federation:` Client Identifier Prefix is
identified by its Entity Identifier, and its connection has no DID.

## Context

ADR 0001 identifies every connection by a DID, and refuses a Client Identifier that is not one. DIIP v5, Appendix B
requires the Verifier to "use the `openid_federation:` prefix" (OpenID4VP 1.0, Section 5.9.3): its Client Identifier is
an OpenID Federation Entity Identifier, an `https` URL, and no DID.

OpenID4VP 1.0, Section 5.9.3: "Processing rules given in [OpenID.Federation] MUST be followed. [...] The final Verifier
metadata is obtained from the Trust Chain after applying the policies, according to [OpenID.Federation]. The
`client_metadata` parameter, if present in the Authorization Request, MUST be ignored when this Client Identifier
Prefix is used."

OpenID Federation 1.0, Section 12.1.1.1.2: the OP "MUST verify that the client was actually the one sending the
Authentication Request by verifying the signature of the Request Object using the key material the client published in
its metadata".

UniMe resolves Trust Chains to any Trust Anchor and shows them as ecosystems; it pins no Trust Anchor. The
`openid-federation` crate resolves and verifies Trust Chains, but does not apply metadata policies (Section 6.1).

## Decision

1. **Identity.** A Verifier whose Client Identifier has the `openid_federation:` prefix is identified by its Entity
   Identifier. It has to be an `https` URL with a host and no query, fragment or userinfo (plain `http` where a debug
   build allows it). Its Entity Configuration is fetched at the Entity Identifier with `/.well-known/openid-federation`
   appended, and verified with its own keys. The `https` fetch binds it to the host, as `did:web` is bound to its host:
   a redirect to another origin is refused. Its Trust Chains are discovered once, within 5 seconds, and every document
   is fetched once: the Entity Configuration they start with is the one whose metadata is used, they are checked for
   policies, and they are the ecosystems shown. Without a Trust Chain, the Entity Configuration discovery fetched is
   used, and no ecosystem is shown.
2. **Metadata.** The Verifier's metadata is the `openid_credential_verifier` metadata of its Entity Configuration. It
   replaces the request's `client_metadata`, which is ignored; `client_metadata_uri` is dropped. A Verifier without that
   metadata, or without a `jwks` in it (`jwks_uri` and `signed_jwks_uri` are not supported), is refused.
3. **Policies.** Metadata policies and constraints are not applied. A Verifier is refused when a Subordinate Statement
   in one of its Trust Chains carries a `metadata_policy` or `metadata` for `openid_credential_verifier` or
   `federation_entity`, or `constraints`. The check covers the Trust Chains that resolve: one that does not resolve is
   not trusted, neither looked at nor shown, and a restriction in it is not seen. A Verifier none of whose Trust Chains
   resolves is accepted on its Entity Configuration alone, like a Verifier without superiors.
4. **Request Object.** The request must carry a Request Object, signed with a key of the metadata's `jwks`
   (`siopv2::Provider::validate_request_with_keys`). Its `kid` is not resolved as a DID URL. A request without a
   Request Object, signed with another key, or naming another client is refused. A request without a Request Object is
   refused before anything is resolved: `validate_request`, which has no keys of an Entity Configuration, refuses an
   `openid_federation:` Client Identifier.
5. **Display.** The name shown is the `display_name` of the `federation_entity` metadata (DIIP v5, Appendix B), else the
   Entity Identifier; the logo is its `logo_uri`. The domain is validated when the Entity Identifier is an origin, with
   no path, and the response goes to that origin; otherwise it is unknown. An Entity Identifier under a path, as for a
   tenant of a shared host, does not stand for the domain. The prompt shows no "identity not verified" warning for such
   a Verifier (`ClientMetadata.identified_by_entity_id`).
6. **Connection.** The connection has no DID (`Connection.did` is optional) and is keyed by its Entity Identifier
   alone (`ClientMetadata::identified_by_entity_id`). A new one's id is the hash of its name, URL, no DID and its Entity
   Identifier. Ecosystems are resolved at the Entity Identifier, as for issuers.
7. Only OpenID4VP requests are accepted with the `openid_federation:` prefix; SIOPv2 requests with it are refused.

## Consequences

Verifiers following DIIP v5, Appendix B can request presentations from UniMe.

The persisted state needs no migration: `did` is read as before, and only connections without a DID leave it out. The
`Connection` binding's `did` becomes optional; the connection details show the Entity Identifier where there is no DID.

A Verifier whose resolved Trust Chains restrict its metadata is refused until policies are applied; a restriction in a
Trust Chain that does not resolve goes unseen, and no ecosystem is shown for that chain. Trust is not limited
to Trust Anchors UniMe knows: like a `did:web`, a Verifier is identified by the host it publishes its Entity
Configuration at, and its ecosystems tell the user who vouches for it.
