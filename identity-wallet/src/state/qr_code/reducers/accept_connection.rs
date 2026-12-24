use crate::identity::{Identity, Proof, ProofMethod};
use crate::{
    error::AppError::{self, *},
    http_client::{fetch_public_destination, is_refused_destination, plain_http_allowed, PublicDestinationHttpClient},
    logging::url_host,
    state::{
        actions::{listen, Action},
        connections::EcosystemsCheck,
        core_utils::{
            helpers::{download_logo, normalize_connection_url},
            ActiveFlow, CoreUtils, DateUtils, Oid4vciStage, PendingConnectionData,
        },
        did::validate_linked_verifiable_presentations::{
            validate_linked_verifiable_presentations, LinkedVerifiableCredentialData,
        },
        qr_code::{
            actions::qrcode_scanned::QrCodeScanned,
            federation_verifier::{self, FederationVerifier},
            oid4vp_refusal,
        },
        user_prompt::{ClientMetadata, ConnectionData, CurrentUserPrompt, EcosystemProfile, Member},
        AppState,
    },
    well_known::{get_credential_issuer_metadata_for_prompt, get_did_document_id},
};
use identity_kit::did::Did;
use log::{info, warn};
use oid4vc_core::{
    authorization_request::{AuthorizationRequest, Object},
    client_metadata::ClientMetadataResource,
};
use oid4vci::credential_issuer::credential_issuer_metadata::CredentialIssuerMetadata;
use oid4vci::credential_offer::CredentialOffer;
use oid4vci::credential_offer::CredentialOfferParameters;
use oid4vp::oid4vp::OID4VP;
use openid_federation::{
    extract_claims_unverified, EntityConfiguration, EntityId, FederationClient, FederationEntityMetadata, TrustChain,
};
use siopv2::siopv2::SIOPv2;
use std::time::Duration;

/// The kind of request encoded in a scanned QR-code.
///
/// SIOPv2 and OID4VP requests are classified through `AuthorizationRequest::from_generic`, while
/// OID4VCI credential offers use their own URL scheme and are parsed directly from the raw string.
#[derive(Debug, Clone)]
enum ParsedQrCode {
    Siopv2(Box<AuthorizationRequest<Object<SIOPv2>>>),
    /// With the Verifier, when its Client Identifier has the `openid_federation:` prefix.
    Oid4vp(
        Box<AuthorizationRequest<Object<OID4VP>>>,
        Option<Box<FederationVerifier>>,
    ),
    Oid4vci(Box<CredentialOfferParameters>),
    /// An OpenID4VP request of a Verifier with the `x509_san_dns:` prefix, verified under an `x5c` chain that validates
    /// against a trust anchor, with the identity the certificate proves (ADR 0004).
    Oid4vpX509(Box<AuthorizationRequest<Object<OID4VP>>>, Identity),
}

/// The domain validation message of an OID4VCI issuer that publishes no DID document (ADR 0005).
pub(crate) const UNVERIFIED_ISSUER_MESSAGE: &str =
    "The issuer publishes no DID document, so its identity is not verified. It is bound to the DID that signs its credential.";

/// Sets the `AcceptConnection` prompt; the following `ConnectionAccepted` action routes to the next reducer depending on the `ActiveFlow` set here.
/// 1. Read and parse the QR-code to a URL.
/// 2. Retrieve the connection data to display on the "Accept connection" screen.
/// 3. Init the `ActiveFlow` enum with the rest of the retrieved data.
pub async fn accept_connection(state: AppState, action: Action) -> Result<AppState, AppError> {
    if let Some(qr_code_scanned) = listen::<QrCodeScanned>(action).map(|payload| payload.form_urlencoded) {
        let parsed_qr_code = parse_qr_code(&state, qr_code_scanned).await?;
        info!("QR code parsed");
        crate::log_payload!("Parsed QR code: {parsed_qr_code:?}");

        // A Verifier identified by its Entity Identifier was resolved with its Trust Chains, and checked against them:
        // its ecosystems are theirs, not those of another discovery (ADR 0007).
        let verifier_trust_chains = match &parsed_qr_code {
            ParsedQrCode::Oid4vp(_, Some(verifier)) => Some((
                verifier.entity_id.clone(),
                verifier.trust_chains.clone(),
                verifier.trust_chains_lost,
            )),
            _ => None,
        };

        let (client_metadata, active_flow) =
            get_client_metadata_init_active_flow(parsed_qr_code.clone(), &state.x509_trust_anchors()).await?;
        info!(
            "Retrieved client metadata of {} with {} proof(s)",
            crate::logging::url_host(&client_metadata.connection_url),
            client_metadata.proofs.len()
        );
        crate::log_payload!("Client metadata: {client_metadata:?}");
        crate::log_payload!("Initializing active flow: {active_flow:?}");

        // `None` for an OID4VCI issuer that is verified with neither a DID document nor a certificate: its identity
        // stays unverified until the credential it issues is verified (ADR 0005).
        let identity = client_metadata.verified_identity().cloned();
        // TODO: currently we only match against the key and proofs, but if any display info changes with what we stored we plan to notify the user of the diffs.
        let connection_data = state.connections.find(&client_metadata).map(|connection| {
            let interactions = state
                .history
                .iter()
                .filter(|event| event.connection_id == connection.id)
                .cloned()
                .collect();
            ConnectionData {
                first_interacted_at: connection.first_interacted.clone(),
                last_interacted_at: connection.last_interacted.clone(),
                interactions,
            }
        });

        let url = url::Url::parse(&client_metadata.connection_url).map_err(|_| {
            Error(format!(
                "`connection_url` could not be parsed to URL: `{:?}`",
                client_metadata.connection_url.clone()
            ))
        })?;
        let entity_id = federation_entity_id(client_metadata.entity_id.as_deref(), &url);

        // Discovery does not depend on the checks of the connection's identity, so it runs alongside them.
        let discovery = tokio::spawn(async move {
            match verifier_trust_chains {
                Some((verifier, chains, chains_lost)) => {
                    let federation_client = FederationClient::with_http_client(PublicDestinationHttpClient);
                    tokio::time::timeout(
                        PROMPT_ECOSYSTEMS_TIMEOUT,
                        ecosystems_of_chains(&federation_client, &verifier, chains, chains_lost),
                    )
                    .await
                    .unwrap_or_else(|_| {
                        Err(EcosystemsUnavailable(format!(
                            "Resolving the ecosystems of {verifier} took longer than {PROMPT_ECOSYSTEMS_TIMEOUT:?}"
                        )))
                    })
                }
                None => discover_ecosystems_within(&entity_id, PROMPT_ECOSYSTEMS_TIMEOUT).await,
            }
        });

        let state_guard = state.core_utils.managers.lock().await;
        let subject = state_guard
            .identity_manager
            .as_ref()
            .ok_or(AppError::MissingManagerError("identity"))?
            .subject
            .clone();

        let domain_validation = match &identity {
            // A Verifier identified by its Entity Identifier was authenticated with the keys published at it.
            Some(Identity::EntityId(entity_id)) => Box::new(entity_id_validation(&url, Some(entity_id))),
            // Domain linkage and linked VPs are checked on the DID, so there is nothing to check without one.
            None => {
                use crate::state::did::validate_domain_linkage::{ValidationResult, ValidationStatus};

                info!(
                    "No identity for {}: it is not verified",
                    url_host(&client_metadata.connection_url)
                );
                Box::new(ValidationResult {
                    status: ValidationStatus::Unknown,
                    url: url.clone(),
                    name: None,
                    logo_uri: None,
                    issuance_date: None,
                    message: Some(UNVERIFIED_ISSUER_MESSAGE.to_string()),
                })
            }
            #[cfg(not(feature = "test_utils"))]
            Some(identity) => {
                use crate::state::did::validate_domain_linkage::validate_connection_domain;

                info!(
                    "Checking the domain of identity {identity} and URL: {}",
                    client_metadata.connection_url
                );
                match identity {
                    Identity::Did(did) => {
                        let resolver = subject.resolver().await;
                        Box::new(validate_connection_domain(resolver.as_ref(), url.clone(), &did).await)
                    }
                    // The certificate chain certifies the DNS name; the connection's URL is on it or not.
                    Identity::X509 { dns_name } => Box::new(
                        crate::state::did::validate_domain_linkage::certificate_domain_validation(&url, &dns_name),
                    ),
                    Identity::EntityId(_) => unreachable!("an Entity Identifier is validated above"),
                }
            }
            #[cfg(feature = "test_utils")]
            Some(_) => {
                // Skip validation during tests

                use crate::state::did::validate_domain_linkage::{ValidationResult, ValidationStatus};
                Box::new(ValidationResult {
                    status: ValidationStatus::default(),
                    url: url.clone(),
                    name: None,
                    logo_uri: None,
                    issuance_date: None,
                    message: None,
                })
            }
        };

        info!("Domain validation result: {domain_validation:?}");

        // Linked verifiable presentations are published in a DID document, so only a DID identity has them.
        let linked_verifiable_presentations = match identity.as_ref().and_then(Identity::as_did) {
            Some(did) => validate_linked_verifiable_presentations(&subject, did)
                .await
                .into_iter()
                .flatten()
                .collect::<Vec<LinkedVerifiableCredentialData>>(),
            None => Vec::new(),
        };
        let linked_verifiable_presentations =
            (!linked_verifiable_presentations.is_empty()).then_some(linked_verifiable_presentations);

        info!("Linked verifiable presentations: {linked_verifiable_presentations:?}");

        drop(state_guard);

        let ecosystems = discovery
            .await
            .unwrap_or_else(|e| Err(EcosystemsUnavailable(format!("Resolving the ecosystems failed: {e}"))));
        let (ecosystems, ecosystems_check) = EcosystemsCheck::outcome(ecosystems);

        // The pending connection data remains pending until the active flow is completed successfully.
        // Then, it is persisted to the state connections.
        let pending_connection_data = PendingConnectionData {
            client_metadata: client_metadata.clone(),
            domain_validation: Some((domain_validation.status.clone(), DateUtils::new_date_string())),
            linked_verifiable_presentations: linked_verifiable_presentations.clone(),
            ecosystems: ecosystems.clone(),
            ecosystems_check: Some(ecosystems_check),
        };

        let current_user_prompt = Some(CurrentUserPrompt::AcceptConnection {
            client_metadata,
            connection_data,
            domain_validation,
            linked_verifiable_presentations,
            ecosystems,
        });

        crate::log_payload!("Setting current user prompt to: {current_user_prompt:?}");

        Ok(AppState {
            current_user_prompt,
            core_utils: CoreUtils {
                active_flow: Some(active_flow),
                pending_connection_data: Some(pending_connection_data),
                flow_started_at: Some(std::time::Instant::now()),
                ..state.core_utils
            },
            ..state
        })
    } else {
        Ok(state)
    }
}

// Helpers

// OID4VCI credential offers are handled by a dedicated reducer, so they're
// parsed directly here rather than through `provider_manager.validate_request`.
async fn parse_qr_code(state: &AppState, qr_code_scanned: String) -> Result<ParsedQrCode, AppError> {
    // A Verifier identified by its Entity Identifier signs with the keys of its Entity Configuration (ADR 0007).
    let federation_verifier = match federation_verifier::federation_client_id(&qr_code_scanned) {
        Some(client_id) => Some(Box::new(federation_verifier::resolve(&client_id).await?)),
        None => None,
    };

    let state_guard = state.core_utils.managers.lock().await;
    let wallet = &state_guard
        .identity_manager
        .as_ref()
        .ok_or(MissingManagerError("identity"))?
        .wallet;

    if let Ok(credential_offer) = qr_code_scanned.parse::<CredentialOffer>() {
        let credential_offer: CredentialOfferParameters = match credential_offer {
            CredentialOffer::CredentialOffer(credential_offer) => *credential_offer,
            CredentialOffer::CredentialOfferUri(credential_offer_uri) => wallet
                .get_credential_offer(credential_offer_uri)
                .await
                .map_err(GetCredentialOfferError)?,
        };

        return Ok(ParsedQrCode::Oid4vci(Box::new(credential_offer)));
    }

    let provider_manager = &state_guard
        .identity_manager
        .as_ref()
        .ok_or(MissingManagerError("identity"))?
        .provider_manager;

    // UniMe knows a verifier by its DID, its Entity Identifier or the DNS name of its certificate, and a request made
    // under any of them has to be signed
    // (OpenID4VP 1.0, Section 5.9.3). The client's name, its Response Endpoint and what it asks for are all taken from
    // the request: one that is signed by nobody can have been written by anyone, in any verifier's name.
    if is_unsigned_authorization_request(&qr_code_scanned) {
        return Err(UntrustedError("The authorization request is not signed".to_string()));
    }

    // A Verifier identified by a certificate signs under an `x5c` chain that validates against a trust anchor (OpenID4VP
    // 1.0, Section 5.9.3, ADR 0004).
    let x509_identity = match federation_verifier::request_client_id(&qr_code_scanned)
        .filter(|client_id| siopv2::x509::has_x509_prefix(client_id))
    {
        Some(_) => Some(x509_verifier_identity(state, provider_manager, &qr_code_scanned).await?),
        None => None,
    };

    let generic_authorization_request = match (&federation_verifier, &x509_identity) {
        // A Client Identifier has one prefix: `openid_federation:` and an X.509 one exclude each other.
        (Some(_), Some(_)) => {
            return Err(UntrustedError(
                "The request names both an Entity Identifier and a certificate".to_string(),
            ))
        }
        (None, Some((authorization_request, _))) => authorization_request.clone(),
        (Some(verifier), None) => {
            let jwks = verifier.jwks.clone();
            let mut authorization_request = provider_manager
                .validate_request_with_keys(qr_code_scanned.clone(), move |_| async move { Ok(jwks) })
                .await
                .map_err(|_| {
                    let host = url::Url::parse(&verifier.entity_id)
                        .ok()
                        .and_then(|entity_id| entity_id.host_str().map(str::to_string))
                        .unwrap_or_default();
                    warn!("Refused the request of Verifier {host}: not signed by it, or not valid");
                    UntrustedError(format!(
                        "The request of {host} is not signed with a key of its Entity Configuration, or is not valid"
                    ))
                })?;
            federation_verifier::with_verifier_metadata(&mut authorization_request, verifier);
            authorization_request
        }
        (None, None) => provider_manager
            .validate_request(qr_code_scanned.clone())
            .await
            .map_err(|_| InvalidQRCodeError)?,
    };

    // A request UniMe can read and trust, but must not answer with credentials: the Verifier gets an Authorization
    // Error Response, the user an error.
    if let Some(refusal) = oid4vp_refusal::refusal_of(&generic_authorization_request) {
        drop(state_guard);
        info!("Refusing the authorization request: {}", refusal.error);
        if let Some(response_uri) = oid4vp_refusal::error_response_uri(&generic_authorization_request) {
            let state = generic_authorization_request.body.state.as_deref();
            oid4vp_refusal::send_error_response(&response_uri, state, &refusal).await;
        }
        return Err(UnsupportedError(refusal.description));
    }

    // The X.509 prefixes are defined by OpenID4VP 1.0 (Section 5.9.3): a SIOPv2 request with one is not supported.
    if let Some((_, identity)) = x509_identity {
        return AuthorizationRequest::<Object<OID4VP>>::from_generic(&generic_authorization_request)
            .map(|oid4vp_authorization_request| {
                ParsedQrCode::Oid4vpX509(Box::new(oid4vp_authorization_request), identity)
            })
            .map_err(|_| {
                UnsupportedError(
                    "Only OpenID4VP requests are supported with an X.509 Client Identifier Prefix".to_string(),
                )
            });
    }

    // The prefix is defined by OpenID4VP 1.0 (Section 5.9.3): a SIOPv2 request with it is not supported.
    if federation_verifier.is_some() {
        return AuthorizationRequest::<Object<OID4VP>>::from_generic(&generic_authorization_request)
            .map(|oid4vp_authorization_request| {
                ParsedQrCode::Oid4vp(Box::new(oid4vp_authorization_request), federation_verifier)
            })
            .map_err(|_| {
                UnsupportedError(
                    "Only OpenID4VP requests are supported with the openid_federation Client Identifier Prefix"
                        .to_string(),
                )
            });
    }

    if let Result::Ok(siopv2_authorization_request) =
        AuthorizationRequest::<Object<SIOPv2>>::from_generic(&generic_authorization_request)
    {
        Ok(ParsedQrCode::Siopv2(Box::new(siopv2_authorization_request)))
    } else if let Result::Ok(oid4vp_authorization_request) =
        AuthorizationRequest::<Object<OID4VP>>::from_generic(&generic_authorization_request)
    {
        Ok(ParsedQrCode::Oid4vp(
            Box::new(oid4vp_authorization_request),
            federation_verifier,
        ))
    } else {
        Err(InvalidAuthorizationRequest)
    }
}

