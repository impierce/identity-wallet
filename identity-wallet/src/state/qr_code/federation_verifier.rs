//! Verifiers identified by an OpenID Federation Entity Identifier: the `openid_federation:` Client Identifier Prefix
//! (OpenID4VP 1.0, Section 5.9.3; DIIP v5, Appendix B; ADR 0007).
//!
//! The Verifier's metadata is the `openid_credential_verifier` metadata of its Entity Configuration, which is fetched
//! at the Entity Identifier and verified with its own keys. Its Request Object has to be signed with a key of that
//! metadata's `jwks`, and the request's own `client_metadata` is ignored. Metadata policies of superiors are not
//! applied: a Verifier whose Trust Chains carry one, or constraints, is refused. The Trust Chains checked are the
//! ones shown as its ecosystems, and carry the Entity Configuration its metadata is read from.

use crate::{
    error::AppError,
    http_client::{plain_http_allowed, EntityResolutionHttpClient},
};
use jsonwebtoken::jwk::{Jwk, JwkSet};
use log::{info, warn};
use oid4vc_core::authorization_request::{AuthorizationRequest, ByReference, ByValue, Object};
use openid_federation::{
    extract_claims_unverified, EntityConfiguration, EntityId, FederationClient, SubordinateStatement, TrustChain,
};
use serde_json::{Map, Value};
use std::{str::FromStr as _, time::Duration};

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
    /// The Trust Chains resolved with the Entity Configuration, checked for restrictions: the ecosystems shown.
    pub trust_chains: Vec<TrustChain>,
    /// Whether discovery skipped a Trust Chain it could not resolve.
    pub trust_chains_lost: bool,
}

/// The Client Identifier of `request`, an authorization request as scanned, when it has the `openid_federation:`
/// prefix and a Request Object, by value or by reference. Read before the request is validated, to know whose keys
/// validate it. A request without a Request Object is refused without resolving anything (`validate_request`).
pub(crate) fn federation_client_id(request: &str) -> Option<String> {
    request_client_id(request).filter(|client_id| client_id.starts_with(PREFIX))
}

/// The `client_id` parameter of the authorization request `request`, by value or by reference, before anything of it
/// is verified.
pub(crate) fn request_client_id(request: &str) -> Option<String> {
    AuthorizationRequest::<ByValue>::from_str(request)
        .map(|request| request.body.client_id)
        .or_else(|_| AuthorizationRequest::<ByReference>::from_str(request).map(|request| request.body.client_id))
        .ok()
}

/// How long resolving a Verifier, its Entity Configuration and its Trust Chains, may take. The request is read and
/// the prompt prepared within the time limit of the action too.
const RESOLUTION_TIMEOUT: Duration = Duration::from_secs(5);

/// Resolves the Verifier `client_id` names (with the `openid_federation:` prefix): its Entity Configuration, fetched
/// at the Entity Identifier and verified with its own keys, the `openid_credential_verifier` metadata in it, and its
/// Trust Chains.
pub(crate) async fn resolve(client_id: &str) -> Result<FederationVerifier, AppError> {
    let entity_id = client_id
        .strip_prefix(PREFIX)
        .ok_or_else(|| untrusted("The Client Identifier has no `openid_federation:` prefix"))?;
    let url =
        url::Url::parse(entity_id).map_err(|_| untrusted("The Entity Identifier of the Verifier is not a URL"))?;
    // "Entity Identifiers [...] MUST use the https scheme and contain a host component [...]. They MUST NOT contain a
    // query or fragment component" (OpenID Federation 1.0, Section 1.2); a local test Verifier may use `http` where
    // plain `http` is allowed.
    let allowed_scheme = url.scheme() == "https" || (url.scheme() == "http" && plain_http_allowed());
    let has_userinfo = !url.username().is_empty() || url.password().is_some();
    if !allowed_scheme || url.host().is_none() || url.query().is_some() || url.fragment().is_some() || has_userinfo {
        return Err(untrusted(
            "The Entity Identifier of the Verifier is no https URL with a host, without query or fragment",
        ));
    }
    let host = url.host_str().unwrap_or_default().to_string();

    tokio::time::timeout(RESOLUTION_TIMEOUT, resolve_entity(entity_id, &host))
        .await
        .unwrap_or_else(|_| {
            Err(untrusted(&format!(
                "Resolving the Entity Configuration of {host} took longer than {RESOLUTION_TIMEOUT:?}"
            )))
        })
}

