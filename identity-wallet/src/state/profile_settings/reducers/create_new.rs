use crate::{
    error::AppError::{self, *},
    http_client::get_openid4vc_http_client,
    state::{
        actions::{listen, Action},
        core_utils::IdentityManager,
        profile_settings::{actions::create_new::CreateNew, Profile, ProfileSettings},
        trust_list::{TrustList, TrustLists},
        user_prompt::CurrentUserPrompt,
        AppState, SUPPORTED_DID_METHODS, SUPPORTED_SIGNING_ALGORITHMS,
    },
    stronghold::StrongholdManager,
    subject::subject,
};

use identity_kit::jose::JwsAlgorithm;
use log::{debug, info};
use oid4vc_core::Subject as _;
use oid4vc_manager::ProviderManager;
use oid4vci::Wallet;
use std::sync::Arc;

/// Creates a new profile, produces (deterministic) DIDs and redirects to the main page.
#[tracing::instrument(skip_all, err)]
pub async fn create_identity(state: AppState, action: Action) -> Result<AppState, AppError> {
    if let Some(CreateNew {
        name,
        picture,
        theme,
        biometrics_enabled,
        ..
    }) = listen::<CreateNew>(action)
    {
        info!("Creating new identity profile");
        crate::log_payload!("Profile name: {name}");
        let mut state_guard = state.core_utils.managers.lock().await;
        let stronghold_manager = state_guard
            .stronghold_manager
            .as_ref()
            .ok_or(MissingManagerError("stronghold"))?;

        let subject = subject(stronghold_manager.clone())
            .await
            .map_err(StrongholdLoadingError)?;

        let provider_manager = ProviderManager::new(
            subject.clone(),
            Vec::from(SUPPORTED_DID_METHODS),
            Vec::from(SUPPORTED_SIGNING_ALGORITHMS),
        )
        .map_err(OID4VCProviderManagerError)?
        .with_http_client(get_openid4vc_http_client());
        let wallet: Wallet = Wallet::new(
            subject.clone(),
            Vec::from(SUPPORTED_DID_METHODS),
            Vec::from(SUPPORTED_SIGNING_ALGORITHMS),
        )
        .map_err(OID4VCWalletError)?
        .with_http_client(get_openid4vc_http_client());

        let mut dids = state.dids;

        let did_jwk = subject
            // TODO: make distinction between keys using the same DID Method but different algorithms.
            .identifier("did:jwk", JwsAlgorithm::EdDSA)
            .await
            .map_err(|e| Error(e.to_string()))?;
        debug!("Generated identifier did:jwk: {did_jwk}");
        dids.insert("did:jwk".to_string(), did_jwk);

        let did_key = subject
            // TODO: make distinction between keys using the same DID Method but different algorithms.
            .identifier("did:key", JwsAlgorithm::EdDSA)
            .await
            .map_err(|e| Error(e.to_string()))?;
        debug!("Generated identifier did:key: {did_key}");
        dids.insert("did:key".to_string(), did_key);

        let profile_settings = ProfileSettings {
            profile: Some(Profile {
                name,
                picture: Some(picture),
                theme,
            }),
            biometrics_enabled,
            ..state.profile_settings
        };

        state_guard.identity_manager.replace(IdentityManager {
            subject,
            provider_manager,
            wallet,
        });

        // Import default trust list
        let default_trust_list: TrustList =
            serde_json::from_str(include_str!("../../../../resources/default_trust_list.json"))?;

        let trust_lists = TrustLists(vec![default_trust_list]);

        drop(state_guard);
        info!("Identity created successfully");
        return Ok(AppState {
            dids,
            profile_settings,
            current_user_prompt: Some(CurrentUserPrompt::Redirect {
                target: "me".to_string(),
            }),
            trust_lists,
            ..state
        });
    }

    Ok(state)
}

#[tracing::instrument(skip_all, err)]
pub async fn initialize_stronghold(state: AppState, action: Action) -> Result<AppState, AppError> {
    if let Some(password) = listen::<CreateNew>(action).map(|payload| payload.password) {
        state
            .core_utils
            .managers
            .lock()
            .await
            .stronghold_manager
            .replace(Arc::new(
                StrongholdManager::create(&password).map_err(StrongholdCreationError)?,
            ));

        info!("Stronghold vault initialized successfully");
        return Ok(state);
    }

    Ok(state)
}