/// Verifies the request `qr_code_scanned` of a Verifier whose Client Identifier has an X.509 prefix under the `x5c`
/// chain of its Request Object, against the wallet's trust anchors, and returns it with the identity the certificate
/// proves: the DNS name of `x509_san_dns:`. A request under `x509_hash:` names a certificate, not a party UniMe can show
/// and find a connection by, and is refused.
async fn x509_verifier_identity(
    state: &AppState,
    provider_manager: &oid4vc_manager::ProviderManager,
    qr_code_scanned: &str,
) -> Result<(AuthorizationRequest<Object>, Identity), AppError> {
    // Refused before anything is fetched: UniMe has no identity to show for a certificate hash.
    if federation_verifier::request_client_id(qr_code_scanned)
        .is_some_and(|client_id| client_id.starts_with(siopv2::x509::HASH_PREFIX))
    {
        return Err(UnsupportedError(
            "A Verifier identified by the hash of its certificate (`x509_hash:`) is not supported".to_string(),
        ));
    }
    let trust_anchors = state.x509_trust_anchors();
    if trust_anchors.is_empty() {
        return Err(UntrustedError(
            "The Verifier is identified by a certificate, but UniMe trusts no certificate authority".to_string(),
        ));
    }
    let resolver = crate::x509::resolver(&trust_anchors).map_err(|err| UntrustedError(format!("{err:#}")))?;
    let (authorization_request, client) = provider_manager
        .validate_request_with_x509(qr_code_scanned.to_string(), &siopv2::X509Trust::new(resolver))
        .await
        .map_err(|err| {
            // A failed download says nothing about the trust in the Verifier.
            if is_fetch_error(&err) {
                warn!("Could not fetch the request of a Verifier identified by a certificate");
                return AppError::DownloadAborted("the request of the Verifier could not be fetched");
            }
            warn!("Refused the request of a Verifier identified by a certificate: {err:#}");
            UntrustedError(format!(
                "The request is not signed under a certificate UniMe trusts, or is not valid: {err}"
            ))
        })?;
    // The library binds the host of the Response URI to the certificate, not its scheme: the presentation must not be
    // sent in the clear.
    let response_uri = authorization_request.body.uri.uri();
    if !(response_uri.scheme() == "https" || (response_uri.scheme() == "http" && plain_http_allowed())) {
        return Err(UntrustedError(
            "The Verifier's response URI is not an https URL".to_string(),
        ));
    }
    match client.identifier {
        siopv2::X509ClientIdentifier::SanDns(dns_name) => {
            info!("Verified the request of Verifier {dns_name} with its certificate");
            Ok((authorization_request, Identity::X509 { dns_name }))
        }
        _ => Err(UnsupportedError(
            "A Verifier identified by the hash of its certificate (`x509_hash:`) is not supported".to_string(),
        )),
    }
}

/// Whether `error` comes from downloading the request, and not from verifying it.
///
/// Told by the message openid4vc puts on every failed download, as the typed error is not always there: it keeps only
/// the messages of a `reqwest` error with a URL among its causes, and has no type for an unsuccessful response. The types
/// cover a download that breaks off in the body, which gets no such message.
fn is_fetch_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<reqwest::Error>()
            || cause.is::<reqwest_middleware::Error>()
            || cause.is::<reqwest_retry::RetryError>()
            || cause.to_string().starts_with("Could not fetch the Request Object")
    })
}

/// Whether `request` carries its parameters in the open, and not in a signed Request Object (`request` or
/// `request_uri`). This is what `Provider::validate_request` tries first, and such a request is taken as it is.
fn is_unsigned_authorization_request(request: &str) -> bool {
    request.parse::<AuthorizationRequest<Object>>().is_ok()
}

/// This function retrieves the client metadata and initializes the active flow based on the parsed QR code.
/// For SIOPv2 the next reducer will be `handle_siopv2_authorization_request`.
/// For OID4VP the next reducer will be `read_oid4vp_authorization_request`.
/// For OID4VCI the next reducer will be `read_credential_offer`.
async fn get_client_metadata_init_active_flow(
    parsed_qr_code: ParsedQrCode,
    trust_anchors: &[String],
) -> Result<(ClientMetadata, ActiveFlow), AppError> {
    match parsed_qr_code {
        ParsedQrCode::Siopv2(siopv2_authorization_request) => {
            let client_metadata = get_siopv2_client_metadata(&siopv2_authorization_request).await?;
            let active_flow = ActiveFlow::Siopv2 {
                authorization_request: siopv2_authorization_request,
            };
            Ok((client_metadata, active_flow))
        }
        ParsedQrCode::Oid4vp(oid4vp_authorization_request, federation_verifier) => {
            let client_metadata = match federation_verifier {
                Some(verifier) => federation_client_metadata(&oid4vp_authorization_request, &verifier).await,
                None => get_oid4vp_client_metadata(&oid4vp_authorization_request).await?,
            };
            let active_flow = ActiveFlow::Oid4vp {
                authorization_request: oid4vp_authorization_request,
                is_interactive: false,
            };
            Ok((client_metadata, active_flow))
        }
        ParsedQrCode::Oid4vpX509(oid4vp_authorization_request, identity) => {
            let client_metadata = oid4vp_client_metadata(&oid4vp_authorization_request, identity).await?;
            let active_flow = ActiveFlow::Oid4vp {
                authorization_request: oid4vp_authorization_request,
                is_interactive: false,
            };
            Ok((client_metadata, active_flow))
        }
        ParsedQrCode::Oid4vci(credential_offer) => {
            let client_metadata = get_oid4vci_client_metadata(&credential_offer, trust_anchors).await?;
            let active_flow = ActiveFlow::Oid4vciOffer {
                stage: Oid4vciStage::OfferReceived,
                logo_uri: client_metadata.logo_uri.clone(),
                credential_offer,
            };
            Ok((client_metadata, active_flow))
        }
    }
}

async fn get_siopv2_client_metadata(
    siopv2_authorization_request: &AuthorizationRequest<Object<SIOPv2>>,
) -> Result<ClientMetadata, AppError> {
    let redirect_uri = siopv2_authorization_request.body.uri.uri().clone();
    let connection_url = normalize_connection_url(&redirect_uri);

    // A SIOPv2 Verifier is identified by its DID (ADR 0004).
    let identity = Identity::Did(client_did(&siopv2_authorization_request.body.client_id)?.to_string());

    Ok(match &siopv2_authorization_request.body.extension.client_metadata {
        ClientMetadataResource::ClientMetadata {
            client_name, logo_uri, ..
        } => {
            let client_name = client_name.as_ref().cloned().unwrap_or_else(|| connection_url.clone());
            let mut logo_uri = logo_uri.as_ref().map(ToString::to_string);

            if let Some(logo_uri_str) = &logo_uri {
                if download_logo(logo_uri_str).await.is_none() {
                    logo_uri = None;
                }
            } else {
                warn!("No logo URI found");
            }

            ClientMetadata {
                client_name,
                logo_uri,
                connection_url: connection_url.clone(),
                proofs: vec![Proof::new(identity.clone(), ProofMethod::SignedRequest)],
                redirect_uri: Some(redirect_uri.to_string()),
                entity_id: None,
            }
        }
        ClientMetadataResource::ClientMetadataUri(_) => {
            return Err(UnsupportedError("Client metadata URI not supported".to_string()));
        }
    })
}

/// The client metadata of a Verifier identified by its DID, which signed its request.
pub(crate) async fn get_oid4vp_client_metadata(
    oid4vp_authorization_request: &AuthorizationRequest<Object<OID4VP>>,
) -> Result<ClientMetadata, AppError> {
    let identity = Identity::Did(client_did(&oid4vp_authorization_request.body.client_id)?.to_string());
    oid4vp_client_metadata(oid4vp_authorization_request, identity).await
}

/// The client metadata of a Verifier with `identity`, by which its request is signed: a DID, or the DNS name of a
/// certificate.
async fn oid4vp_client_metadata(
    oid4vp_authorization_request: &AuthorizationRequest<Object<OID4VP>>,
    identity: Identity,
) -> Result<ClientMetadata, AppError> {
    let redirect_uri = oid4vp_authorization_request.body.uri.uri().clone();
    let connection_url = normalize_connection_url(&redirect_uri);

    Ok(match &oid4vp_authorization_request.body.extension.client_metadata {
        ClientMetadataResource::ClientMetadata {
            client_name, logo_uri, ..
        } => {
            let client_name = client_name.as_ref().cloned().unwrap_or_else(|| connection_url.clone());
            let mut logo_uri = logo_uri.as_ref().map(ToString::to_string);

            if let Some(logo_uri_str) = &logo_uri {
                if download_logo(logo_uri_str).await.is_none() {
                    logo_uri = None;
                }
            } else {
                warn!("No logo URI found");
            }

            ClientMetadata {
                client_name,
                logo_uri,
                connection_url: connection_url.clone(),
                proofs: vec![Proof::new(identity, ProofMethod::SignedRequest)],
                redirect_uri: Some(redirect_uri.to_string()),
                entity_id: None,
            }
        }
        ClientMetadataResource::ClientMetadataUri(_) => {
            return Err(UnsupportedError("Client metadata URI not supported".to_string()));
        }
    })
}

/// The client metadata of a Verifier identified by its Entity Identifier: named and pictured by its
/// `federation_entity` metadata (DIIP v5, Appendix B), and verified by its Entity Configuration, with no DID.
async fn federation_client_metadata(
    oid4vp_authorization_request: &AuthorizationRequest<Object<OID4VP>>,
    verifier: &FederationVerifier,
) -> ClientMetadata {
    let redirect_uri = oid4vp_authorization_request.body.uri.uri().clone();
    let connection_url = normalize_connection_url(&redirect_uri);
    // Without a `display_name`, the Entity Identifier names the Verifier: it is what was authenticated.
    let client_name = verifier
        .display_name
        .clone()
        .unwrap_or_else(|| verifier.entity_id.clone());
    let logo_uri = match &verifier.logo_uri {
        Some(logo_uri) if download_logo(logo_uri).await.is_some() => Some(logo_uri.clone()),
        _ => None,
    };

    ClientMetadata {
        client_name,
        logo_uri,
        connection_url,
        redirect_uri: Some(redirect_uri.to_string()),
        proofs: vec![Proof::new(
            Identity::EntityId(verifier.entity_id.clone()),
            ProofMethod::EntityConfiguration,
        )],
        entity_id: Some(verifier.entity_id.clone()),
    }
}

async fn get_oid4vci_client_metadata(
    credential_offer: &CredentialOfferParameters,
    trust_anchors: &[String],
) -> Result<ClientMetadata, AppError> {
    let credential_issuer = &credential_offer.credential_issuer;
    let credential_issuer_url = credential_issuer.url();
    let connection_url = normalize_connection_url(&credential_issuer_url);

    info!("Credential issuer: {}", url_host(&credential_issuer_url));

    let credential_issuer_metadata = get_credential_issuer_metadata_for_prompt(credential_issuer, trust_anchors)
        .await
        .map_err(AppError::GetCredentialIssuerMetadataError)?;

    let display = credential_issuer_metadata
        .as_ref()
        .and_then(|metadata| metadata.display.as_ref()?.first().cloned());

    let (issuer_name, logo_uri) = match display {
        Some(display) => {
            let issuer_name = display["name"]
                .as_str()
                .map(ToString::to_string)
                .unwrap_or_else(|| connection_url.clone());
            let mut logo_uri = display["logo"]["uri"].as_str().map(ToString::to_string);

            if let Some(logo_uri_str) = &logo_uri {
                if download_logo(logo_uri_str).await.is_none() {
                    logo_uri = None;
                }
            } else {
                warn!("No logo URI found");
            }

            (issuer_name, logo_uri)
        }
        None => (connection_url.clone(), None),
    };

    // Verified with a DID document or signed metadata before the user accepts (ADR 0001, ADR 0004), or `None`: accepted
    // as unverified, and bound to the DID that signs its credential (ADR 0005).
    let proof = credential_issuer_proof(
        &credential_issuer_url,
        credential_issuer_metadata.as_ref(),
        trust_anchors,
    )
    .await?;

    Ok(ClientMetadata {
        client_name: issuer_name,
        redirect_uri: Some(credential_issuer_url.to_string()),
        connection_url,
        logo_uri,
        proofs: proof.into_iter().collect(),
        // As received, not the normalized URL: a trailing slash is part of the identifier (OpenID4VCI 1.0, 12.2.4).
        entity_id: Some(credential_issuer.to_string()),
    })
}

/// The proof of the identity of the OID4VCI credential issuer at `credential_issuer_url`, verified before the user
/// accepts the connection (ADR 0004): the DID document it publishes at `/.well-known/did.json` (ADR 0001), or else its
/// `signed_metadata`, signed under an `x5c` certificate chain that validates against one of `trust_anchors`.
///
/// `None` when it publishes no DID document and no signed metadata verifies it: it is accepted as unverified (ADR 0005).
/// A DID document that may exist but is unavailable, such as behind a 503, refuses the issuer unless its signed metadata
/// verifies it, so that an outage does not leave it unverified.
async fn credential_issuer_proof(
    credential_issuer_url: &url::Url,
    metadata: Option<&CredentialIssuerMetadata>,
    trust_anchors: &[String],
) -> Result<Option<Proof>, AppError> {
    let did_document_error = match get_did_document_id(credential_issuer_url).await {
        Ok(Some(did)) => {
            return Identity::did(&did)
                .map(|identity| Some(Proof::new(identity, ProofMethod::WellKnownDidDocument)))
                .map_err(|e| AppError::UntrustedError(format!("Failed to parse client_id as DID: {e}")))
        }
        Ok(None) => None,
        Err(err) => Some(err),
    };

    let signed_metadata = metadata.and_then(|metadata| metadata.signed_metadata.as_deref());
    if let (Some(signed_metadata), false) = (signed_metadata, trust_anchors.is_empty()) {
        match crate::x509::credential_issuer_identity(signed_metadata, credential_issuer_url, trust_anchors).await {
            Ok(identity) => return Ok(Some(Proof::new(identity, ProofMethod::SignedMetadata))),
            Err(err) => warn!(
                "The signed metadata of {} does not verify its identity: {err:#}",
                url_host(credential_issuer_url)
            ),
        }
    }

    match did_document_error {
        None => {
            info!(
                "No DID document for {}, its identity is not verified",
                url_host(credential_issuer_url)
            );
            Ok(None)
        }
        Some(err) => {
            warn!(
                "Failed to get the DID document of {}: {err:#}",
                url_host(credential_issuer_url)
            );
            Err(match err.downcast::<reqwest::Error>() {
                Ok(reqwest_error) => AppError::DownloadFailed(reqwest_error),
                Err(_) => AppError::DidParseError,
            })
        }
    }
}

