use crate::logging::url_without_query;
use crate::state::core_utils::helpers::download_logo;
use crate::state::core_utils::{ActiveFlow, Oid4vciStage};
use crate::state::credentials::credential_query_matching::{
    ensure_shareable, match_credential_queries, summarize_requested_credentials, with_last_shared,
};
use crate::state::credentials::reducers::send_interactive_authorization_request_follow_up::{
    refuse_presentation_to_unverified_issuer, refuse_presentation_without_signed_metadata,
};
use crate::state::credentials::reducers::send_token_request::send_token_request;
use crate::state::qr_code::reducers::accept_connection::get_oid4vp_client_metadata;
use crate::state::user_prompt::{ClientMetadata, CurrentUserPrompt};
use crate::state::{UNIME_CLIENT_ID, UNIME_REDIRECT_URI};
use crate::well_known::{get_authorization_server_metadata, load_verified_credential_issuer_metadata};
use crate::{
    error::AppError::{self, *},
    state::{
        actions::{listen, Action},
        core_utils::CoreUtils,
        credentials::actions::{
            authorization_code_received::CodeReceived, credential_offers_selected::CredentialOffersSelected,
        },
        AppState,
    },
};
use log::{debug, info, warn};
use oid4vc_core::authorization_request::{AuthorizationRequest, Object};
use oid4vci::authorization_request::CodeChallengeMethod;
use oid4vci::InteractionType;
use oid4vci::{
    authorization_details::{AuthorizationDetailsObject, OpenidCredential},
    credential_issuer::{
        credential_issuer_identifier::CredentialIssuerIdentifier, credential_issuer_metadata::CredentialIssuerMetadata,
    },
    credential_offer::Grants,
    pkce,
};
use oid4vp::oid4vp::OID4VP;
use tauri_plugin_opener::OpenerExt;
use uuid::Uuid;