async fn resolve_entity(entity_id: &str, host: &str) -> Result<FederationVerifier, AppError> {
    // Refuses a redirect to another origin: the Entity Configuration, and the keys in it, are the ones served at the
    // Entity Identifier. Each document is fetched once, so the Entity Configuration read without a Trust Chain is
    // the one discovery read.
    let federation_client = FederationClient::with_http_client(EntityResolutionHttpClient::default());
    let entity =
        EntityId::parse(entity_id).map_err(|_| untrusted("The Entity Identifier of the Verifier is not a URL"))?;

    // One discovery: its Trust Chains are both checked for policies and shown as ecosystems, and they carry the Entity
    // Configuration whose metadata is used. Separate fetches could each be answered differently.
    let discovery = federation_client
        .discover_all_trust_chains_with_failures(&entity)
        .await
        .map_err(|error| {
            untrusted(&format!(
                "The Entity Configuration of {host} could not be verified: {error}"
            ))
        })?;
    for failure in &discovery.failures {
        let superior = failure.entity_id.as_url().host_str().unwrap_or_default();
        warn!("Skipped a Trust Chain of {host} at {superior}: it could not be resolved");
    }

    let configuration = match leaf_configuration(&discovery.chains, host)? {
        Some(configuration) => configuration,
        // Without a Trust Chain no superior vouches for the Verifier, so none restricts it, and no ecosystem is shown.
        // The Entity Configuration is the response discovery read, which the client keeps.
        None => {
            federation_client
                .resolve_entity_configuration(&entity)
                .await
                .map_err(|error| {
                    untrusted(&format!(
                        "The Entity Configuration of {host} could not be verified: {error}"
                    ))
                })?
                .1
        }
    };

    if discovery.chains.iter().any(restricts_verifier) {
        return Err(AppError::UnsupportedError(format!(
            "A superior of {host} restricts its metadata by a policy or constraints, which is not supported"
        )));
    }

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

    info!(
        "Resolved Verifier {host} from its Entity Configuration, with {} Trust Chains",
        discovery.chains.len()
    );
    Ok(FederationVerifier {
        entity_id: entity_id.to_string(),
        metadata,
        jwks,
        display_name,
        logo_uri,
        trust_chains: discovery.chains,
        trust_chains_lost: !discovery.failures.is_empty(),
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

/// The Verifier's Entity Configuration, as verified in its Trust Chains, which all start with the same one.
fn leaf_configuration(chains: &[TrustChain], host: &str) -> Result<Option<EntityConfiguration>, AppError> {
    let Some(first) = chains.first() else {
        return Ok(None);
    };
    if chains.iter().any(|chain| chain.chain.first() != first.chain.first()) {
        return Err(untrusted(&format!(
            "The Trust Chains of {host} start with different Entity Configurations"
        )));
    }
    first
        .leaf_entity_id_and_configuration()
        .map(|(_, configuration)| Some(configuration))
        .map_err(|error| {
            untrusted(&format!(
                "The Entity Configuration of {host} could not be read: {error}"
            ))
        })
}

/// Whether a superior in `chain` restricts what UniMe reads from the Verifier: a metadata policy or metadata for
/// `openid_credential_verifier` or `federation_entity`, or constraints. UniMe applies none of them (OpenID Federation
/// 1.0, Sections 6.1 and 6.2), so the metadata it would use might not be the final metadata.
fn restricts_verifier(chain: &TrustChain) -> bool {
    const RESTRICTED: [&str; 2] = [VERIFIER_ENTITY_TYPE, "federation_entity"];
    // The chain is the Verifier's Entity Configuration, the Subordinate Statements, and the Trust Anchor's Entity
    // Configuration.
    let mut subordinate_statements = chain.chain.iter().skip(1).take(chain.chain.len().saturating_sub(2));
    subordinate_statements.any(|jwt| {
        let Ok(statement) = extract_claims_unverified::<SubordinateStatement>(jwt) else {
            // The chain was verified, so this is not expected; refuse rather than skip what cannot be read.
            return true;
        };
        let policy = statement
            .metadata_policy
            .as_ref()
            .is_some_and(|policy| RESTRICTED.iter().any(|entity_type| policy.contains_key(*entity_type)));
        let metadata = statement.metadata.as_ref().is_some_and(|metadata| {
            metadata.federation_entity.is_some() || metadata.extensions.contains_key(VERIFIER_ENTITY_TYPE)
        });
        policy || metadata || statement.constraints.is_some()
    })
}