/// The domain validation of a Verifier identified by its Entity Identifier (ADR 0007): its request is signed with a
/// key of the Entity Configuration published at that identifier. The domain is validated when the identifier is an
/// origin, with no path, and the response goes to that origin. Behind a path, as for a tenant of a shared host, the
/// identifier vouches for that path only, not for the domain.
fn entity_id_validation(
    connection_url: &url::Url,
    entity_id: Option<&str>,
) -> crate::state::did::validate_domain_linkage::ValidationResult {
    use crate::state::did::validate_domain_linkage::{ValidationResult, ValidationStatus};

    let entity_id = entity_id.and_then(|entity_id| url::Url::parse(entity_id).ok());
    let (status, message) = match entity_id {
        Some(entity_id) => {
            let host = entity_id.host_str().unwrap_or_default().to_string();
            let is_origin = matches!(entity_id.path(), "" | "/");
            if is_origin && entity_id.origin() == connection_url.origin() {
                (
                    ValidationStatus::Success,
                    format!("Identified by its OpenID Federation Entity Identifier at {host}."),
                )
            } else if is_origin {
                (
                    ValidationStatus::Unknown,
                    format!(
                        "Identified by its OpenID Federation Entity Identifier at {host}, but the response goes to another domain."
                    ),
                )
            } else {
                (
                    ValidationStatus::Unknown,
                    format!(
                        "Identified by its OpenID Federation Entity Identifier under a path at {host}, which does not stand for the domain."
                    ),
                )
            }
        }
        None => (ValidationStatus::Unknown, "No Entity Identifier.".to_string()),
    };
    ValidationResult {
        status,
        url: connection_url.clone(),
        name: None,
        logo_uri: None,
        issuance_date: None,
        message: Some(message),
    }
}

/// Where an OpenID Federation Entity Configuration is looked up: at the Entity Identifier when one is known and is a
/// URL (an OID4VCI issuer's `credential_issuer`, path included), else at `fallback`, the connection's URL.
pub(crate) fn federation_entity_id(entity_id: Option<&str>, fallback: &url::Url) -> url::Url {
    entity_id
        .and_then(|entity_id| url::Url::parse(entity_id).ok())
        .unwrap_or_else(|| fallback.clone())
}

/// The DID a Verifier is identified by: its Client Identifier with the `decentralized_identifier:` prefix, or a bare
/// DID (SIOPv2, and Verifiers predating the prefix). The Request Object is verified with a key of that DID.
///
/// Any other prefix is refused, also when a DID follows it: `x509_san_dns:`, `x509_hash:`, `verifier_attestation:`
/// and `redirect_uri:` are authenticated by other means than a DID (OpenID4VP 1.0, Section 5.9.3); X.509 requests are
/// verified by `x509_verifier_identity` before this is reached. Taking the DID after such a prefix would let anyone
/// sign a request with a DID of their own and have it shown as the connection of the DID they name.
fn client_did(client_id: &str) -> Result<Did, AppError> {
    let did = client_id.strip_prefix("decentralized_identifier:").unwrap_or(client_id);
    if !did.starts_with("did:") {
        return Err(AppError::UntrustedError(
            "The Client Identifier is no DID: only the `decentralized_identifier:` prefix and a bare DID are supported"
                .to_string(),
        ));
    }
    Did::parse(did).map_err(|error| AppError::UntrustedError(format!("Failed to parse client_id as DID: {error}")))
}

/// The prompt waits on these requests, so a long tail of slow trust anchors cannot stall it.
const MAX_TRUST_ANCHORS: usize = 10;

/// The ecosystems of an entity could not be determined, as opposed to the entity belonging to none: its entity
/// configuration or every one of its superiors was unreachable or did not verify.
#[derive(Debug, Clone, PartialEq)]
pub struct EcosystemsUnavailable(pub String);

impl std::fmt::Display for EcosystemsUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// How long the connection prompt waits for the ecosystems. Discovery runs alongside the checks of the connection's
/// identity, within the time limit of the action, which reading the request has drawn on before.
const PROMPT_ECOSYSTEMS_TIMEOUT: Duration = Duration::from_secs(5);

/// Discovers the ecosystems of `entity_id` (see `discover_ecosystems`) for at most `limit`. A slow federation then leaves
/// them unavailable, rather than failing whatever waits for them.
pub(crate) async fn discover_ecosystems_within(
    entity_id: &url::Url,
    limit: Duration,
) -> Result<Vec<EcosystemProfile>, EcosystemsUnavailable> {
    tokio::time::timeout(limit, discover_ecosystems(entity_id))
        .await
        .unwrap_or_else(|_| {
            Err(EcosystemsUnavailable(format!(
                "Resolving the ecosystems of {entity_id} took longer than {limit:?}"
            )))
        })
}

/// Discovers every OpenID Federation trust chain reachable from `entity_id`, a connection's `connection_url`, and
/// resolves the ecosystem profile of each chain's trust anchor (see `resolve_ecosystem_profile`). Returns no ecosystems
/// for an entity outside any federation.
///
/// Anchors are deduplicated first: one ecosystem per trust anchor, not one per path to it.
async fn discover_ecosystems(entity_id: &url::Url) -> Result<Vec<EcosystemProfile>, EcosystemsUnavailable> {
    // Every entity configuration and federation endpoint on the way is named by a remote party, see
    // `PublicDestinationHttpClient`.
    let federation_client = FederationClient::with_http_client(PublicDestinationHttpClient);

    let discovery = match federation_client
        .discover_all_trust_chains_with_failures(&EntityId::from(entity_id.clone()))
        .await
    {
        Ok(discovery) => discovery,
        Err(e) if publishes_no_entity_configuration(entity_id).await => {
            info!("Entity ID {entity_id} is not part of any federation: {e}");
            return Ok(Vec::new());
        }
        Err(e) => {
            return Err(EcosystemsUnavailable(format!(
                "Failed to resolve the entity configuration of {entity_id}: {e}"
            )));
        }
    };

    for failure in &discovery.failures {
        warn!(
            "Skipped a trust chain of entity ID {entity_id} at {}: {}",
            failure.entity_id, failure.error
        );
    }

    ecosystems_of_chains(
        &federation_client,
        entity_id.as_str(),
        discovery.chains,
        !discovery.failures.is_empty(),
    )
    .await
}

/// The ecosystem profiles of the trust anchors of `chains`, the trust chains discovered for `entity_id`. `chains_lost`
/// tells whether discovery skipped a chain it could not resolve.
pub(crate) async fn ecosystems_of_chains(
    federation_client: &FederationClient,
    entity_id: &str,
    chains: Vec<TrustChain>,
    chains_lost: bool,
) -> Result<Vec<EcosystemProfile>, EcosystemsUnavailable> {
    // Without authority hints there is nothing to fail on, so failures without any chain mean every superior was lost.
    if chains.is_empty() && chains_lost {
        return Err(EcosystemsUnavailable(format!(
            "None of the trust chains of {entity_id} could be resolved"
        )));
    }

    // Discovery order is kept so the shortest chains' anchors come first.
    let mut trust_anchors: Vec<(EntityId, EntityConfiguration, TrustChain)> = Vec::new();
    for trust_chain in chains {
        let Ok((trust_anchor_id, trust_anchor_configuration)) = trust_chain.trust_anchor_entity_id_and_configuration()
        else {
            warn!(
                "Failed to get trust anchor entity ID from trust chain, which should not be possible: {trust_chain:?}"
            );
            continue;
        };

        if trust_anchors.iter().any(|(id, ..)| *id == trust_anchor_id) {
            continue;
        }

        if trust_anchors.len() == MAX_TRUST_ANCHORS {
            warn!("More than {MAX_TRUST_ANCHORS} trust anchors for entity ID {entity_id}, ignoring {trust_anchor_id}");
            continue;
        }

        trust_anchors.push((trust_anchor_id, trust_anchor_configuration, trust_chain));
    }

    let ecosystems: Vec<EcosystemProfile> =
        futures::future::join_all(trust_anchors.iter().map(|(id, configuration, trust_chain)| {
            // The trust anchor's own entity configuration ends the chain, which verified it.
            let trust_anchor_statement = trust_chain.chain.last().map(String::as_str);
            resolve_ecosystem_profile(federation_client, id, configuration, trust_anchor_statement)
        }))
        .await;

    info!("Fetched ecosystems for entity ID {entity_id}: {ecosystems:?}");

    Ok(ecosystems)
}

/// Whether `entity_id` answers for its entity configuration with a client error, or with something that is no
/// configuration at all, or is a destination the wallet refuses to request. Anything else is a failure to determine
/// the ecosystems, not an entity in no federation: an entity whose host cannot be resolved (as while offline) or that
/// does not answer, and one that does serve an entity configuration, which discovery then failed on (it timed out
/// before, or the configuration is invalid or expired).
async fn publishes_no_entity_configuration(entity_id: &url::Url) -> bool {
    // As `FederationClient` builds it: the path is appended to, not replaced.
    let mut well_known_url = entity_id.clone();
    well_known_url.set_query(None);
    well_known_url.set_fragment(None);
    well_known_url.set_path(&format!(
        "{}/.well-known/openid-federation",
        entity_id.path().trim_end_matches('/')
    ));

    match fetch_public_destination(well_known_url).await {
        Ok(response) if response.status().is_success() => !serves_entity_statement(response).await,
        Ok(response) => {
            let status = response.status();
            !(status.is_server_error()
                || status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || status == reqwest::StatusCode::REQUEST_TIMEOUT)
        }
        // A destination the wallet refuses to request stays refused, so it is not worth a warning either.
        Err(err) => is_refused_destination(&err),
    }
}

/// The media type of entity statements, see OpenID Federation 1.0 - Section 15.1.
const ENTITY_STATEMENT_MEDIA_TYPE: &str = "application/entity-statement+jwt";

/// Whether a successful response for an entity configuration carries one: it says so by its media type, or its body
/// is a JWT anyway. A single-page app, for example, answers with its HTML instead.
async fn serves_entity_statement(response: reqwest::Response) -> bool {
    let media_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|content_type| content_type.to_str().ok())
        .and_then(|content_type| content_type.split(';').next())
        .map(|media_type| media_type.trim().to_ascii_lowercase());
    if media_type.as_deref() == Some(ENTITY_STATEMENT_MEDIA_TYPE) {
        return true;
    }

    response
        .text()
        .await
        .is_ok_and(|body| extract_claims_unverified::<serde_json::Value>(body.trim()).is_ok())
}

/// Prefers the proprietary profile a trust anchor hosts at `/public/ecosystem-profile`. Trust anchors that do not host
/// one are described through the standardized OpenID Federation endpoints instead (see `federation_ecosystem_profile`).
async fn resolve_ecosystem_profile(
    federation_client: &FederationClient,
    trust_anchor_id: &EntityId,
    trust_anchor_configuration: &EntityConfiguration,
    trust_anchor_statement: Option<&str>,
) -> EcosystemProfile {
    let ecosystem_profile = match fetch_ecosystem_profile(trust_anchor_id.as_url()).await {
        Some(ecosystem_profile) => ecosystem_profile,
        None => {
            federation_ecosystem_profile(
                federation_client,
                trust_anchor_id,
                trust_anchor_configuration,
                trust_anchor_statement,
            )
            .await
        }
    };

    download_profile_logos(&ecosystem_profile).await;
    ecosystem_profile
}

/// The member list has no length limit, so logo downloads are throttled rather than fired off at
/// once. Avatars fall back to initials for whatever has not arrived.
const CONCURRENT_LOGO_DOWNLOADS: usize = 8;

async fn download_profile_logos(ecosystem_profile: &EcosystemProfile) {
    let logo_uris = ecosystem_profile
        .logo_uri
        .iter()
        .chain(ecosystem_profile.ecosystem_leader.logo_uri.iter())
        .chain(
            ecosystem_profile
                .members
                .iter()
                .filter_map(|member| member.logo_uri.as_ref()),
        );

    for chunk in logo_uris.collect::<Vec<_>>().chunks(CONCURRENT_LOGO_DOWNLOADS) {
        futures::future::join_all(chunk.iter().map(|logo_uri| download_logo(logo_uri.as_str()))).await;
    }
}

/// Fetches the ecosystem profile hosted by a trust anchor at its `/public/ecosystem-profile` endpoint.
async fn fetch_ecosystem_profile(trust_anchor_entity_id: &url::Url) -> Option<EcosystemProfile> {
    let ecosystem_profile_url = match trust_anchor_entity_id.join("/public/ecosystem-profile") {
        Ok(url) => url,
        Err(e) => {
            warn!("Failed to build ecosystem profile URL for trust anchor {trust_anchor_entity_id}: {e}");
            return None;
        }
    };

    let response = match fetch_public_destination(ecosystem_profile_url.clone()).await {
        Ok(response) => response,
        Err(e) => {
            warn!("Failed to fetch ecosystem profile from {ecosystem_profile_url}: {e}");
            return None;
        }
    };

    if !response.status().is_success() {
        warn!(
            "Trust anchor {trust_anchor_entity_id} responded with status {} for ecosystem profile",
            response.status()
        );
        return None;
    }

    match response.json::<EcosystemProfile>().await {
        Ok(ecosystem_profile) => Some(ecosystem_profile),
        Err(e) => {
            warn!("Failed to parse ecosystem profile from {ecosystem_profile_url}: {e}");
            None
        }
    }
}

/// The prompt waits on the members' entity configurations, so only the first ones are resolved;
/// `member_count` still reports the full list.
const MAX_FEDERATION_MEMBERS: usize = 20;