/// Handles the `CredentialOffersSelected` action, which is triggered by accepting the `CredentialOffer` prompt set by `read_credential_offer`.
/// Sends the credential request to the credential issuer in 3 possible flows:
/// 1. Pre-authorized code flow: this also handles the response immediately by chaining the `send_token_request` reducer in the return.
/// 2. Authorization code flow with interactive_authorization_endpoint: this requires the user to complete an interactive authorization request. This is an intermediary OID4VP flow
///    prompting the user to share the requested credentials necessary to authenticate/authorize the user to receive the credentials in the `CredentialOffer`.
///    The OID4VP flow will obtain an authorization code, which is then exchanged for the credential(s).
/// 3. Authorization code flow with pushed_authorization_request_endpoint: this sends the user to an external authorization server to complete the authorization request,
///    which should send the user back to UniMe after authenticating there with the right authorization code to retrieve the credentials.
#[tracing::instrument(skip_all, err)]
pub async fn handle_credential_offer(state: AppState, action: Action) -> Result<AppState, AppError> {
    if let Some(selected_offer) = listen::<CredentialOffersSelected>(action.clone()) {
        let credential_configuration_ids = selected_offer.credential_configuration_ids;

        info!(
            "Handling credential offer for {} credential configuration(s): {:?}",
            credential_configuration_ids.len(),
            credential_configuration_ids
        );

        let state_guard = state.core_utils.managers.lock().await;
        let stronghold_manager = state_guard
            .stronghold_manager
            .as_ref()
            .ok_or(MissingManagerError("stronghold"))?;

        let wallet = &state_guard
            .identity_manager
            .as_ref()
            .ok_or(MissingManagerError("identity"))?
            .wallet;

        let (credential_offer, logo_uri) = match state.core_utils.active_flow.clone() {
            Some(ActiveFlow::Oid4vciOffer {
                credential_offer,
                logo_uri,
                ..
            }) => (*credential_offer, logo_uri),
            _ => {
                return Err(AppError::FlowExpiredError(
                    "Missing active OID4VCI flow context".to_string(),
                ));
            }
        };

        // The credential offer contains the Credential Issuer Identifier.
        let credential_issuer = &credential_offer.credential_issuer;
        debug!("Credential issuer URL: {credential_issuer}");

        // Get the credential issuer metadata.
        let applied = load_verified_credential_issuer_metadata(credential_issuer, &state.x509_trust_anchors())
            .await
            .map_err(GetCredentialIssuerMetadataError)?;
        let metadata_signed = applied.signed;
        let credential_issuer_metadata = applied.metadata;
        let credential_issuer_url = credential_issuer.url();

        debug!("Credential issuer metadata: {credential_issuer_metadata:?}");

        // Get the credential issuer display.
        let display = credential_issuer_metadata
            .display
            .as_ref()
            .and_then(|display| display.first().cloned());

        debug!("Credential issuer display: {:?}", display);

        // Get the connection url from the credential issuer url host (or use the credential issuer url if it does not
        // contain a host).
        let connection_url = credential_issuer_url
            .host_str()
            .unwrap_or(credential_issuer_url.as_str());

        // Get the credential issuer name or use the credential issuer url.
        let issuer_name = display
            .map(|display| {
                let issuer_name = display["name"]
                    .as_str()
                    .map(ToString::to_string)
                    // TODO(ngdil): Remove this fallback.
                    .or_else(|| display["client_name"].as_str().map(ToString::to_string))
                    .unwrap_or(connection_url.to_string());
                issuer_name
            })
            .unwrap_or(connection_url.to_string());

        info!("Processing credential offer for issuer: {issuer_name} ({connection_url})");
        debug!("Credential configuration IDs: {:?}", credential_configuration_ids);

        let mut credential_configurations_supported =
            credential_issuer_metadata.credential_configurations_supported.clone();

        credential_configurations_supported.retain(|credential_configuration_id, _| {
            credential_configuration_ids.contains(credential_configuration_id)
        });

        match credential_offer.grants.clone() {
            Some(Grants {
                pre_authorized_code,
                authorization_code,
            }) => {
                // If the Credential Offer contains a pre-authorized code grant, then dispatch the `CodeReceived` action directly.
                if let Some(pre_authorized_code) = pre_authorized_code {
                    let tx_code_required = pre_authorized_code.tx_code.is_some();

                    info!("Handling Pre-Authorized code grant. Transaction code required: `{tx_code_required}`");

                    let tx_code = selected_offer.tx_code;

                    if tx_code_required && tx_code.is_none() {
                        return Err(AppError::InvalidInputError(
                            "tx_code is required but not provided".to_string(),
                        ));
                    }

                    let action = CodeReceived {
                        code: pre_authorized_code.pre_authorized_code.clone(),
                        is_pre_authorized: true,
                        is_interactive: false,
                        state: None,
                        tx_code,
                    };

                    drop(state_guard);
                    return send_token_request(
                        AppState {
                            core_utils: CoreUtils {
                                active_flow: Some(ActiveFlow::Oid4vciOffer {
                                    stage: Oid4vciStage::PreAuthorized,
                                    credential_offer: Box::new(credential_offer),
                                    logo_uri,
                                }),
                                ..state.core_utils
                            },
                            ..state
                        },
                        std::sync::Arc::new(action),
                    )
                    .await;
                // TODO the code below should be moved to separate reducer(s) that handle(s) the pushed authorization request and the authorization request.
                // Else, if the Credential Offer contains an authorization code grant, then initiate the authorization
                // request. First, A Pushed Authorization Request (PAR) is sent to the authorization server. Then, the
                // `opener` plugin is used to open the authorization endpoint in the system browser. The flow will
                // continue when UniMe receives the authorization code via during redirection back to the app from the
                // browser. The frontend will then dispatch the `CodeReceived` action which will continue the flow.
                } else if let Some(authorization_code) = authorization_code {
                    let specified_authorization_server = authorization_code.authorization_server.as_ref();
                    // Check that the specified authorization servers exist in the Credential Issuer Metadata's `authorization_servers` parameter.
                    if let Some(specified_authorization_server) = specified_authorization_server {
                        if !credential_issuer_metadata.authorization_servers.is_empty()
                            && !credential_issuer_metadata
                                .authorization_servers
                                .contains(specified_authorization_server)
                        {
                            return Err(AppError::UntrustedError(format!(
                                "The specified authorization server `{specified_authorization_server}` is not an accepted authorization server."
                            )));
                        }
                    }

                    let authorization_server_url = specified_authorization_server
                        .or_else(|| credential_issuer_metadata.authorization_servers.first())
                        .cloned()
                        // Fall back to credential issuer url if no authorization server is specified.
                        .unwrap_or(credential_issuer_url);

                    // Generate a random 128-byte code verifier (must be between 43 and 128 bytes)
                    let code_verifier = pkce::code_verifier(128);
                    // Generate an encrypted code challenge accordingly
                    let code_challenge = pkce::code_challenge(&code_verifier);

                    let authorization_details = authorization_details(
                        credential_configurations_supported.keys(),
                        credential_issuer,
                        &credential_issuer_metadata,
                    );

                    let wallet_state = Uuid::new_v4().to_string();

                    // Get the authorization server metadata.
                    let authorization_server_metadata = get_authorization_server_metadata(&authorization_server_url)
                        .await
                        .map_err(GetAuthorizationServerMetadataError)?;

                    if let Some(interactive_authorization_endpoint) =
                        &authorization_server_metadata.interactive_authorization_endpoint
                    {
                        refuse_presentation_to_unverified_issuer(state.core_utils.pending_connection_data.as_ref())?;
                        // The authorization server was taken from this metadata.
                        refuse_presentation_without_signed_metadata(
                            state.core_utils.pending_connection_data.as_ref(),
                            metadata_signed,
                        )?;

                        let iae_response = wallet
                            .send_interactive_authorization_request(
                                interactive_authorization_endpoint.clone(),
                                UNIME_CLIENT_ID,
                                Some(UNIME_REDIRECT_URI.parse().unwrap()),
                                Some(wallet_state.clone()),
                                (!authorization_details.is_empty()).then_some(authorization_details),
                                Some(
                                    authorization_code
                                        .issuer_state
                                        .ok_or(AppError::Error(
                                            "Authorization Code Grant must contain an issuer state".to_string(),
                                        ))?
                                        .clone(),
                                ),
                                vec![InteractionType::OpenId4VpPresentation],
                                Some(code_challenge),
                                Some(CodeChallengeMethod::S256),
                            )
                            .await
                            .map_err(|err| {
                                AppError::Error(format!("Failed to get interactive authorization response: {}", err))
                            })?;

                        debug!(
                             "interactive authorization response received (auth_session_present={}, openid4vp_request_present={})",
                             iae_response.auth_session.is_some(),
                             iae_response.openid4vp_request.is_some()
                         );

                        let openid4vp_request_value = iae_response.openid4vp_request.clone().ok_or(AppError::Error(
                            "Interactive authorization response is missing `openid4vp_request`".to_string(),
                        ))?;

                        let oid4vp_authorization_request: AuthorizationRequest<Object<OID4VP>> =
                            serde_json::from_value(openid4vp_request_value)
                                .map_err(|e| AppError::Error(format!("Failed to parse openid4vp_request: {e}")))?;

                        let auth_session = iae_response.auth_session.clone();

                        let verifiable_credentials =
                            stronghold_manager.values().map_err(StrongholdValuesError)?.unwrap();

                        debug!(
                            "loaded {} verifiable credentials from stronghold",
                            verifiable_credentials.len()
                        );

                        let dcql_query = &oid4vp_authorization_request.body.extension.dcql_query;

                        let connection = state.core_utils.pending_connection_data.as_ref().and_then(|pending| {
                            // An unverified issuer is refused a presentation, so its connection is not looked up (ADR 0005).
                            pending.client_metadata.verified_identity()?;
                            state.connections.find(&pending.client_metadata)
                        });
                        let requested_credentials = with_last_shared(
                            match_credential_queries(dcql_query, &verifiable_credentials),
                            connection,
                        );

                        debug!(
                            "Credentials matching interactive OID4VP request: {}",
                            summarize_requested_credentials(&requested_credentials)
                        );
                        crate::log_payload!("Requested credentials: {requested_credentials:?}");

                        // TODO: this is kinda duplicate, we should probably refactor to pass on the ClientMetadata retrieved in fn `accept_connection` to avoid re-fetching it here, but for now this works.
                        let ClientMetadata {
                            client_name,
                            logo_uri,
                            connection_url,
                            ..
                        } = get_oid4vp_client_metadata(&oid4vp_authorization_request).await?;

                        info!("Interactive OID4VP client metadata: client_name={client_name:?}, logo_uri={logo_uri:?}");

                        if let Some(logo_uri_str) = logo_uri.clone() {
                            download_logo(&logo_uri_str).await;
                        } else {
                            debug!("No logo URI found for interactive OID4VP client");
                        }

                        ensure_shareable(&requested_credentials)?;
                        drop(state_guard);

                        return Ok(AppState {
                            core_utils: CoreUtils {
                                active_flow: Some(ActiveFlow::Oid4vciOffer {
                                    stage: Oid4vciStage::InteractiveAuthorization {
                                        code_verifier: code_verifier.clone(),
                                        wallet_state: wallet_state.clone(),
                                        authorization_request: oid4vp_authorization_request.clone().into(),
                                        auth_session: auth_session.clone(),
                                        interactive_authorization_endpoint: interactive_authorization_endpoint.clone(),
                                    },
                                    credential_offer: Box::new(credential_offer),
                                    logo_uri: logo_uri.clone(),
                                }),
                                ..state.core_utils
                            },
                            current_user_prompt: Some(CurrentUserPrompt::ShareCredentials {
                                client_name,
                                logo_uri,
                                connection_url: Some(connection_url),
                                domain_validation: None,
                                requested_credentials,
                                is_interactive: true,
                            }),
                            ..state
                        });
                    } else {
                        let par_response = wallet
                            .get_pushed_authorization_response(
                                authorization_server_metadata
                                    .pushed_authorization_request_endpoint
                                    .ok_or(AppError::Error(
                                        "Authorization Server does not have a pushed authorization request endpoint"
                                            .to_string(),
                                    ))?
                                    .clone(),
                                UNIME_CLIENT_ID,
                                UNIME_REDIRECT_URI.parse().unwrap(),
                                wallet_state.clone(),
                                (!authorization_details.is_empty()).then_some(authorization_details),
                                authorization_code
                                    .issuer_state
                                    .ok_or(AppError::Error(
                                        "Authorization Code Grant must contain an issuer state".to_string(),
                                    ))?
                                    .clone(),
                                Some(code_challenge),
                                Some(CodeChallengeMethod::S256),
                            )
                            .await
                            .map_err(|err| {
                                AppError::Error(format!("Failed to get pushed authorization response: {}", err))
                            })?;

                        info!("Received pushed authorization response");
                        crate::log_payload!("Pushed authorization response: {par_response:?}");

                        let mut authorization_endpoint = authorization_server_metadata
                            .authorization_endpoint
                            .ok_or(AppError::Error(
                                "Authorization Server does not have an authorization endpoint".to_string(),
                            ))?
                            .clone();

                        authorization_endpoint
                            .query_pairs_mut()
                            .append_pair("client_id", UNIME_CLIENT_ID)
                            .append_pair("request_uri", &par_response.request_uri.to_string());

                        crate::log_payload!("Authorization URL: {authorization_endpoint}");
                        open_authorization_endpoint(state.core_utils.app_handle.as_ref(), authorization_endpoint)?;

                        drop(state_guard);
                        return Ok(AppState {
                            core_utils: CoreUtils {
                                active_flow: Some(ActiveFlow::Oid4vciOffer {
                                    stage: Oid4vciStage::AuthorizationCode {
                                        code_verifier: code_verifier.clone(),
                                        wallet_state: wallet_state.clone(),
                                    },
                                    credential_offer: Box::new(credential_offer),
                                    logo_uri,
                                }),
                                ..state.core_utils
                            },
                            ..state
                        });
                    }
                } else {
                    return Err(AppError::UnsupportedError(
                        "Credential offer does not contain a supported grant".to_string(),
                    ));
                }
            }
            None => {
                return Err(AppError::UnsupportedError(
                    "Credential offer does not contain a supported grant".to_string(),
                ));
            }
        }
    }

    Ok(state)
}

