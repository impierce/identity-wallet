//! Verifiers identified by an OpenID Federation Entity Identifier: the `openid_federation:` Client Identifier Prefix
//! (OpenID4VP 1.0, Section 5.9.3; DIIP v5, Appendix B; ADR 0007).
//!
//! The Verifier's metadata is the `openid_credential_verifier` metadata of its Entity Configuration, which is fetched
//! at the Entity Identifier and verified with its own keys. Its Request Object has to be signed with a key of that
//! metadata's `jwks`, and the request's own `client_metadata` is ignored. Metadata policies of superiors are not
//! applied: a Verifier whose Trust Chain carries one for its metadata is refused, so no policy is skipped.

use crate::{
    error::AppError,
    http_client::{plain_http_allowed, PublicDestinationHttpClient},
};
use jsonwebtoken::jwk::{Jwk, JwkSet};
use log::{info, warn};
use oid4vc_core::authorization_request::{AuthorizationRequest, ByReference, ByValue, Object};
use openid_federation::{
    extract_claims_unverified, EntityConfiguration, EntityId, FederationClient, SubordinateStatement, TrustChain,
};
use serde_json::{Map, Value};
use std::str::FromStr as _;

/// The Client Identifier Prefix of a Verifier identified by its Entity Identifier.
pub(crate) const PREFIX: &str = "openid_federation:";

/// The Entity Type Identifier of a Verifier's metadata (DIIP v5, Appendix B; OpenID4VP 1.0, Section 11.1).
const VERIFIER_ENTITY_TYPE: &str = "openid_credential_verifier";

/// A Verifier resolved from its Entity Configuration.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FederationVerifier {
    /// The Entity Identifier, as in the Client Identifier.
    pub entity_id: String,
    /// The `openid_credential_verifier` metadata: the Verifier's client metadata.
    pub metadata: Map<String, Value>,
    /// The keys of `metadata` its Request Object has to be signed with.
    pub jwks: JwkSet,
    /// "The Wallet MUST use the value of the display_name property in the federation_entity Entity Type Identifier
    /// when showing information about the Verifier" (DIIP v5, Appendix B).
    pub display_name: Option<String>,
    pub logo_uri: Option<String>,
}

/// The Client Identifier of `request`, an authorization request as scanned, when it has the `openid_federation:`
/// prefix. Read before the request is validated, to know whose keys validate it.
pub(crate) fn federation_client_id(request: &str) -> Option<String> {
    let client_id = AuthorizationRequest::<ByValue>::from_str(request)
        .map(|request| request.body.client_id)
        .or_else(|_| AuthorizationRequest::<ByReference>::from_str(request).map(|request| request.body.client_id))
        .or_else(|_| {
            request
                .parse::<AuthorizationRequest<Object>>()
                .map(|request| request.body.client_id)
        })
        .ok()?;
    client_id.starts_with(PREFIX).then_some(client_id)
}

/// Resolves the Verifier `client_id` names (with the `openid_federation:` prefix): its Entity Configuration, fetched
/// at the Entity Identifier and verified with its own keys, and the `openid_credential_verifier` metadata in it.
pub(crate) async fn resolve(client_id: &str) -> Result<FederationVerifier, AppError> {
    let entity_id = client_id
        .strip_prefix(PREFIX)
        .ok_or_else(|| untrusted("The Client Identifier has no `openid_federation:` prefix"))?;
    let url =
        url::Url::parse(entity_id).map_err(|_| untrusted("The Entity Identifier of the Verifier is not a URL"))?;
    // "Entity Identifiers [...] MUST use the https scheme" (OpenID Federation 1.0, Section 1.2); a local test Verifier
    // may use `http` where plain `http` is allowed.
    let allowed_scheme = url.scheme() == "https" || (url.scheme() == "http" && plain_http_allowed());
    if !allowed_scheme || url.host().is_none() || url.fragment().is_some() {
        return Err(untrusted(
            "The Entity Identifier of the Verifier is no https URL with a host",
        ));
    }
    let host = url.host_str().unwrap_or_default().to_string();

    let federation_client = FederationClient::with_http_client(PublicDestinationHttpClient);
    let entity =
        EntityId::parse(entity_id).map_err(|_| untrusted("The Entity Identifier of the Verifier is not a URL"))?;
    let (_, configuration) = federation_client
        .resolve_entity_configuration(&entity)
        .await
        .map_err(|error| {
            untrusted(&format!(
                "The Entity Configuration of {host} could not be verified: {error}"
            ))
        })?;

    let metadata = verifier_metadata(&configuration).ok_or_else(|| {
        untrusted(&format!(
            "The Entity Configuration of {host} has no `{VERIFIER_ENTITY_TYPE}` metadata"
        ))
    })?;
    let jwks = signing_keys(&metadata).ok_or_else(|| {
        AppError::UnsupportedError(format!(
            "The `{VERIFIER_ENTITY_TYPE}` metadata of {host} has no `jwks`; `jwks_uri` and `signed_jwks_uri` are not supported"
        ))
    })?;

    ensure_no_policies(&federation_client, &entity, &host).await?;

    let federation_entity = configuration
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.federation_entity.as_ref());
    let display_name = federation_entity
        .and_then(|federation_entity| federation_entity.display_name.clone())
        .filter(|name| !name.trim().is_empty());
    let logo_uri = federation_entity
        .and_then(|federation_entity| federation_entity.logo_uri.as_ref())
        .map(ToString::to_string);

    info!("Resolved Verifier {host} from its Entity Configuration");
    Ok(FederationVerifier {
        entity_id: entity_id.to_string(),
        metadata,
        jwks,
        display_name,
        logo_uri,
    })
}