/// Describes an ecosystem through the standardized OpenID Federation endpoints only: the trust anchor's own
/// `federation_entity` metadata names the ecosystem and its leader (see `ecosystem_leader`), and the trust anchor's
/// federation list endpoint enumerates its members (its immediate subordinates).
///
/// Reference: OpenID Federation 1.0 - Section 5.1.1 Federation Entity, Section 5.2.2 Informational Metadata
/// Parameters, Section 8.3 Subordinate Listing
async fn federation_ecosystem_profile(
    federation_client: &FederationClient,
    trust_anchor_id: &EntityId,
    trust_anchor_configuration: &EntityConfiguration,
    trust_anchor_statement: Option<&str>,
) -> EcosystemProfile {
    let federation_entity = federation_entity_metadata(trust_anchor_configuration);
    // The trust anchor is the ecosystem: its name, logo and description are the ecosystem's.
    let ecosystem = federation_member(trust_anchor_id, federation_entity);
    let ecosystem_leader = ecosystem_leader(trust_anchor_id, federation_entity, trust_anchor_statement);

    let member_ids = match federation_entity.and_then(|metadata| metadata.federation_list_endpoint.as_ref()) {
        Some(list_endpoint) => federation_client
            .list_entities(list_endpoint)
            .await
            .inspect_err(|e| warn!("Failed to list the subordinates of trust anchor {trust_anchor_id}: {e}"))
            .unwrap_or_default(),
        None => Vec::new(),
    };

    let members = futures::future::join_all(
        member_ids
            .iter()
            .take(MAX_FEDERATION_MEMBERS)
            .map(|member_id| resolve_federation_member(federation_client, member_id)),
    )
    .await;

    EcosystemProfile {
        logo_uri: ecosystem.logo_uri,
        name: ecosystem.name,
        description: ecosystem.description,
        ecosystem_leader,
        member_count: member_ids.len(),
        members,
    }
}

/// UniTrust's parameter for the leader's logo on a trust anchor, whose `logo_uri` is the ecosystem's own.
const UNITRUST_ORGANIZATION_LOGO_URI: &str = "unitrust_organization_logo_uri";

/// Who leads the ecosystem a trust anchor stands for.
///
/// A trust anchor that carries a `display_name` names the ecosystem with it and its leader with `organization_name`,
/// as UniTrust does. The leader's logo is then UniTrust's `unitrust_organization_logo_uri`, never `logo_uri`, and its
/// identifier is `organization_uri`, never the trust anchor's own. Otherwise the trust anchor names only itself, so
/// it describes its leader as well.
fn ecosystem_leader(
    trust_anchor_id: &EntityId,
    federation_entity: Option<&FederationEntityMetadata>,
    trust_anchor_statement: Option<&str>,
) -> Member {
    let (Some(metadata), Some(organization_name)) = (
        federation_entity.filter(|metadata| non_empty(&metadata.display_name).is_some()),
        federation_entity.and_then(|metadata| non_empty(&metadata.organization_name)),
    ) else {
        return federation_member(trust_anchor_id, federation_entity);
    };

    // Not part of the typed metadata, so read from the trust anchor's entity configuration itself.
    let logo_uri = trust_anchor_statement
        .and_then(|statement| extract_claims_unverified::<serde_json::Value>(statement).ok())
        .and_then(|claims| {
            claims
                .pointer(&format!("/metadata/federation_entity/{UNITRUST_ORGANIZATION_LOGO_URI}"))
                .and_then(serde_json::Value::as_str)
                .and_then(|uri| url::Url::parse(uri).ok())
        })
        .map(|uri| uri.to_string());

    Member {
        logo_uri,
        name: organization_name,
        description: None,
        identifier: metadata.organization_uri.as_ref().map(url::Url::to_string),
    }
}

/// A member that cannot be resolved is still listed by its entity identifier: the trust anchor's
/// list endpoint is what makes it a member, its own configuration only describes it.
async fn resolve_federation_member(federation_client: &FederationClient, member_id: &EntityId) -> Member {
    match federation_client.resolve_entity_configuration(member_id).await {
        Ok((_, configuration)) => federation_member(member_id, federation_entity_metadata(&configuration)),
        Err(e) => {
            warn!("Failed to resolve the entity configuration of ecosystem member {member_id}: {e}");
            federation_member(member_id, None)
        }
    }
}

fn federation_entity_metadata(configuration: &EntityConfiguration) -> Option<&FederationEntityMetadata> {
    configuration
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.federation_entity.as_ref())
}

/// The parameters are optional, and an empty one names nothing.
fn non_empty(name: &Option<String>) -> Option<String> {
    name.clone().filter(|name| !name.trim().is_empty())
}