/// Debug builds only: with `UNIME_DEV_NO_BROWSER=true`, the authorization endpoint is not opened in the system browser. An
/// automated test then logs in itself, with the URL from the `log_payload!` line (`LOG_FULL_PAYLOADS=true`), and sends
/// the code back as the `unime://callback` deep link would (`docs/debugging.md`).
const NO_BROWSER: &str = "UNIME_DEV_NO_BROWSER";

/// Opens the authorization endpoint in the system browser, unless `UNIME_DEV_NO_BROWSER` is set in a debug build.
fn open_authorization_endpoint(
    app_handle: Option<&tauri::AppHandle<crate::command::Runtime>>,
    authorization_endpoint: url::Url,
) -> Result<(), AppError> {
    if crate::logging::debug_flag(NO_BROWSER) {
        warn!(
            "Not opening authorization endpoint `{}` in browser: `{NO_BROWSER}` is set",
            url_without_query(&authorization_endpoint)
        );
        return Ok(());
    }
    info!(
        "Opening authorization endpoint `{}` in browser",
        url_without_query(&authorization_endpoint)
    );
    app_handle
        .ok_or(AppError::Error("Tauri app handle is not available".to_string()))?
        .opener()
        .open_url(authorization_endpoint, None::<&str>)
        .map_err(|err| AppError::BrowserUnavailableError(format!("Failed to open URL in browser: {err}")))
}

