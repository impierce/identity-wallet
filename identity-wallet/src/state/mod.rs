pub mod actions;
pub mod common;
pub mod connections;
pub mod core_utils;
pub mod credentials;
pub mod dev_mode;
pub mod did;
pub mod interaction_result;
pub mod profile_settings;
pub mod qr_code;
pub mod search;
pub mod trust_list;
pub mod user_journey;
pub mod user_prompt;
pub mod verified_data;

use self::search::SearchResults;
use self::{
    actions::Action, core_utils::CoreUtils, dev_mode::DevMode, profile_settings::ProfileSettings,
    user_prompt::CurrentUserPrompt,
};
use crate::state::core_utils::history_event::HistoryEvent;
use crate::state::credentials::DisplayCredential;
use crate::state::interaction_result::InteractionResult;
use crate::{error::AppError, state::connections::Connections};

use derivative::Derivative;
use downcast_rs::{impl_downcast, DowncastSync};
use dyn_clone::DynClone;
use futures::Future;
use identity_kit::jose::JwsAlgorithm;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::{collections::VecDeque, pin::Pin};
use trust_list::TrustLists;
use ts_rs::TS;
use verified_data::VerifiedData;

// TODO: usually in traditional OAuth2/OIDC apps the client_id is provided by the authorization server
// when registering the app. For now we are hardcoding it here, but in the future we should provide a way to configure it.
// See: https://github.com/openid/OpenID4VCI/issues/94
pub const UNIME_CLIENT_ID: &str = "unime";

// This is the custom URI scheme that the app will use to receive the authorization code from the authorization server.
pub const UNIME_REDIRECT_URI: &str = "unime://callback";

// The AppState is the main state of the application shared between the backend and the frontend.
// We have structured the state and its operations following the redux pattern.
// To safeguard this pattern we have introduced the FeatTrait, ActionTrait and a macro_rule for the Reducers.
// All fields in the AppState have to implement the FeatTrait.
// This is to ensure that the state is serializable/deserializable and cloneable among other things.
// All actions have to implement the ActionTrait.
// This ensures that all actions have at least one reducer, implement a debug method,
//  and are downcastable (necessary when receiving the action from the frontend)
// The reducers are paired with the actions using our macro_rule.
// This ensures that all reducers have the same signature and therefore follow the redux pattern and our error handling.
// All the above goes for extensions (values) which are added to the extensions field.

/// A macro to wrap a reducer function in a Box and a Pin.
/// It checks the reducers for its signature,
///  as it should comply with our standard for reducers.
#[macro_export]
macro_rules! reducer {
    ($reducer:expr) => {
        Box::new(move |app_state, action| Box::pin(async move { $reducer(app_state, action).await }))
    };
}

/// A reducer is a function that takes the current state and an action and returns the new state.
pub type Reducer<'a> =
    Box<dyn Fn(AppState, Action) -> Pin<Box<dyn Future<Output = Result<AppState, AppError>> + Send>> + Send>;

/// Trait which each field of the appstate has to implement.
/// Some fields are simple values and not structs, so they don't need to implement this trait.
#[typetag::serde(tag = "feat_state_type")]
pub trait FeatTrait: Send + Sync + std::fmt::Debug + DynClone + DowncastSync {}
dyn_clone::clone_trait_object!(FeatTrait);
impl_downcast!(sync FeatTrait);

/// The container for the application state, simplifying the code to only need one mutex.
#[derive(Default, Debug)]
pub struct AppStateContainer(pub tokio::sync::Mutex<AppState>);

impl AppStateContainer {
    pub async fn insert_extension(self, key: &str, extension: Box<dyn FeatTrait>) -> Self {
        self.0.lock().await.extensions.insert(key.to_string(), extension);
        self
    }
}

pub const SUPPORTED_SIGNING_ALGORITHMS: &[JwsAlgorithm] = &[JwsAlgorithm::EdDSA, JwsAlgorithm::ES256];
pub const SUPPORTED_DID_METHODS: &[&str] = &["did:jwk", "did:key"];
pub const APP_STATE_VERSION: u32 = 2;

/// The inner state of the application managed by Tauri. When the state is serialized in order to be sent to the
/// frontend, the `core_utils` field (including managers and active flow context) is skipped.
#[derive(Serialize, Deserialize, Derivative, TS, Clone)]
#[derivative(Debug, Default)]
#[ts(export)]
#[serde(default)]
pub struct AppState {
    /// The version of the serialized state. A new state is of the current version, so that it is not migrated when it
    /// is loaded; a state file without the field is of version 0 (see `persistence::load_state`).
    #[derivative(Default(value = "APP_STATE_VERSION"))]
    pub version: u32,
    // TODO: improve this field to include all active dids, right now it has to be derived from the preferred key type which did is actually stored here for did:key and did:jwk. An improvement could look like: #[ts(type = "Map<[string, string], string>")] \n pub dids: HashMap<(String, Algorithm), String>.
    pub dids: HashMap<String, String>,
    pub connections: Connections,
    pub credentials: Vec<DisplayCredential>,
    pub trust_lists: TrustLists,
    /// The CA certificates, in PEM, that X.509 identities are verified against (ADR 0004). None by default.
    pub trust_anchors: Vec<String>,
    pub search_results: SearchResults,
    /// This field contains utils needed for the backend to perform its tasks.
    #[serde(skip)]
    pub core_utils: CoreUtils,
    pub profile_settings: ProfileSettings,
    /// User prompts are a way for the backend to communicate a desired/required user interaction to the frontend.
    pub current_user_prompt: Option<CurrentUserPrompt>,
    /// Here user_journeys can be loaded from json_files or strings, to give the user a guided experience.
    #[ts(type = "any | null")]
    pub user_journey: Option<serde_json::Value>,
    #[ts(type = "Array<string>")]
    pub debug_messages: VecDeque<String>,
    pub history: Vec<HistoryEvent>,
    pub verified_data: VerifiedData,
    /// Extensions will bring along their own redux compliant code, in the unime folder.
    #[ts(skip)]
    pub extensions: std::collections::HashMap<String, Box<dyn FeatTrait>>,
    pub show_dev_mode_setting: bool,
    pub is_unlocked: bool,
    pub dev_mode: DevMode,
    /// The outcome of the last issuance or presentation, shown in the result pop-up until dismissed. Cleared when the
    /// state is loaded from disk.
    pub interaction_result: Option<InteractionResult>,
}

impl AppState {
    /// The CA certificates, in PEM, that X.509 identities are verified against: [`Self::trust_anchors`], and in a debug
    /// build also those of the file `UNIME_TRUST_ANCHORS` names ([`crate::x509::debug_trust_anchors`]), which are never
    /// stored.
    pub fn x509_trust_anchors(&self) -> Vec<String> {
        #[allow(unused_mut)]
        let mut trust_anchors = self.trust_anchors.clone();
        #[cfg(debug_assertions)]
        trust_anchors.extend(crate::x509::debug_trust_anchors::get().iter().cloned());
        trust_anchors
    }

    pub fn insert_extension(mut self, key: &str, extension: Box<dyn FeatTrait>) -> Self {
        self.extensions.insert(key.to_string(), extension);
        self
    }
}