/// Names an entity by its display name, falling back to its organization and finally its host, since a
/// `federation_entity` may omit every informational parameter. The display name comes first because it names the
/// entity itself: a trust anchor's names the ecosystem, while its `organization_name` is the ecosystem's leader.
fn federation_member(entity_id: &EntityId, federation_entity: Option<&FederationEntityMetadata>) -> Member {
    let name = federation_entity
        .and_then(|metadata| non_empty(&metadata.display_name).or_else(|| non_empty(&metadata.organization_name)))
        .or(entity_id.as_url().host_str().map(str::to_string))
        .unwrap_or_else(|| entity_id.to_string());

    Member {
        logo_uri: federation_entity.and_then(|metadata| metadata.logo_uri.as_ref().map(url::Url::to_string)),
        name,
        description: federation_entity.and_then(|metadata| metadata.description.clone()),
        identifier: Some(entity_id.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::{hash, ASSETS_DIR, STRONGHOLD};
    use crate::state::core_utils::{IdentityManager, Managers};
    use crate::state::did::validate_domain_linkage::ValidationStatus;
    use crate::state::{SUPPORTED_DID_METHODS, SUPPORTED_SIGNING_ALGORITHMS};
    use crate::stronghold::StrongholdManager;
    use crate::subject::subject;

    use identity_kit::jose::JwsAlgorithm;
    use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
    use oid4vc_core::Subject as _;
    use oid4vc_manager::methods::key_method::KeySubject;
    use oid4vc_manager::{ProviderManager, RelyingPartyManager};
    use oid4vci::credential_issuer::credential_issuer_metadata::CredentialIssuerMetadata;
    use oid4vci::credential_offer::CredentialConfigurationIds;
    use oid4vci::Wallet;
    use openid_federation::{EntityConfiguration, FederationEntityMetadata, Jwk, JwkSet, SubordinateStatement};

    use serde_json::json;
    use std::sync::Arc;
    use tempfile::{NamedTempFile, TempDir};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ISSUER_NAME: &str = "University";
    const ISSUER_DID: &str = "did:web:example.com";
    const CLIENT_NAME: &str = "Example Relying Party";

    async fn test_state() -> AppState {
        let stronghold_path = NamedTempFile::new().unwrap().into_temp_path();
        *STRONGHOLD.lock().unwrap() = stronghold_path.as_os_str().into();

        let password = "sup3rSecr3t".to_string();
        let stronghold_manager = Arc::new(StrongholdManager::create(&password).unwrap());
        let subject = subject(stronghold_manager.clone()).await.unwrap();

        let provider_manager = ProviderManager::new(
            subject.clone(),
            Vec::from(SUPPORTED_DID_METHODS),
            Vec::from(SUPPORTED_SIGNING_ALGORITHMS),
        )
        .unwrap()
        // As the wallet's: a `request_uri` is fetched with it, and a test build may request local addresses.
        .with_http_client(crate::http_client::get_openid4vc_http_client());
        let wallet = Wallet::new(
            subject.clone(),
            Vec::from(SUPPORTED_DID_METHODS),
            Vec::from(SUPPORTED_SIGNING_ALGORITHMS),
        )
        .unwrap();

        AppState {
            core_utils: CoreUtils {
                managers: Arc::new(tauri::async_runtime::Mutex::new(Managers {
                    stronghold_manager: Some(stronghold_manager),
                    identity_manager: Some(IdentityManager {
                        subject,
                        provider_manager,
                        wallet,
                    }),
                })),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn credential_offer(credential_issuer: &str) -> CredentialOfferParameters {
        CredentialOfferParameters {
            credential_issuer: credential_issuer.parse().unwrap(),
            credential_configuration_ids: CredentialConfigurationIds::try_new(vec![
                "UniversityDegreeCredential".to_string()
            ])
            .unwrap(),
            grants: None,
        }
    }

    async fn mount_did_document(mock_server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/.well-known/did.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": ISSUER_DID })))
            .expect(1)
            .mount(mock_server)
            .await;
    }

    async fn mount_issuer_metadata(mock_server: &MockServer, display: Option<Vec<serde_json::Value>>) {
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-credential-issuer"))
            .respond_with(ResponseTemplate::new(200).set_body_json(CredentialIssuerMetadata {
                credential_issuer: mock_server.uri().parse().unwrap(),
                credential_endpoint: format!("{}/credential", mock_server.uri()).parse().unwrap(),
                display,
                ..Default::default()
            }))
            .expect(1)
            .mount(mock_server)
            .await;
    }

    async fn mount_logo(mock_server: &MockServer) -> String {
        Mock::given(method("GET"))
            .and(path("/logo/client.png"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(vec![0x89, 0x50, 0x4E, 0x47], "image/png"))
            .expect(1)
            .mount(mock_server)
            .await;
        format!("{}/logo/client.png", mock_server.uri())
    }

    /// A verifier with a `did:key` of its own, and that DID.
    async fn verifier() -> (Arc<KeySubject>, String) {
        let verifier = Arc::new(KeySubject::new().await.unwrap());
        let did = verifier.identifier("did:key", JwsAlgorithm::EdDSA).await.unwrap();
        (verifier, did)
    }

    /// `request` as a verifier under a DID sends it: in a Request Object signed with the key of its `client_id`.
    async fn signed(verifier: Arc<KeySubject>, client_id: &str, request: String) -> String {
        let request: AuthorizationRequest<Object> = request.parse().unwrap();
        let request_object = RelyingPartyManager::new(verifier, "did:key", vec![JwsAlgorithm::EdDSA])
            .unwrap()
            .encode(&request)
            .await
            .unwrap();
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", client_id)
            .append_pair("request", &request_object)
            .finish();
        format!("openid://?{query}")
    }

    fn siopv2_request(client_id: &str, client_metadata: serde_json::Value) -> String {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", client_id)
            .append_pair("client_metadata", &client_metadata.to_string())
            .append_pair("nonce", "nonce")
            .append_pair("redirect_uri", "https://example.com/")
            .append_pair("response_type", "id_token")
            .append_pair("scope", "openid")
            .finish();
        format!("openid://?{query}")
    }

    fn oid4vp_request(client_id: &str, client_metadata: serde_json::Value) -> String {
        let dcql_query = json!({
            "credentials": [{
                "id": "CredentialQuery",
                "format": "jwt_vc_json",
                "meta": { "type_values": [["VerifiableCredential"], ["PersonalInformation"]] },
                "claims": [{ "path": ["credentialSubject", "givenName"] }],
            }],
        });
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", client_id)
            .append_pair("client_metadata", &client_metadata.to_string())
            .append_pair("dcql_query", &dcql_query.to_string())
            .append_pair("nonce", "nonce")
            .append_pair("redirect_uri", "https://example.com/")
            .append_pair("response_mode", "direct_post")
            .append_pair("response_type", "vp_token")
            .finish();
        format!("openid://?{query}")
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn issuer_logo_is_downloaded_and_client_metadata_is_built_from_the_issuer_display() {
        *ASSETS_DIR.lock().unwrap() = TempDir::new().unwrap().keep();

        let mock_server = MockServer::start().await;
        let issuer_logo_uri = format!("{}/logo/issuer.png", mock_server.uri());

        mount_issuer_metadata(
            &mock_server,
            Some(vec![json!({
                "name": ISSUER_NAME,
                "logo": { "uri": issuer_logo_uri },
            })]),
        )
        .await;
        mount_did_document(&mock_server).await;

        Mock::given(method("GET"))
            .and(path("/logo/issuer.png"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(vec![0x89, 0x50, 0x4E, 0x47], "image/png"))
            .expect(1)
            .mount(&mock_server)
            .await;

        let client_metadata = get_oid4vci_client_metadata(&credential_offer(&mock_server.uri()), &[])
            .await
            .unwrap();

        assert_eq!(client_metadata.client_name, ISSUER_NAME);
        assert_eq!(client_metadata.logo_uri.as_deref(), Some(issuer_logo_uri.as_str()));
        assert_eq!(client_metadata.connection_url, mock_server.uri());
        assert_eq!(
            client_metadata.proofs,
            vec![Proof::new(
                Identity::did(ISSUER_DID).unwrap(),
                ProofMethod::WellKnownDidDocument
            )]
        );

        // Logos are downloaded into `assets/tmp` under the hash of their URI.
        let downloaded_logo = ASSETS_DIR
            .lock()
            .unwrap()
            .join("tmp")
            .join(format!("{}.png", hash(&issuer_logo_uri)));
        assert!(downloaded_logo.exists());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_credential_issuer_with_its_path_is_the_federation_entity_id() {
        *ASSETS_DIR.lock().unwrap() = TempDir::new().unwrap().keep();
        // A multi-tenant agent: the tenant is in the path, so the origin names no issuer.
        let mock_server = MockServer::start().await;
        let credential_issuer = format!("{}/tenants/a", mock_server.uri());

        let client_metadata = get_oid4vci_client_metadata(&credential_offer(&credential_issuer), &[])
            .await
            .unwrap();

        assert_eq!(client_metadata.connection_url, mock_server.uri());
        assert_eq!(client_metadata.entity_id.as_deref(), Some(credential_issuer.as_str()));
        assert_eq!(
            federation_entity_id(
                client_metadata.entity_id.as_deref(),
                &client_metadata.connection_url.parse().unwrap()
            )
            .as_str(),
            credential_issuer
        );
    }

    #[test]
    fn without_an_entity_id_the_federation_is_looked_up_at_the_connection_url() {
        let connection_url: url::Url = "https://verifier.example".parse().unwrap();

        assert_eq!(federation_entity_id(None, &connection_url), connection_url);
        assert_eq!(federation_entity_id(Some("not a url"), &connection_url), connection_url);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn scanning_an_unparsable_qr_code_is_rejected() {
        let state = test_state().await;

        let result = accept_connection(
            state,
            Arc::new(QrCodeScanned {
                form_urlencoded: "invalid payload".to_string(),
            }),
        )
        .await;

        let error = result.unwrap_err();
        assert!(matches!(error, InvalidQRCodeError), "{error:?}");
        assert!(!format!("{error} {error:?}").contains("invalid payload"), "{error:?}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_issuer_url_is_used_as_name_when_the_metadata_has_no_display() {
        *ASSETS_DIR.lock().unwrap() = TempDir::new().unwrap().keep();

        let mock_server = MockServer::start().await;
        mount_issuer_metadata(&mock_server, None).await;
        mount_did_document(&mock_server).await;

        let client_metadata = get_oid4vci_client_metadata(&credential_offer(&mock_server.uri()), &[])
            .await
            .unwrap();

        assert_eq!(client_metadata.client_name, mock_server.uri());
        assert_eq!(client_metadata.logo_uri, None);

        // The `assets/tmp` folder is only created by a download, so its absence proves none was attempted.
        assert!(!ASSETS_DIR.lock().unwrap().join("tmp").exists());
    }

    /// An issuer that publishes no DID document, such as one identified by `did:jwk`, is offered as unverified instead
    /// of refused: no DID, no domain linkage or linked VPs to check, and a domain validation that says why (ADR 0005).
    #[tokio::test]
    #[serial_test::serial]
    async fn an_offer_from_an_issuer_without_a_did_document_yields_an_unverified_prompt() {
        *ASSETS_DIR.lock().unwrap() = TempDir::new().unwrap().keep();
        let state = test_state().await;
        let mock_server = MockServer::start().await;
        mount_issuer_metadata(&mock_server, None).await;
        Mock::given(method("GET"))
            .and(path("/.well-known/did.json"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&mock_server)
            .await;

        let credential_offer = serde_json::to_string(&credential_offer(&mock_server.uri())).unwrap();
        let qr_code: String = url::form_urlencoded::Serializer::new("openid-credential-offer://?".to_string())
            .append_pair("credential_offer", &credential_offer)
            .finish();
        let state = accept_connection(
            state,
            Arc::new(QrCodeScanned {
                form_urlencoded: qr_code,
            }),
        )
        .await
        .unwrap();

        let Some(CurrentUserPrompt::AcceptConnection {
            client_metadata,
            connection_data,
            domain_validation,
            linked_verifiable_presentations,
            ..
        }) = state.current_user_prompt
        else {
            panic!(
                "expected an AcceptConnection prompt, got {:?}",
                state.current_user_prompt
            );
        };
        assert_eq!(client_metadata.proofs, vec![]);
        assert_eq!(client_metadata.client_name, mock_server.uri());
        assert!(connection_data.is_none());
        assert_eq!(domain_validation.status, ValidationStatus::Unknown);
        assert_eq!(domain_validation.message.as_deref(), Some(UNVERIFIED_ISSUER_MESSAGE));
        assert!(linked_verifiable_presentations.is_none());
        let pending = state.core_utils.pending_connection_data.unwrap();
        assert_eq!(pending.client_metadata.proofs, vec![]);
    }

    /// An issuer that publishes a DID document is still held to it: one whose `id` is no DID is refused.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_issuer_whose_did_document_has_no_did_is_still_refused() {
        let mock_server = MockServer::start().await;
        mount_issuer_metadata(&mock_server, None).await;
        Mock::given(method("GET"))
            .and(path("/.well-known/did.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "not a DID" })))
            .mount(&mock_server)
            .await;

        let result = get_oid4vci_client_metadata(&credential_offer(&mock_server.uri()), &[]).await;

        assert!(matches!(result, Err(UntrustedError(_))), "{result:?}");
    }

    /// A DID document that is unavailable is not taken for a missing one: the offer of an issuer whose `did.json`
    /// answers 503 is refused, rather than accepted as unverified (ADR 0005).
    #[tokio::test]
    #[serial_test::serial]
    async fn an_issuer_whose_did_document_is_unavailable_is_refused() {
        let mock_server = MockServer::start().await;
        mount_issuer_metadata(&mock_server, None).await;
        Mock::given(method("GET"))
            .and(path("/.well-known/did.json"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&mock_server)
            .await;

        let result = get_oid4vci_client_metadata(&credential_offer(&mock_server.uri()), &[]).await;

        assert!(matches!(result, Err(DidParseError)), "{result:?}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_request_that_is_not_signed_is_refused() {
        let state = test_state().await;
        let (_, client_did) = verifier().await;
        let client_metadata = json!({
            "client_name": CLIENT_NAME,
            "id_token_signed_response_alg": "EdDSA",
            "vp_formats_supported": { "jwt_vc_json": { "alg_values": ["EdDSA"] } },
            "subject_syntax_types_supported": ["did:key"],
        });
        let siopv2_request = siopv2_request(&client_did, client_metadata.clone());
        let oid4vp_request = oid4vp_request(&client_did, client_metadata);
        // The parameters in the open win over a Request Object next to them, so that is unsigned as well.
        let with_a_request_uri = format!("{oid4vp_request}&request_uri=https%3A%2F%2Fexample.com%2Frequest");

        for request in [siopv2_request, oid4vp_request, with_a_request_uri] {
            let result = parse_qr_code(&state, request).await;

            assert!(
                matches!(&result, Err(UntrustedError(reason)) if reason.contains("not signed")),
                "{result:?}"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn siopv2_request_initializes_the_siopv2_flow_and_downloads_the_client_logo() {
        *ASSETS_DIR.lock().unwrap() = TempDir::new().unwrap().keep();

        let mock_server = MockServer::start().await;
        let logo_uri = mount_logo(&mock_server).await;

        let state = test_state().await;
        let (verifier, client_did) = verifier().await;
        let request = siopv2_request(
            &client_did,
            json!({
                "client_name": CLIENT_NAME,
                "logo_uri": logo_uri,
                "id_token_signed_response_alg": "EdDSA",
                "subject_syntax_types_supported": ["did:key"],
            }),
        );
        let parsed = parse_qr_code(&state, signed(verifier, &client_did, request).await)
            .await
            .unwrap();
        assert!(matches!(parsed, ParsedQrCode::Siopv2(_)));

        let (client_metadata, active_flow) = get_client_metadata_init_active_flow(parsed, &[]).await.unwrap();

        assert_eq!(client_metadata.client_name, CLIENT_NAME);
        assert_eq!(client_metadata.logo_uri.as_deref(), Some(logo_uri.as_str()));
        assert_eq!(client_metadata.connection_url, "https://example.com");
        assert_eq!(client_metadata.redirect_uri.as_deref(), Some("https://example.com/"));
        assert_eq!(
            client_metadata.proofs,
            vec![Proof::new(
                Identity::did(&client_did).unwrap(),
                ProofMethod::SignedRequest
            )]
        );
        assert!(matches!(active_flow, ActiveFlow::Siopv2 { .. }));

        let downloaded_logo = ASSETS_DIR
            .lock()
            .unwrap()
            .join("tmp")
            .join(format!("{}.png", hash(&logo_uri)));
        assert!(downloaded_logo.exists());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn siopv2_request_without_client_name_falls_back_to_the_connection_url() {
        let state = test_state().await;
        let (verifier, client_did) = verifier().await;
        let request = siopv2_request(
            &client_did,
            json!({
                "id_token_signed_response_alg": "EdDSA",
                "subject_syntax_types_supported": ["did:key"],
            }),
        );
        let parsed = parse_qr_code(&state, signed(verifier, &client_did, request).await)
            .await
            .unwrap();

        let (client_metadata, _) = get_client_metadata_init_active_flow(parsed, &[]).await.unwrap();

        assert_eq!(client_metadata.client_name, "https://example.com");
        assert_eq!(client_metadata.logo_uri, None);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn oid4vp_request_initializes_the_oid4vp_flow_and_downloads_the_client_logo() {
        *ASSETS_DIR.lock().unwrap() = TempDir::new().unwrap().keep();

        let mock_server = MockServer::start().await;
        let logo_uri = mount_logo(&mock_server).await;

        let state = test_state().await;
        let (verifier, client_did) = verifier().await;
        let request = oid4vp_request(
            &client_did,
            json!({
                "client_name": CLIENT_NAME,
                "logo_uri": logo_uri,
                "vp_formats_supported": { "jwt_vc_json": { "alg_values": ["EdDSA"] } },
                "subject_syntax_types_supported": ["did:key"],
            }),
        );
        let parsed = parse_qr_code(&state, signed(verifier, &client_did, request).await)
            .await
            .unwrap();
        assert!(matches!(parsed, ParsedQrCode::Oid4vp(_, None)));

        let (client_metadata, active_flow) = get_client_metadata_init_active_flow(parsed, &[]).await.unwrap();

        assert_eq!(client_metadata.client_name, CLIENT_NAME);
        assert_eq!(client_metadata.logo_uri.as_deref(), Some(logo_uri.as_str()));
        assert_eq!(client_metadata.connection_url, "https://example.com");
        assert_eq!(
            client_metadata.proofs,
            vec![Proof::new(
                Identity::did(&client_did).unwrap(),
                ProofMethod::SignedRequest
            )]
        );
        // OID4VP flows started from a QR-code are never part of an interactive OID4VCI authorization.
        assert!(matches!(
            active_flow,
            ActiveFlow::Oid4vp {
                is_interactive: false,
                ..
            }
        ));

        let downloaded_logo = ASSETS_DIR
            .lock()
            .unwrap()
            .join("tmp")
            .join(format!("{}.png", hash(&logo_uri)));
        assert!(downloaded_logo.exists());
    }

    /// The DID of a verifier the user may already know, which another one names in its Client Identifier.
    const KNOWN_VERIFIER_DID: &str = "did:key:z6Mkm9yeuZK7inXBNjnNH3vAs9uUjqfy3mfNoKBKsKBrv8Tb";

    #[test]
    fn a_verifier_is_identified_by_a_decentralized_identifier_or_a_bare_did() {
        for client_id in [
            format!("decentralized_identifier:{KNOWN_VERIFIER_DID}"),
            KNOWN_VERIFIER_DID.to_string(),
        ] {
            assert_eq!(
                client_did(&client_id).unwrap().to_string(),
                KNOWN_VERIFIER_DID,
                "{client_id}"
            );
        }
    }

    #[test]
    fn a_did_behind_another_client_identifier_prefix_is_refused() {
        for prefix in [
            "x509_san_dns",
            "x509_hash",
            "verifier_attestation",
            "redirect_uri",
            "openid_federation",
            "pre-registered",
        ] {
            let client_id = format!("{prefix}:{KNOWN_VERIFIER_DID}");
            assert!(
                matches!(client_did(&client_id), Err(AppError::UntrustedError(_))),
                "{client_id}"
            );
        }
        assert!(matches!(
            client_did("verifier.example.com"),
            Err(AppError::UntrustedError(_))
        ));
    }

    /// The P-256 key a federation Verifier signs its Request Objects with in these tests, and its public JWK.
    const VERIFIER_SIGNING_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgETs+s8bAJ5R05s1z
qSK+GzoHMODhZt6M0RjEMnJce0uhRANCAASIineSAAd6cZY73foUz6Diwd8hNQjx
4+yaLis4ZcwrV3OxefxlDTtWQkLTvix9Uxxd2WXKAg4aZUfJ4e9gZWb5
-----END PRIVATE KEY-----";

    fn verifier_jwk() -> serde_json::Value {
        json!({
            "kty": "EC", "crv": "P-256", "kid": "verifier-key", "use": "sig",
            "x": "iIp3kgAHenGWO936FM-g4sHfITUI8ePsmi4rOGXMK1c",
            "y": "c7F5_GUNO1ZCQtO-LH1THF3ZZcoCDhplR8nh72BlZvk"
        })
    }

    /// The `openid_credential_verifier` metadata of the test Verifier, with `keys` as its `jwks`.
    fn verifier_metadata(keys: Vec<serde_json::Value>) -> serde_json::Value {
        json!({
            "jwks": { "keys": keys },
            "vp_formats_supported": { "jwt_vc_json": { "alg_values": ["ES256"] } },
        })
    }

    /// Mounts the Entity Configuration of a Verifier at `entity_id`, with `verifier_metadata` (if any) as its
    /// `openid_credential_verifier` metadata.
    async fn mount_verifier_configuration(
        mock_server: &MockServer,
        entity_id: &url::Url,
        verifier_metadata: Option<serde_json::Value>,
        authority_hints: Vec<url::Url>,
    ) {
        let mut jwks = JwkSet::new();
        jwks.add_key(federation_test_key());
        let mut config = EntityConfiguration::new(
            EntityId::from(entity_id.clone()),
            jwks,
            (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp(),
            chrono::Utc::now().timestamp(),
        );
        if !authority_hints.is_empty() {
            config = config.with_authority_hints(authority_hints.into_iter().map(EntityId::from).collect());
        }
        let mut claims = serde_json::to_value(&config).unwrap();
        claims["metadata"] = json!({
            "federation_entity": { "display_name": "Federated Verifier", "organization_name": "Verifier Org" },
        });
        if let Some(verifier_metadata) = verifier_metadata {
            claims["metadata"]["openid_credential_verifier"] = verifier_metadata;
        }
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-federation"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(encode_entity_statement(&claims))
                    .insert_header("content-type", "application/entity-statement+jwt"),
            )
            .mount(mock_server)
            .await;
    }

    /// A Request Object of the Verifier at `entity_id`, signed with `VERIFIER_SIGNING_KEY`, with its own
    /// `client_metadata` naming a spoofed client, and the members of `extra` set.
    fn federation_request_object(entity_id: &url::Url, response_uri: &str, extra: serde_json::Value) -> String {
        let mut claims = json!({
            "client_id": format!("openid_federation:{entity_id}"),
            "client_metadata": {
                "client_name": "Spoofed",
                "vp_formats_supported": { "jwt_vc_json": { "alg_values": ["EdDSA"] } },
            },
            "dcql_query": {
                "credentials": [{
                    "id": "CredentialQuery",
                    "format": "jwt_vc_json",
                    "meta": { "type_values": [["VerifiableCredential"], ["PersonalInformation"]] },
                    "claims": [{ "path": ["credentialSubject", "givenName"] }],
                }],
            },
            "nonce": "nonce",
            "response_uri": response_uri,
            "response_mode": "direct_post",
            "response_type": "vp_token",
        });
        // A `null` member of `extra` removes the member.
        for (name, value) in extra.as_object().unwrap() {
            match value {
                serde_json::Value::Null => claims.as_object_mut().unwrap().remove(name),
                value => claims.as_object_mut().unwrap().insert(name.clone(), value.clone()),
            };
        }
        let header = Header {
            typ: Some("oauth-authz-req+jwt".to_string()),
            kid: Some("verifier-key".to_string()),
            ..Header::new(Algorithm::ES256)
        };
        encode(
            &header,
            &claims,
            &EncodingKey::from_ec_pem(VERIFIER_SIGNING_KEY.as_bytes()).unwrap(),
        )
        .unwrap()
    }

    /// An OID4VP request by value of the Verifier at `entity_id` (see `federation_request_object`).
    fn federation_oid4vp_request(entity_id: &url::Url, response_uri: &str) -> String {
        let request_object = federation_request_object(entity_id, response_uri, json!({}));
        federation_request(&format!("openid_federation:{entity_id}"), "request", &request_object)
    }

    /// An authorization request with `client_id` and `parameter` (`request` or `request_uri`) set to `value`.
    fn federation_request(client_id: &str, parameter: &str, value: &str) -> String {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", client_id)
            .append_pair(parameter, value)
            .finish();
        format!("openid4vp://?{query}")
    }

    /// A Verifier at its own mock server, with its Entity Configuration mounted and no superior.
    async fn federation_verifier_server() -> (MockServer, url::Url) {
        let mock_server = MockServer::start().await;
        let entity_id = url::Url::parse(&mock_server.uri()).unwrap();
        mount_verifier_configuration(
            &mock_server,
            &entity_id,
            Some(verifier_metadata(vec![verifier_jwk()])),
            vec![],
        )
        .await;
        (mock_server, entity_id)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_oid4vp_request_naming_a_did_behind_another_prefix_gets_no_connection_of_that_did() {
        *ASSETS_DIR.lock().unwrap() = TempDir::new().unwrap().keep();

        // Signed with a key of the attacker's own DID, naming the DID of another verifier behind `x509_san_dns:`.
        let (attacker, _) = verifier().await;
        let client_id = format!("x509_san_dns:{KNOWN_VERIFIER_DID}");
        let request = oid4vp_request(
            &client_id,
            json!({
                "client_name": CLIENT_NAME,
                "vp_formats_supported": { "jwt_vc_json": { "alg_values": ["EdDSA"] } },
                "subject_syntax_types_supported": ["did:key"],
            }),
        );
        let state = test_state().await;

        // Refused when the request is read, or when its client metadata is built; never mapped to `KNOWN_VERIFIER_DID`.
        if let Ok(parsed) = parse_qr_code(&state, signed(attacker, &client_id, request).await).await {
            assert!(matches!(
                get_client_metadata_init_active_flow(parsed, &[]).await,
                Err(AppError::UntrustedError(_))
            ));
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_federation_verifier_is_identified_by_its_entity_configuration() {
        *ASSETS_DIR.lock().unwrap() = TempDir::new().unwrap().keep();
        let mock_server = MockServer::start().await;
        let entity_id = url::Url::parse(&mock_server.uri()).unwrap();
        mount_verifier_configuration(
            &mock_server,
            &entity_id,
            Some(verifier_metadata(vec![verifier_jwk()])),
            vec![],
        )
        .await;
        let request = federation_oid4vp_request(&entity_id, &format!("{}/response", mock_server.uri()));

        let parsed = parse_qr_code(&test_state().await, request).await.unwrap();
        let ParsedQrCode::Oid4vp(authorization_request, Some(verifier)) = &parsed else {
            panic!("not the request of a federation Verifier: {parsed:?}");
        };
        assert_eq!(verifier.entity_id, entity_id.as_str());
        assert!(verifier.trust_chains.is_empty());
        // The request's own `client_metadata` is ignored: the Verifier's metadata takes its place (OpenID4VP 1.0,
        // Section 5.9.3).
        let request = serde_json::to_value(authorization_request.as_ref()).unwrap();
        assert_eq!(
            request["client_metadata"]["vp_formats_supported"],
            json!({ "jwt_vc_json": { "alg_values": ["ES256"] } })
        );
        assert_eq!(request["client_metadata"].get("client_name"), None);

        let (client_metadata, _) = get_client_metadata_init_active_flow(parsed, &[]).await.unwrap();
        // DIIP v5, Appendix B: the name shown is the `display_name` of `federation_entity`.
        assert_eq!(client_metadata.client_name, "Federated Verifier");
        assert_eq!(
            client_metadata.proofs,
            vec![Proof::new(
                Identity::EntityId(entity_id.to_string()),
                ProofMethod::EntityConfiguration
            )]
        );
        assert_eq!(
            client_metadata.connection_key(),
            Some(crate::identity::ConnectionKey::EntityId(entity_id.to_string()))
        );
        assert_eq!(client_metadata.entity_id.as_deref(), Some(entity_id.as_str()));

        let connection_url = url::Url::parse(&client_metadata.connection_url).unwrap();
        let validation = entity_id_validation(&connection_url, client_metadata.entity_id.as_deref());
        assert_eq!(validation.status, ValidationStatus::Success);
        let elsewhere = entity_id_validation(
            &url::Url::parse("https://elsewhere.example").unwrap(),
            client_metadata.entity_id.as_deref(),
        );
        assert_eq!(elsewhere.status, ValidationStatus::Unknown);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_federation_verifier_request_signed_with_another_key_is_refused() {
        let mock_server = MockServer::start().await;
        let entity_id = url::Url::parse(&mock_server.uri()).unwrap();
        // The key of RFC 7515, Appendix A.3, under the `kid` the request names.
        let other_key = json!({
            "kty": "EC", "crv": "P-256", "kid": "verifier-key",
            "x": "f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU",
            "y": "x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0"
        });
        mount_verifier_configuration(
            &mock_server,
            &entity_id,
            Some(verifier_metadata(vec![other_key])),
            vec![],
        )
        .await;
        let request = federation_oid4vp_request(&entity_id, &format!("{}/response", mock_server.uri()));

        // Refused by the keys of the Entity Configuration, not by `validate_request`, which refuses with
        // `InvalidQRCodeError`.
        let error = parse_qr_code(&test_state().await, request).await.unwrap_err();
        assert!(
            matches!(&error, UntrustedError(message) if message.contains("not signed with a key of its Entity Configuration")),
            "{error:?}"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_federation_verifier_request_by_reference_is_verified_with_its_keys() {
        let (mock_server, entity_id) = federation_verifier_server().await;
        let request_object =
            federation_request_object(&entity_id, &format!("{}/response", mock_server.uri()), json!({}));
        Mock::given(method("GET"))
            .and(path("/request-object"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(request_object)
                    .insert_header("content-type", "application/oauth-authz-req+jwt"),
            )
            .mount(&mock_server)
            .await;
        let request = federation_request(
            &format!("openid_federation:{entity_id}"),
            "request_uri",
            &format!("{}/request-object", mock_server.uri()),
        );

        let parsed = parse_qr_code(&test_state().await, request).await.unwrap();
        assert!(matches!(parsed, ParsedQrCode::Oid4vp(_, Some(_))), "{parsed:?}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_federation_verifier_request_naming_another_client_is_refused() {
        let (mock_server, entity_id) = federation_verifier_server().await;
        let response_uri = format!("{}/response", mock_server.uri());

        // The Request Object names another client than the request.
        let request_object = federation_request_object(
            &entity_id,
            &response_uri,
            json!({ "client_id": "openid_federation:https://other.example" }),
        );
        let request = federation_request(&format!("openid_federation:{entity_id}"), "request", &request_object);
        let error = parse_qr_code(&test_state().await, request).await.unwrap_err();
        assert!(matches!(error, UntrustedError(_)), "{error:?}");

        // A SIOPv2 request with the prefix.
        let request_object = federation_request_object(
            &entity_id,
            &response_uri,
            json!({
                "response_type": "id_token",
                "scope": "openid",
                "redirect_uri": response_uri,
                "response_uri": null,
                "response_mode": null,
                "dcql_query": null,
            }),
        );
        let request = federation_request(&format!("openid_federation:{entity_id}"), "request", &request_object);
        let error = parse_qr_code(&test_state().await, request).await.unwrap_err();
        assert!(
            matches!(&error, UnsupportedError(message) if message.contains("Only OpenID4VP")),
            "{error:?}"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_request_with_the_federation_prefix_and_no_request_object_is_refused_unresolved() {
        let (mock_server, entity_id) = federation_verifier_server().await;
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", &format!("openid_federation:{entity_id}"))
            .append_pair("response_type", "vp_token")
            .append_pair("response_mode", "direct_post")
            .append_pair("response_uri", &format!("{}/response", mock_server.uri()))
            .append_pair("nonce", "nonce")
            .append_pair("dcql_query", r#"{"credentials":[{"id":"q","format":"jwt_vc_json"}]}"#)
            .finish();

        let error = parse_qr_code(&test_state().await, format!("openid4vp://?{query}"))
            .await
            .unwrap_err();
        assert!(matches!(error, UntrustedError(_)), "{error:?}");
        assert!(mock_server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_entity_identifier_with_a_query_or_userinfo_is_refused_unresolved() {
        let (mock_server, _) = federation_verifier_server().await;
        let port = url::Url::parse(&mock_server.uri()).unwrap().port().unwrap();
        for entity_id in [
            format!("http://127.0.0.1:{port}/?tenant=a"),
            format!("http://user@127.0.0.1:{port}"),
            format!("ftp://127.0.0.1:{port}"),
        ] {
            let error = federation_verifier::resolve(&format!("openid_federation:{entity_id}"))
                .await
                .unwrap_err();
            assert!(matches!(error, UntrustedError(_)), "{entity_id}: {error:?}");
        }
        assert!(mock_server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn the_domain_of_a_federation_verifier_is_validated_for_an_origin_only() {
        let connection_url = url::Url::parse("https://verifier.example").unwrap();
        let status = |entity_id: &str| entity_id_validation(&connection_url, Some(entity_id)).status;

        assert_eq!(status("https://verifier.example"), ValidationStatus::Success);
        assert_eq!(status("https://verifier.example/"), ValidationStatus::Success);
        // A tenant under a path of a shared host does not stand for the domain.
        assert_eq!(status("https://verifier.example/tenants/a"), ValidationStatus::Unknown);
        assert_eq!(status("https://verifier.example:8443"), ValidationStatus::Unknown);
        assert_eq!(status("https://elsewhere.example"), ValidationStatus::Unknown);
        assert_eq!(
            entity_id_validation(&connection_url, None).status,
            ValidationStatus::Unknown
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_federation_verifier_without_verifier_metadata_is_refused() {
        let mock_server = MockServer::start().await;
        let entity_id = url::Url::parse(&mock_server.uri()).unwrap();
        mount_verifier_configuration(&mock_server, &entity_id, None, vec![]).await;
        let request = federation_oid4vp_request(&entity_id, &format!("{}/response", mock_server.uri()));

        let error = parse_qr_code(&test_state().await, request).await.unwrap_err();
        assert!(matches!(error, UntrustedError(_)), "{error:?}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_federation_verifier_whose_superior_sets_a_policy_for_its_metadata_is_refused() {
        for (statement_metadata, refused) in [
            (json!({}), false),
            (
                json!({ "metadata_policy": { "openid_credential_verifier": { "vp_formats_supported": { "value": {} } } } }),
                true,
            ),
            (
                json!({ "metadata": { "openid_credential_verifier": { "client_name": "Set above" } } }),
                true,
            ),
            (
                json!({ "metadata_policy": { "federation_entity": { "display_name": { "value": "Set above" } } } }),
                true,
            ),
            (
                json!({ "metadata": { "federation_entity": { "display_name": "Set above" } } }),
                true,
            ),
            (json!({ "constraints": { "max_path_length": 0 } }), true),
            // A policy for another Entity Type does not concern the Verifier.
            (
                json!({ "metadata_policy": { "openid_relying_party": { "client_name": { "value": "Other" } } } }),
                false,
            ),
        ] {
            let verifier_server = MockServer::start().await;
            let trust_anchor_server = MockServer::start().await;
            let entity_id = url::Url::parse(&verifier_server.uri()).unwrap();
            let trust_anchor_id = url::Url::parse(&trust_anchor_server.uri()).unwrap();
            mount_verifier_configuration(
                &verifier_server,
                &entity_id,
                Some(verifier_metadata(vec![verifier_jwk()])),
                vec![trust_anchor_id.clone()],
            )
            .await;
            mount_entity_configuration(&trust_anchor_server, &trust_anchor_id, "Trust Anchor", vec![]).await;
            mount_subordinate_statement_with(
                &trust_anchor_server,
                &trust_anchor_id,
                &entity_id,
                statement_metadata.clone(),
            )
            .await;
            let request = federation_oid4vp_request(&entity_id, &format!("{}/response", verifier_server.uri()));

            let result = parse_qr_code(&test_state().await, request).await;
            assert_eq!(
                matches!(result, Err(UnsupportedError(_))),
                refused,
                "{statement_metadata}: {result:?}"
            );
            assert_eq!(result.is_ok(), !refused, "{statement_metadata}: {result:?}");
            if let Ok(ParsedQrCode::Oid4vp(_, Some(verifier))) = &result {
                // The Trust Chain checked is the one the ecosystems are shown from.
                assert_eq!(verifier.trust_chains.len(), 1);
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_federation_verifier_whose_intermediate_sets_a_policy_for_its_metadata_is_refused() {
        let verifier_server = MockServer::start().await;
        let intermediate_server = MockServer::start().await;
        let trust_anchor_server = MockServer::start().await;
        let entity_id = url::Url::parse(&verifier_server.uri()).unwrap();
        let intermediate_id = url::Url::parse(&intermediate_server.uri()).unwrap();
        let trust_anchor_id = url::Url::parse(&trust_anchor_server.uri()).unwrap();
        mount_verifier_configuration(
            &verifier_server,
            &entity_id,
            Some(verifier_metadata(vec![verifier_jwk()])),
            vec![intermediate_id.clone()],
        )
        .await;
        mount_entity_configuration(
            &intermediate_server,
            &intermediate_id,
            "Intermediate",
            vec![trust_anchor_id.clone()],
        )
        .await;
        mount_subordinate_statement_with(
            &intermediate_server,
            &intermediate_id,
            &entity_id,
            json!({ "metadata_policy": { "openid_credential_verifier": { "vp_formats_supported": { "value": {} } } } }),
        )
        .await;
        mount_entity_configuration(&trust_anchor_server, &trust_anchor_id, "Trust Anchor", vec![]).await;
        mount_subordinate_statement_with(&trust_anchor_server, &trust_anchor_id, &intermediate_id, json!({})).await;
        let request = federation_oid4vp_request(&entity_id, &format!("{}/response", verifier_server.uri()));

        let result = parse_qr_code(&test_state().await, request).await;
        assert!(matches!(result, Err(UnsupportedError(_))), "{result:?}");
    }

    /// Like `mount_subordinate_statement`, with the members of `extra` (such as `metadata_policy`) added.
    async fn mount_subordinate_statement_with(
        trust_anchor_server: &MockServer,
        trust_anchor_id: &url::Url,
        subject_entity_id: &url::Url,
        extra: serde_json::Value,
    ) {
        let mut jwks = JwkSet::new();
        jwks.add_key(federation_test_key());
        let statement = SubordinateStatement::new(
            EntityId::from(trust_anchor_id.clone()),
            EntityId::from(subject_entity_id.clone()),
            (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp(),
            chrono::Utc::now().timestamp(),
            jwks,
        );
        let mut claims = serde_json::to_value(&statement).unwrap();
        claims
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        Mock::given(method("GET"))
            .and(path("/federation-fetch"))
            .and(query_param("sub", subject_entity_id.as_str()))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(encode_entity_statement(&claims))
                    .insert_header("content-type", "application/entity-statement+jwt"),
            )
            .mount(trust_anchor_server)
            .await;
    }

    // A single symmetric key shared by every entity in these tests; only used to make the JWTs verifiable, not to assert on trust.
    fn federation_test_key() -> Jwk {
        Jwk {
            kty: "oct".to_string(),
            use_: Some("sig".to_string()),
            key_ops: None,
            alg: Some("HS256".to_string()),
            kid: Some("test-key-1".to_string()),
            x5u: None,
            x5c: None,
            x5t: None,
            x5t_s256: None,
            n: None,
            e: None,
            d: None,
            p: None,
            q: None,
            dp: None,
            dq: None,
            qi: None,
            crv: None,
            x: None,
            y: None,
            k: Some("dGVzdF9zZWNyZXRfa2V5".to_string()), // base64 encoded "test_secret_key"
            additional: Default::default(),
        }
    }

    fn encode_entity_statement<T: serde::Serialize>(claims: &T) -> String {
        let mut header = Header::new(Algorithm::HS256);
        header.typ = Some("entity-statement+jwt".to_string());
        header.kid = Some("test-key-1".to_string());
        encode(&header, claims, &EncodingKey::from_secret(b"test_secret_key").unwrap()).unwrap()
    }

    /// Mounts a self-signed OpenID Federation Entity Configuration for `entity_id` on its own mock server.
    /// An empty `authority_hints` marks the entity as a trust anchor (the chain's terminal node).
    async fn mount_entity_configuration(
        mock_server: &MockServer,
        entity_id: &url::Url,
        organization_name: &str,
        authority_hints: Vec<url::Url>,
    ) {
        mount_entity_configuration_with(
            mock_server,
            entity_id,
            json!({ "organization_name": organization_name }),
            authority_hints,
        )
        .await;
    }

    /// Like `mount_entity_configuration`, with the `federation_entity` metadata given as JSON, so that it can carry
    /// parameters the typed metadata does not know. The fetch and list endpoints are added to it.
    async fn mount_entity_configuration_with(
        mock_server: &MockServer,
        entity_id: &url::Url,
        mut federation_entity: serde_json::Value,
        authority_hints: Vec<url::Url>,
    ) {
        let mut jwks = JwkSet::new();
        jwks.add_key(federation_test_key());

        let mut config = EntityConfiguration::new(
            EntityId::from(entity_id.clone()),
            jwks,
            (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp(),
            chrono::Utc::now().timestamp(),
        );
        if !authority_hints.is_empty() {
            config = config.with_authority_hints(authority_hints.into_iter().map(EntityId::from).collect());
        }

        federation_entity["federation_fetch_endpoint"] = json!(entity_id.join("/federation-fetch").unwrap());
        federation_entity["federation_list_endpoint"] = json!(entity_id.join("/federation-list").unwrap());
        let mut claims = serde_json::to_value(&config).unwrap();
        claims["metadata"] = json!({ "federation_entity": federation_entity });

        Mock::given(method("GET"))
            .and(path("/.well-known/openid-federation"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(encode_entity_statement(&claims))
                    .insert_header("content-type", "application/entity-statement+jwt"),
            )
            .mount(mock_server)
            .await;
    }

    /// Mounts the Subordinate Statement a superior issues about `subject_entity_id`. Matched on
    /// `sub`, so one server can issue statements about several subordinates.
    async fn mount_subordinate_statement(
        trust_anchor_server: &MockServer,
        trust_anchor_id: &url::Url,
        subject_entity_id: &url::Url,
    ) {
        let mut jwks = JwkSet::new();
        jwks.add_key(federation_test_key());

        let statement = SubordinateStatement::new(
            EntityId::from(trust_anchor_id.clone()),
            EntityId::from(subject_entity_id.clone()),
            (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp(),
            chrono::Utc::now().timestamp(),
            jwks,
        );

        Mock::given(method("GET"))
            .and(path("/federation-fetch"))
            .and(query_param("sub", subject_entity_id.as_str()))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(encode_entity_statement(&statement))
                    .insert_header("content-type", "application/entity-statement+jwt"),
            )
            .mount(trust_anchor_server)
            .await;
    }

    /// Mounts the federation list endpoint through which a trust anchor enumerates its subordinates.
    async fn mount_subordinate_listing(trust_anchor_server: &MockServer, subordinate_ids: &[&url::Url]) {
        Mock::given(method("GET"))
            .and(path("/federation-list"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!(subordinate_ids)))
            .mount(trust_anchor_server)
            .await;
    }

    /// Mounts the `/public/ecosystem-profile` endpoint hosted by a trust anchor.
    async fn mount_ecosystem_profile(trust_anchor_server: &MockServer, name: &str) {
        Mock::given(method("GET"))
            .and(path("/public/ecosystem-profile"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "logoUri": format!("{}/logo.png", trust_anchor_server.uri()),
                "name": name,
                "description": null,
                "ecosystemLeader": {
                    "logoUri": format!("{}/logo.png", trust_anchor_server.uri()),
                    "name": name,
                    "description": null,
                    "identifier": trust_anchor_server.uri(),
                },
                "memberCount": 1,
                "members": [{
                    "logoUri": format!("{}/logo.png", trust_anchor_server.uri()),
                    "name": name,
                    "description": null,
                    "identifier": trust_anchor_server.uri(),
                }],
            })))
            .mount(trust_anchor_server)
            .await;
    }

    /// The shape `ssi-agent` served before it gained `members` and renamed `domain` to `identifier`.
    async fn mount_legacy_ecosystem_profile(trust_anchor_server: &MockServer, name: &str) {
        Mock::given(method("GET"))
            .and(path("/public/ecosystem-profile"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "logoUri": format!("{}/logo.png", trust_anchor_server.uri()),
                "name": name,
                "description": null,
                "ecosystemLeader": {
                    "logoUri": format!("{}/logo.png", trust_anchor_server.uri()),
                    "name": name,
                    "description": null,
                    "domain": trust_anchor_server.uri(),
                },
                "memberCount": 2,
            })))
            .mount(trust_anchor_server)
            .await;
    }

    #[tokio::test]
    async fn discover_ecosystems_finds_none_when_the_entity_is_not_part_of_any_federation() {
        let mock_server = MockServer::start().await;
        let entity_id: url::Url = mock_server.uri().parse().unwrap();

        // No `.well-known/openid-federation` is mounted, so the entity configuration fetch fails with a 404.
        let ecosystems = discover_ecosystems(&entity_id).await;

        assert_eq!(ecosystems, Ok(vec![]));
    }

    #[tokio::test]
    async fn discover_ecosystems_returns_a_single_ecosystem_profile_for_one_trust_anchor() {
        let leaf_server = MockServer::start().await;
        let trust_anchor_server = MockServer::start().await;

        let leaf_id: url::Url = leaf_server.uri().parse().unwrap();
        let trust_anchor_id: url::Url = trust_anchor_server.uri().parse().unwrap();

        mount_entity_configuration(&leaf_server, &leaf_id, "Leaf", vec![trust_anchor_id.clone()]).await;
        mount_entity_configuration(&trust_anchor_server, &trust_anchor_id, "Trust Anchor", vec![]).await;
        mount_subordinate_statement(&trust_anchor_server, &trust_anchor_id, &leaf_id).await;
        mount_ecosystem_profile(&trust_anchor_server, "Ecosystem One").await;

        let ecosystems = discover_ecosystems(&leaf_id).await.unwrap();

        assert_eq!(ecosystems.len(), 1);
        assert_eq!(ecosystems[0].name, "Ecosystem One");
    }

    #[tokio::test]
    async fn discover_ecosystems_returns_an_ecosystem_profile_per_trust_anchor() {
        let leaf_server = MockServer::start().await;
        let trust_anchor_one_server = MockServer::start().await;
        let trust_anchor_two_server = MockServer::start().await;

        let leaf_id: url::Url = leaf_server.uri().parse().unwrap();
        let trust_anchor_one_id: url::Url = trust_anchor_one_server.uri().parse().unwrap();
        let trust_anchor_two_id: url::Url = trust_anchor_two_server.uri().parse().unwrap();

        mount_entity_configuration(
            &leaf_server,
            &leaf_id,
            "Leaf",
            vec![trust_anchor_one_id.clone(), trust_anchor_two_id.clone()],
        )
        .await;
        mount_entity_configuration(
            &trust_anchor_one_server,
            &trust_anchor_one_id,
            "Trust Anchor One",
            vec![],
        )
        .await;
        mount_entity_configuration(
            &trust_anchor_two_server,
            &trust_anchor_two_id,
            "Trust Anchor Two",
            vec![],
        )
        .await;
        mount_subordinate_statement(&trust_anchor_one_server, &trust_anchor_one_id, &leaf_id).await;
        mount_subordinate_statement(&trust_anchor_two_server, &trust_anchor_two_id, &leaf_id).await;
        mount_ecosystem_profile(&trust_anchor_one_server, "Ecosystem One").await;
        mount_ecosystem_profile(&trust_anchor_two_server, "Ecosystem Two").await;

        let ecosystems = discover_ecosystems(&leaf_id).await.unwrap();

        assert_eq!(ecosystems.len(), 2);
        let names: std::collections::HashSet<_> = ecosystems.iter().map(|profile| profile.name.as_str()).collect();
        assert!(names.contains("Ecosystem One"));
        assert!(names.contains("Ecosystem Two"));
    }

    #[tokio::test]
    async fn discover_ecosystems_returns_one_profile_when_several_chains_share_a_trust_anchor() {
        let leaf_server = MockServer::start().await;
        let intermediate_server = MockServer::start().await;
        let trust_anchor_server = MockServer::start().await;

        let leaf_id: url::Url = leaf_server.uri().parse().unwrap();
        let intermediate_id: url::Url = intermediate_server.uri().parse().unwrap();
        let trust_anchor_id: url::Url = trust_anchor_server.uri().parse().unwrap();

        // Subordinate to both, so discovery finds `leaf -> intermediate -> anchor` and
        // `leaf -> anchor`, ending at the same anchor. `leaf -> intermediate` ends a chain too,
        // since a superior with superiors of its own may still be a trust anchor.
        mount_entity_configuration(
            &leaf_server,
            &leaf_id,
            "Leaf",
            vec![intermediate_id.clone(), trust_anchor_id.clone()],
        )
        .await;
        mount_entity_configuration(
            &intermediate_server,
            &intermediate_id,
            "Intermediate",
            vec![trust_anchor_id.clone()],
        )
        .await;
        mount_entity_configuration(&trust_anchor_server, &trust_anchor_id, "Trust Anchor", vec![]).await;

        mount_subordinate_statement(&intermediate_server, &intermediate_id, &leaf_id).await;
        mount_subordinate_statement(&trust_anchor_server, &trust_anchor_id, &intermediate_id).await;
        mount_subordinate_statement(&trust_anchor_server, &trust_anchor_id, &leaf_id).await;
        mount_ecosystem_profile(&trust_anchor_server, "Ecosystem One").await;

        let ecosystems = discover_ecosystems(&leaf_id).await.unwrap();

        let names: Vec<_> = ecosystems.iter().map(|profile| profile.name.as_str()).collect();
        assert_eq!(names, vec!["Intermediate", "Ecosystem One"]);
    }

    #[tokio::test]
    async fn discover_ecosystems_keeps_a_profile_in_the_legacy_shape() {
        let leaf_server = MockServer::start().await;
        let trust_anchor_server = MockServer::start().await;

        let leaf_id: url::Url = leaf_server.uri().parse().unwrap();
        let trust_anchor_id: url::Url = trust_anchor_server.uri().parse().unwrap();

        mount_entity_configuration(&leaf_server, &leaf_id, "Leaf", vec![trust_anchor_id.clone()]).await;
        mount_entity_configuration(&trust_anchor_server, &trust_anchor_id, "Trust Anchor", vec![]).await;
        mount_subordinate_statement(&trust_anchor_server, &trust_anchor_id, &leaf_id).await;
        mount_legacy_ecosystem_profile(&trust_anchor_server, "Ecosystem One").await;

        let ecosystems = discover_ecosystems(&leaf_id).await.unwrap();

        assert_eq!(ecosystems.len(), 1);
        assert_eq!(ecosystems[0].name, "Ecosystem One");
        assert_eq!(ecosystems[0].member_count, 2);
        assert!(ecosystems[0].members.is_empty());
        assert_eq!(
            ecosystems[0].ecosystem_leader.identifier.as_deref(),
            Some(trust_anchor_server.uri().as_str())
        );
    }

    #[tokio::test]
    async fn discover_ecosystems_describes_a_trust_anchor_without_an_ecosystem_profile_by_its_federation_endpoints() {
        let leaf_server = MockServer::start().await;
        let trust_anchor_server = MockServer::start().await;

        let leaf_id: url::Url = leaf_server.uri().parse().unwrap();
        let trust_anchor_id: url::Url = trust_anchor_server.uri().parse().unwrap();
        // Listed by the trust anchor, but serves no entity configuration.
        let unreachable_member_id: url::Url = "http://127.0.0.1:1".parse().unwrap();

        mount_entity_configuration(&leaf_server, &leaf_id, "Leaf", vec![trust_anchor_id.clone()]).await;
        mount_entity_configuration(&trust_anchor_server, &trust_anchor_id, "Trust Anchor", vec![]).await;
        mount_subordinate_statement(&trust_anchor_server, &trust_anchor_id, &leaf_id).await;
        mount_subordinate_listing(&trust_anchor_server, &[&leaf_id, &unreachable_member_id]).await;

        let ecosystems = discover_ecosystems(&leaf_id).await.unwrap();

        assert_eq!(ecosystems.len(), 1);
        assert_eq!(ecosystems[0].name, "Trust Anchor");
        assert_eq!(ecosystems[0].ecosystem_leader.name, "Trust Anchor");
        assert_eq!(
            ecosystems[0].ecosystem_leader.identifier.as_deref(),
            Some(trust_anchor_id.as_str())
        );
        assert_eq!(ecosystems[0].member_count, 2);
        let members: Vec<_> = ecosystems[0]
            .members
            .iter()
            .map(|member| (member.name.as_str(), member.identifier.as_deref()))
            .collect();
        assert_eq!(
            members,
            vec![
                ("Leaf", Some(leaf_id.as_str())),
                ("127.0.0.1", Some(unreachable_member_id.as_str()))
            ]
        );
    }

    /// A UniTrust trust anchor: the ecosystem is named by `display_name` and pictured by `logo_uri`, its leader is
    /// named by `organization_name` and pictured by `unitrust_organization_logo_uri`.
    fn unitrust_trust_anchor(trust_anchor_server: &MockServer) -> serde_json::Value {
        json!({
            "display_name": "Community Learning Network",
            "organization_name": "Capella",
            "description": "Organisations that recognise community learning with shared badges.",
            "logo_uri": format!("{}/ecosystem.png", trust_anchor_server.uri()),
            "unitrust_organization_logo_uri": format!("{}/capella.png", trust_anchor_server.uri()),
        })
    }

    #[tokio::test]
    async fn discover_ecosystems_names_a_unitrust_ecosystem_apart_from_its_leader() {
        let leaf_server = MockServer::start().await;
        let trust_anchor_server = MockServer::start().await;

        let leaf_id: url::Url = leaf_server.uri().parse().unwrap();
        let trust_anchor_id: url::Url = trust_anchor_server.uri().parse().unwrap();

        mount_entity_configuration(&leaf_server, &leaf_id, "Sargas", vec![trust_anchor_id.clone()]).await;
        mount_entity_configuration_with(
            &trust_anchor_server,
            &trust_anchor_id,
            unitrust_trust_anchor(&trust_anchor_server),
            vec![],
        )
        .await;
        mount_subordinate_statement(&trust_anchor_server, &trust_anchor_id, &leaf_id).await;

        let ecosystems = discover_ecosystems(&leaf_id).await.unwrap();

        assert_eq!(ecosystems.len(), 1);
        let ecosystem = &ecosystems[0];
        assert_eq!(ecosystem.name, "Community Learning Network");
        assert_eq!(
            ecosystem.description.as_deref(),
            Some("Organisations that recognise community learning with shared badges.")
        );
        assert_eq!(
            ecosystem.logo_uri,
            Some(format!("{}/ecosystem.png", trust_anchor_server.uri()))
        );
        assert_eq!(ecosystem.ecosystem_leader.name, "Capella");
        assert_eq!(
            ecosystem.ecosystem_leader.logo_uri,
            Some(format!("{}/capella.png", trust_anchor_server.uri()))
        );
        // The trust anchor publishes no `organization_uri`, and its own identifier is the ecosystem's, not the leader's.
        assert_eq!(ecosystem.ecosystem_leader.identifier, None);
    }

    #[tokio::test]
    async fn discover_ecosystems_identifies_the_leader_by_the_organization_uri_of_the_trust_anchor() {
        let leaf_server = MockServer::start().await;
        let trust_anchor_server = MockServer::start().await;

        let leaf_id: url::Url = leaf_server.uri().parse().unwrap();
        let trust_anchor_id: url::Url = trust_anchor_server.uri().parse().unwrap();

        let mut trust_anchor = unitrust_trust_anchor(&trust_anchor_server);
        trust_anchor["organization_uri"] = json!("https://capella.example.com/");
        mount_entity_configuration(&leaf_server, &leaf_id, "Sargas", vec![trust_anchor_id.clone()]).await;
        mount_entity_configuration_with(&trust_anchor_server, &trust_anchor_id, trust_anchor, vec![]).await;
        mount_subordinate_statement(&trust_anchor_server, &trust_anchor_id, &leaf_id).await;

        let ecosystems = discover_ecosystems(&leaf_id).await.unwrap();

        assert_eq!(
            ecosystems[0].ecosystem_leader.identifier.as_deref(),
            Some("https://capella.example.com/")
        );
    }

    /// The leader issues credentials itself: as a subordinate of its own trust anchor, its ecosystem is found like
    /// any other.
    #[tokio::test]
    async fn discover_ecosystems_finds_the_ecosystem_the_entity_leads_as_a_subordinate_of_its_own_trust_anchor() {
        let leader_server = MockServer::start().await;
        let trust_anchor_server = MockServer::start().await;

        let leader_id: url::Url = leader_server.uri().parse().unwrap();
        let trust_anchor_id: url::Url = trust_anchor_server.uri().parse().unwrap();

        mount_entity_configuration(&leader_server, &leader_id, "Capella", vec![trust_anchor_id.clone()]).await;
        mount_entity_configuration_with(
            &trust_anchor_server,
            &trust_anchor_id,
            unitrust_trust_anchor(&trust_anchor_server),
            vec![],
        )
        .await;
        mount_subordinate_statement(&trust_anchor_server, &trust_anchor_id, &leader_id).await;
        mount_subordinate_listing(&trust_anchor_server, &[&leader_id]).await;

        let ecosystems = discover_ecosystems(&leader_id).await.unwrap();

        assert_eq!(ecosystems.len(), 1);
        assert_eq!(ecosystems[0].name, "Community Learning Network");
        assert_eq!(ecosystems[0].ecosystem_leader.name, "Capella");
        let members: Vec<_> = ecosystems[0]
            .members
            .iter()
            .map(|member| (member.name.as_str(), member.identifier.as_deref()))
            .collect();
        assert_eq!(members, vec![("Capella", Some(leader_id.as_str()))]);
    }

    #[tokio::test]
    async fn discover_ecosystems_fails_when_the_entity_configuration_cannot_be_fetched() {
        let mock_server = MockServer::start().await;
        let entity_id: url::Url = mock_server.uri().parse().unwrap();
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-federation"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&mock_server)
            .await;

        assert!(discover_ecosystems(&entity_id).await.is_err());
    }

    #[tokio::test]
    async fn discover_ecosystems_finds_none_for_a_website_that_serves_no_entity_configuration() {
        let mock_server = MockServer::start().await;
        let entity_id: url::Url = mock_server.uri().parse().unwrap();
        // A single-page app answers every path with its index.
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<!doctype html><html></html>"))
            .mount(&mock_server)
            .await;

        assert_eq!(discover_ecosystems(&entity_id).await, Ok(vec![]));
    }

    #[tokio::test]
    async fn discover_ecosystems_fails_for_an_entity_configuration_that_does_not_verify() {
        let mock_server = MockServer::start().await;
        let entity_id: url::Url = mock_server.uri().parse().unwrap();
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-federation"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                "not-a-signed-entity-configuration",
                "application/entity-statement+jwt; charset=utf-8",
            ))
            .mount(&mock_server)
            .await;

        assert!(discover_ecosystems(&entity_id).await.is_err());
    }

    #[tokio::test]
    async fn discover_ecosystems_fails_for_an_entity_configuration_served_as_another_media_type() {
        let mock_server = MockServer::start().await;
        let entity_id: url::Url = mock_server.uri().parse().unwrap();
        // Signed by a key it does not publish, so it does not verify.
        let claims = EntityConfiguration::new(
            EntityId::from(entity_id.clone()),
            JwkSet::new(),
            (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp(),
            chrono::Utc::now().timestamp(),
        );
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-federation"))
            .respond_with(ResponseTemplate::new(200).set_body_string(encode_entity_statement(&claims)))
            .mount(&mock_server)
            .await;

        assert!(discover_ecosystems(&entity_id).await.is_err());
    }

    #[tokio::test]
    async fn discover_ecosystems_within_a_time_limit_leaves_a_slow_federation_unavailable() {
        let mock_server = MockServer::start().await;
        let entity_id: url::Url = mock_server.uri().parse().unwrap();
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-federation"))
            .respond_with(ResponseTemplate::new(404).set_delay(std::time::Duration::from_secs(2)))
            .mount(&mock_server)
            .await;

        let result = discover_ecosystems_within(&entity_id, Duration::from_millis(100)).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn discover_ecosystems_fails_when_no_superior_can_be_reached() {
        let leaf_server = MockServer::start().await;
        let leaf_id: url::Url = leaf_server.uri().parse().unwrap();
        let unreachable_superior_id: url::Url = "http://127.0.0.1:1".parse().unwrap();

        mount_entity_configuration(&leaf_server, &leaf_id, "Leaf", vec![unreachable_superior_id]).await;

        assert!(discover_ecosystems(&leaf_id).await.is_err());
    }

    #[test]
    fn federation_member_skips_empty_names() {
        let entity_id = EntityId::from(url::Url::parse("https://member.example.com").unwrap());

        let metadata: FederationEntityMetadata =
            serde_json::from_value(json!({ "organization_name": " ", "display_name": "Member" })).unwrap();
        assert_eq!(federation_member(&entity_id, Some(&metadata)).name, "Member");

        let metadata: FederationEntityMetadata =
            serde_json::from_value(json!({ "organization_name": "", "display_name": "" })).unwrap();
        assert_eq!(
            federation_member(&entity_id, Some(&metadata)).name,
            "member.example.com"
        );
    }

    mod x509_verifiers {
        //! Verifiers with an `x509_san_dns:` Client Identifier (OpenID4VP 1.0, Section 5.9.3), signing under the test
        //! PKI of `tests/fixtures/x509-verifier`.
        use super::*;
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        const CLIENT_ID: &str = "x509_san_dns:verifier.example";
        const RESPONSE_URI: &str = "https://verifier.example/post";

        fn fixture(name: &str) -> String {
            let path = format!("{}/tests/fixtures/x509-verifier/{name}", env!("CARGO_MANIFEST_DIR"));
            std::fs::read_to_string(path).unwrap()
        }

        /// The base64 DER of the certificate `name`, for an `x5c`.
        fn x5c_entry(name: &str) -> String {
            let pem = fixture(&format!("{name}.pem"));
            let body: String = pem.lines().filter(|line| !line.starts_with("-----")).collect();
            STANDARD.encode(STANDARD.decode(body).unwrap())
        }

        /// A Request Object of `client_id` with Response Mode `direct_post` to `response_uri`, signed with the key of
        /// `leaf` and carrying `leaf` and the intermediate CA.
        fn request_object(client_id: &str, response_uri: &str, leaf: &str) -> String {
            let mut header = Header::new(Algorithm::ES256);
            header.typ = Some("oauth-authz-req+jwt".to_string());
            header.x5c = Some(vec![x5c_entry(leaf), x5c_entry("intermediate")]);
            let claims = json!({
                "client_id": client_id,
                "response_type": "vp_token",
                "response_mode": "direct_post",
                "response_uri": response_uri,
                "nonce": "nonce",
                "state": "state",
                "dcql_query": { "credentials": [{
                    "id": "pid", "format": "dc+sd-jwt", "meta": { "vct_values": ["urn:eudi:pid:1"] }
                }] },
                "client_metadata": {
                    "client_name": CLIENT_NAME,
                    "vp_formats_supported": { "dc+sd-jwt": { "sd-jwt_alg_values": ["ES256"] } }
                },
            });
            let key = EncodingKey::from_ec_pem(fixture(&format!("{leaf}.key")).as_bytes()).unwrap();
            encode(&header, &claims, &key).unwrap()
        }

        fn by_value(client_id: &str, request_object: &str) -> String {
            federation_request(client_id, "request", request_object)
        }

        async fn state_trusting(anchor: &str) -> AppState {
            AppState {
                trust_anchors: vec![fixture(anchor)],
                ..test_state().await
            }
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn a_request_signed_under_a_certificate_of_the_trust_anchor_identifies_the_verifier_by_its_dns_name() {
            *ASSETS_DIR.lock().unwrap() = TempDir::new().unwrap().keep();
            let state = state_trusting("root.pem").await;

            // Also with the DNS name in another case: it is compared and kept in lower case.
            for client_id in [CLIENT_ID, "x509_san_dns:Verifier.Example"] {
                let request = by_value(client_id, &request_object(client_id, RESPONSE_URI, "leaf"));
                let parsed = parse_qr_code(&state, request).await.unwrap();
                let ParsedQrCode::Oid4vpX509(_, ref identity) = parsed else {
                    panic!("not an X.509 request: {parsed:?}");
                };
                let verifier = Identity::X509 {
                    dns_name: "verifier.example".to_string(),
                };
                assert_eq!(identity, &verifier);

                let (client_metadata, active_flow) = get_client_metadata_init_active_flow(parsed, &[]).await.unwrap();
                assert_eq!(client_metadata.client_name, CLIENT_NAME);
                assert_eq!(
                    client_metadata.proofs,
                    vec![Proof::new(verifier, ProofMethod::SignedRequest)]
                );
                assert_eq!(
                    client_metadata.connection_key(),
                    Some(crate::identity::ConnectionKey::Domain("verifier.example".to_string()))
                );
                assert!(matches!(active_flow, ActiveFlow::Oid4vp { .. }));
            }
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn a_request_by_reference_is_fetched_and_verified() {
            let mock_server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/request"))
                .respond_with(ResponseTemplate::new(200).set_body_string(request_object(
                    CLIENT_ID,
                    RESPONSE_URI,
                    "leaf",
                )))
                .expect(1)
                .mount(&mock_server)
                .await;
            let state = state_trusting("root.pem").await;

            let request = federation_request(CLIENT_ID, "request_uri", &format!("{}/request", mock_server.uri()));
            assert!(matches!(
                parse_qr_code(&state, request).await.unwrap(),
                ParsedQrCode::Oid4vpX509(..)
            ));
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn without_trust_anchors_a_request_is_refused_before_it_is_fetched() {
            let mock_server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/request"))
                .respond_with(ResponseTemplate::new(200).set_body_string(request_object(
                    CLIENT_ID,
                    RESPONSE_URI,
                    "leaf",
                )))
                .expect(0)
                .mount(&mock_server)
                .await;
            let state = test_state().await;

            let request = federation_request(CLIENT_ID, "request_uri", &format!("{}/request", mock_server.uri()));
            let error = parse_qr_code(&state, request).await.unwrap_err();
            assert!(matches!(error, AppError::UntrustedError(_)), "{error:?}");
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn a_request_not_signed_under_a_valid_certificate_of_its_dns_name_is_refused() {
            let wildcard = "x509_san_dns:www.example.com";
            for (anchor, client_id, response_uri, leaf) in [
                // The chain leads to another root than the trust anchor.
                ("other-root.pem", CLIENT_ID, RESPONSE_URI, "leaf"),
                // The leaf has expired.
                ("root.pem", CLIENT_ID, RESPONSE_URI, "leaf-expired"),
                // The leaf names no other DNS name.
                (
                    "root.pem",
                    "x509_san_dns:other.example",
                    "https://other.example/post",
                    "leaf",
                ),
                // A wildcard certifies no host.
                ("root.pem", wildcard, "https://www.example.com/post", "leaf-wildcard"),
                // The Response URI is on another host than the DNS name (OpenID4VP 1.0, Section 5.9.3).
                ("root.pem", CLIENT_ID, "https://attacker.example/post", "leaf"),
            ] {
                let state = state_trusting(anchor).await;
                let request = by_value(client_id, &request_object(client_id, response_uri, leaf));
                let error = parse_qr_code(&state, request).await.unwrap_err();
                assert!(
                    matches!(error, AppError::UntrustedError(_)),
                    "{leaf} for {client_id}: {error:?}"
                );
            }
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn the_client_identifier_of_the_request_object_must_be_the_requests() {
            let state = state_trusting("root.pem").await;
            let request = by_value(
                "x509_san_dns:alt.example",
                &request_object(CLIENT_ID, RESPONSE_URI, "leaf"),
            );
            let error = parse_qr_code(&state, request).await.unwrap_err();
            assert!(matches!(error, AppError::UntrustedError(_)), "{error:?}");
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn an_x509_hash_verifier_is_refused_before_its_request_is_fetched() {
            let mock_server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200))
                .expect(0)
                .mount(&mock_server)
                .await;
            let state = state_trusting("root.pem").await;

            let request = federation_request(
                "x509_hash:47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU",
                "request_uri",
                &format!("{}/request", mock_server.uri()),
            );
            let error = parse_qr_code(&state, request).await.unwrap_err();
            assert!(matches!(error, AppError::UnsupportedError(_)), "{error:?}");
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn an_error_fetching_the_request_names_no_request_uri() {
            let mock_server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(404))
                .mount(&mock_server)
                .await;
            let state = state_trusting("root.pem").await;

            let request_uri = format!("{}/request/secret-session-token", mock_server.uri());
            let request = federation_request(CLIENT_ID, "request_uri", &request_uri);
            let error = parse_qr_code(&state, request).await.unwrap_err();
            // Not fetched, which says nothing about the trust in the Verifier.
            assert!(matches!(error, AppError::DownloadAborted(_)), "{error:?}");
            assert!(
                !format!("{error} {error:?}").contains("secret-session-token"),
                "{error:?}"
            );
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn a_fetch_error_without_its_typed_cause_is_recognised() {
            // openid4vc keeps only the messages of a `reqwest` error caused by another one that names a URL, such as an
            // HTTPS-only client gives for a redirect to `http`. A redirect policy hands that cause in without TLS.
            let refused = reqwest::Client::builder()
                .https_only(true)
                .build()
                .unwrap()
                .get("http://verifier.example/request")
                .send()
                .await
                .unwrap_err();
            let refused = std::sync::Mutex::new(Some(refused));
            let policy = reqwest::redirect::Policy::custom(move |attempt| match refused.lock().unwrap().take() {
                Some(refused) => attempt.error(refused),
                None => attempt.stop(),
            });
            let mock_server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(302).insert_header("location", "/elsewhere"))
                .mount(&mock_server)
                .await;
            let state = state_trusting("root.pem").await;
            let identity_manager = state.core_utils.managers.lock().await.identity_manager.take();
            let provider_manager = identity_manager
                .unwrap()
                .provider_manager
                .with_http_client(reqwest::Client::builder().redirect(policy).build().unwrap());
            let resolver = crate::x509::resolver(&[fixture("root.pem")]).unwrap();

            let request = federation_request(CLIENT_ID, "request_uri", &format!("{}/request", mock_server.uri()));
            let error = provider_manager
                .validate_request_with_x509(request, &siopv2::X509Trust::new(resolver))
                .await
                .unwrap_err();
            assert!(!error.chain().any(|cause| cause.is::<reqwest::Error>()), "{error:?}");
            assert!(is_fetch_error(&error), "{error:?}");
        }
    }
}