/// The `authorization_details` of the Authorization Request: one `openid_credential` object per offered credential
/// configuration. When the Issuer metadata names `authorization_servers`, each has `locations` set to the Credential
/// Issuer Identifier, as received in the offer: "If the Credential Issuer metadata contains an authorization_servers
/// parameter, the authorization detail's locations common data field MUST be set to the Credential Issuer Identifier
/// value" (OpenID4VCI 1.0, Section 5.1.1).
fn authorization_details<'a>(
    credential_configuration_ids: impl IntoIterator<Item = &'a String>,
    credential_issuer: &CredentialIssuerIdentifier,
    credential_issuer_metadata: &CredentialIssuerMetadata,
) -> Vec<AuthorizationDetailsObject> {
    let locations =
        (!credential_issuer_metadata.authorization_servers.is_empty()).then(|| vec![credential_issuer.clone()]);
    credential_configuration_ids
        .into_iter()
        .map(|credential_configuration_id| AuthorizationDetailsObject {
            r#type: OpenidCredential::Type,
            locations: locations.clone(),
            credential_configuration_id: credential_configuration_id.clone(),
            credential_identifiers: None,
            // Note: Technically, the Wallet can make use of the `claims` parameter to communicate
            // to the Authorization Server that it requires certain claims to be included in the to
            // be issued credential (see https://openid.net/specs/openid-4-verifiable-credential-issuance-1_0.html#appendix-B.1-3.2).
            // However, in practice at this point, it is unlikely that there are any Authorization
            // Servers that support this. Since larger PAR requests (that inlcude the `claims`
            // property) may trigger undefined server-side behaviour we choose to omit the `claims`
            // property for now until there is a clear use case and support for it.
            // In general, the actual use case of the `mandatory` property in the VCI metadata is
            // questioned as can be observed in this (inactive) issue: https://github.com/openid/OpenID4VCI/issues/433
            claims: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(credential_issuer: &str, authorization_servers: &[&str]) -> CredentialIssuerMetadata {
        serde_json::from_value(serde_json::json!({
            "credential_issuer": credential_issuer,
            "authorization_servers": authorization_servers,
            "credential_endpoint": format!("{credential_issuer}/credential"),
            "credential_configurations_supported": {},
        }))
        .unwrap()
    }

    #[test]
    fn locations_name_the_credential_issuer_as_received_when_the_metadata_names_authorization_servers() {
        let ids = ["cfg-1".to_string(), "cfg-2".to_string()];
        // Without a path, so a URL would be written with a slash the identifier does not have.
        let issuer: CredentialIssuerIdentifier = "https://issuer.example".parse().unwrap();

        let details = authorization_details(
            &ids,
            &issuer,
            &metadata("https://issuer.example", &["https://as.example"]),
        );

        assert_eq!(details.len(), 2);
        for detail in &details {
            assert_eq!(detail.locations, Some(vec![issuer.clone()]));
        }
        assert_eq!(
            serde_json::to_value(&details[0]).unwrap()["locations"],
            serde_json::json!(["https://issuer.example"])
        );
    }

    #[test]
    fn no_locations_when_the_credential_issuer_is_its_own_authorization_server() {
        let ids = ["cfg-1".to_string()];
        let issuer: CredentialIssuerIdentifier = "https://issuer.example".parse().unwrap();

        let details = authorization_details(&ids, &issuer, &metadata("https://issuer.example", &[]));

        assert_eq!(details[0].locations, None);
        assert_eq!(details[0].credential_configuration_id, "cfg-1");
    }

    #[test]
    fn opens_browser_unless_no_browser_is_set() {
        let url: url::Url = "https://as.example.com/authorize?client_id=unime&request_uri=urn:x"
            .parse()
            .unwrap();

        // Without the switch, the browser is needed: here there is no app handle to open it with.
        std::env::remove_var(NO_BROWSER);
        assert!(matches!(
            open_authorization_endpoint(None, url.clone()),
            Err(AppError::Error(message)) if message == "Tauri app handle is not available"
        ));

        // With it, nothing is opened, and nothing is needed to open it; a release build ignores it.
        std::env::set_var(NO_BROWSER, "true");
        let skipped = open_authorization_endpoint(None, url.clone());
        std::env::set_var(NO_BROWSER, "false");
        let off = open_authorization_endpoint(None, url);
        std::env::remove_var(NO_BROWSER);

        assert_eq!(skipped.is_ok(), cfg!(debug_assertions));
        assert!(off.is_err());
    }
}