/// Puts the Verifier's metadata in the place of the request's `client_metadata`: "The final Verifier metadata is
/// obtained from the Trust Chain [...]. The client_metadata parameter, if present in the Authorization Request, MUST
/// be ignored when this Client Identifier Prefix is used" (OpenID4VP 1.0, Section 5.9.3).
pub(crate) fn with_verifier_metadata(request: &mut AuthorizationRequest<Object>, verifier: &FederationVerifier) {
    if let Some(extension) = request.body.extension.as_object_mut() {
        extension.remove("client_metadata_uri");
        extension.insert("client_metadata".to_string(), Value::Object(verifier.metadata.clone()));
    }
}

fn untrusted(message: &str) -> AppError {
    AppError::UntrustedError(message.to_string())
}

fn verifier_metadata(configuration: &EntityConfiguration) -> Option<Map<String, Value>> {
    configuration
        .metadata
        .as_ref()?
        .extensions
        .get(VERIFIER_ENTITY_TYPE)?
        .as_object()
        .cloned()
}

/// The keys of `metadata`'s `jwks`. A key UniMe cannot read (a key type it does not know) is left out, as it could
/// not have verified a signature with it anyway.
fn signing_keys(metadata: &Map<String, Value>) -> Option<JwkSet> {
    let keys = metadata.get("jwks")?.get("keys")?.as_array()?;
    let keys = keys
        .iter()
        .filter_map(|key| serde_json::from_value::<Jwk>(key.clone()).ok())
        .collect();
    Some(JwkSet { keys })
}

/// Refuses a Verifier whose Trust Chains carry a metadata policy, or metadata, for `openid_credential_verifier` from a
/// superior: UniMe does not apply them (OpenID Federation 1.0, Section 6.1), so the metadata it would use is not the
/// final metadata. Chains that cannot be resolved are not trusted, and so not looked at.
async fn ensure_no_policies(
    federation_client: &FederationClient,
    entity: &EntityId,
    host: &str,
) -> Result<(), AppError> {
    let chains = match federation_client.discover_all_trust_chains_with_failures(entity).await {
        Ok(discovery) => discovery.chains,
        Err(error) => {
            warn!("No Trust Chains of {host} resolved: {error}");
            return Ok(());
        }
    };
    if chains.iter().any(restricts_verifier_metadata) {
        return Err(AppError::UnsupportedError(format!(
            "A superior of {host} sets a metadata policy for its Verifier metadata, which is not supported"
        )));
    }
    Ok(())
}

fn restricts_verifier_metadata(chain: &TrustChain) -> bool {
    let mut subordinate_statements = chain.chain.iter().skip(1).take(chain.chain.len().saturating_sub(2));
    subordinate_statements.any(|jwt| {
        let Ok(statement) = extract_claims_unverified::<SubordinateStatement>(jwt) else {
            // The chain was verified, so this is not expected; refuse rather than skip what cannot be read.
            return true;
        };
        let policy = statement
            .metadata_policy
            .as_ref()
            .is_some_and(|policy| policy.contains_key(VERIFIER_ENTITY_TYPE));
        let metadata = statement
            .metadata
            .as_ref()
            .is_some_and(|metadata| metadata.extensions.contains_key(VERIFIER_ENTITY_TYPE));
        policy || metadata
    })
}
