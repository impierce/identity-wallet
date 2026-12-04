use super::{AppState, Reducer};

use downcast_rs::{impl_downcast, DowncastSync};
use futures::future::BoxFuture;
use std::sync::Arc;
use std::time::Duration;

/// How long `handle_action` waits for an action unless the action sets its own `ActionTrait::time_limit`. An estimated
/// guess; can be adjusted in case lower or higher limits are desired.
pub const DEFAULT_ACTION_TIME_LIMIT: Duration = Duration::from_secs(10);

/// A redux-like Action that the backend knows how to handle (reduce), with an optional payload
/// See https://redux.js.org/tutorials/fundamentals/part-3-state-actions-reducers
/// For the type string, we're using ngrx style: "\[Feature\] Action name" (see https://ngrx.io/guide/store/actions)
pub type Action = Arc<dyn ActionTrait>;

/// A trait that all Actions must implement.
#[typetag::serde(tag = "type", content = "payload")]
pub trait ActionTrait: Send + std::fmt::Debug + DowncastSync {
    /// Returns the reducers that should be called when this action is dispatched.
    fn reducers<'a>(&self) -> Vec<Reducer<'a>>;

    /// Slow work that does not need the state lock, such as network requests. `main_exec` calls this while it holds the
    /// lock, releases the lock while the returned future runs, and then reduces the action the future yields in place of
    /// this one. Other actions are reduced meanwhile, so reducers must not assume the state is still the one given here.
    /// `None`, the default, reduces this action as it is.
    fn prepare(&self, _state: &AppState) -> Option<BoxFuture<'static, Action>> {
        None
    }

    /// Whether this action is the user's answer to the request on screen: accepting a connection, sharing
    /// credentials, accepting an offer. `main_exec` refuses such an answer when another request has taken the place
    /// of the one it was given to. `false`, the default, for every other action.
    fn answers_request(&self) -> bool {
        false
    }

    /// How long `handle_action` waits for this action, `prepare` included, before it gives up on it and reports a
    /// timeout to the user. Actions that may take longer, such as ones whose `prepare` waits on slow remote parties,
    /// raise it.
    fn time_limit(&self) -> Duration {
        DEFAULT_ACTION_TIME_LIMIT
    }
}
impl_downcast!(sync ActionTrait);

/// Downcast an Action to a specific type, if possible.
pub fn listen<T: ActionTrait + Clone>(action: Action) -> Option<T> {
    action.downcast_arc::<T>().ok().map(|action| (*action).clone())
}

#[allow(clippy::empty_line_after_doc_comments)]
/// Below is an example of how to add an action to the app
///
/// Example:
/// ```
/// use crate::identity_wallet::state::actions::{Action, ActionTrait, listen};
/// use crate::identity_wallet::reducer;
/// use crate::identity_wallet::state::Reducer;
/// use crate::identity_wallet::state::AppState;
/// use crate::identity_wallet::error::AppError;
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Debug, Serialize, Deserialize, Clone)]
/// pub struct TestExampleAction {
///     example_field: String,
///     example_field_2: bool,
/// }
///
/// #[typetag::serde(name = "[Example] Example Action")]
/// impl ActionTrait for TestExampleAction {
///     fn reducers<'a>(&self) -> Vec<Reducer<'a>> {
///         vec![reducer!(test_example_reducer)]
///     }
/// }
///
/// pub async fn test_example_reducer(state: AppState, action: Action) -> Result<AppState, AppError> {
///     if let Some(test_example_action) = listen::<TestExampleAction>(action) {
///         // Reducer logic goes here
///         return Ok(AppState {
///             // Add changes to the state here
///             ..state
///         });
///     }
///
///     Ok(state)
/// }
/// ```

// TODO: remove this once we have a better way to export the TS types.
mod bindings {

    use serde::{Deserialize, Serialize};
    use ts_rs::TS;

    use crate::state::{
        common::actions::{
            cancel_user_flow::CancelUserFlow, check_password::CheckPassword, unlock_storage::UnlockStorage,
        },
        connections::actions::delete_connection::DeleteConnection,
        credentials::actions::{
            authorization_code_received::CodeReceived, credential_offers_selected::CredentialOffersSelected,
            credentials_selected::CredentialsSelected, delete_credential::DeleteCredential,
            refresh_credential_ecosystems::RefreshCredentialEcosystems,
            refresh_credential_status::RefreshCredentialStatus, self_issue_credential::SelfIssueCredential,
            share_to_linkedin::ShareToLinkedIn, update_credential_metadata::UpdateCredentialMetadata,
        },
        dev_mode::actions::{dev_profile::DevProfile, show_setting::ShowDevModeSetting},
        did::actions::{set_preferred_keytype::SetPreferredKeyType, set_preferred_method::SetPreferredDidMethod},
        profile_settings::actions::{
            create_new::CreateNew, enable_biometrics::EnableBiometrics, set_locale::SetLocale,
            update_profile_settings::UpdateProfileSettings, update_sorting_preference::UpdateSortingPreference,
        },
        qr_code::actions::qrcode_scanned::QrCodeScanned,
        search::actions::{
            add_recent_search::AddRecentSearch, delete_recent_search::DeleteRecentSearch, search_query::SearchQuery,
        },
        trust_list::actions::{
            add_trust_list::AddTrustList, add_trust_list_entry::AddTrustListEntry, delete_trust_list::DeleteTrustList,
            delete_trust_list_entry::DeleteTrustListEntry, edit_trust_list::EditTrustList,
            edit_trust_list_entry::EditTrustListEntry, toggle_trust_list_entry::ToggleTrustListEntry,
        },
        verified_data::actions::{RedeemCode, SendVerificationEmail, ServiceHealthCheck},
    };

    #[allow(dead_code)]
    #[derive(Serialize, Deserialize, TS)]
    #[serde(tag = "type")]
    #[ts(export, export_to = "bindings/actions/Action.ts")]
    enum Action {
        #[serde(rename = "[App] Get state")]
        GetState,
        #[serde(rename = "[Storage] Unlock")]
        UnlockStorage { payload: UnlockStorage },
        #[serde(rename = "[App] Reset")]
        Reset,
        #[serde(rename = "[DID] Create new")]
        CreateNew { payload: CreateNew },
        #[serde(rename = "[Settings] Set locale")]
        SetLocale { payload: SetLocale },
        #[serde(rename = "[Settings] Update profile")]
        UpdateProfileSettings { payload: UpdateProfileSettings },
        #[serde(rename = "[QR Code] Scanned")]
        QrCodeScanned { payload: QrCodeScanned },
        #[serde(rename = "[Authenticate] Connection accepted")]
        ConnectionAccepted,
        #[serde(rename = "[Connection] Delete")]
        DeleteConnection { payload: DeleteConnection },
        #[serde(rename = "[User Flow] Cancel")]
        CancelUserFlow {
            #[ts(optional)]
            payload: Option<CancelUserFlow>,
        },
        #[serde(rename = "[DEV] Show DEV mode setting")]
        ShowDevModeSetting { payload: ShowDevModeSetting },
        #[serde(rename = "[DEV] Load DEV profile")]
        LoadDevProfile { payload: DevProfile },
        #[serde(rename = "[DEV] Toggle DEV mode")]
        ToggleDevMode,
        #[serde(rename = "[DEV] Clear debug log")]
        ClearDebugLog,
        #[serde(rename = "[Authenticate] Credentials selected")]
        CredentialsSelected { payload: CredentialsSelected },
        #[serde(rename = "[Interaction Result] Dismiss")]
        DismissInteractionResult,
        #[serde(rename = "[Interaction Result] Continue")]
        ContinueToVerifier,
        #[serde(rename = "[Credential Offer] Selected")]
        CredentialOffersSelected { payload: CredentialOffersSelected },
        #[serde(rename = "[Credential Offer] Code received")]
        CodeReceived { payload: CodeReceived },
        #[serde(rename = "[Credential Metadata] Update")]
        UpdateCredentialMetadata { payload: UpdateCredentialMetadata },
        #[serde(rename = "[Credential] Delete")]
        DeleteCredential { payload: DeleteCredential },
        #[serde(rename = "[Credential] Refresh status")]
        RefreshCredentialStatus { payload: RefreshCredentialStatus },
        #[serde(rename = "[Credential] Refresh ecosystems")]
        RefreshCredentialEcosystems { payload: RefreshCredentialEcosystems },
        #[serde(rename = "[Credential] Refresh all statuses")]
        RefreshAllCredentialStatuses,
        #[serde(rename = "[User Journey] Cancel")]
        CancelUserJourney,
        #[serde(rename = "[Settings] Update sorting preference")]
        UpdateSortingPreference { payload: UpdateSortingPreference },
        #[serde(rename = "[Search] Query")]
        SearchQuery { payload: SearchQuery },
        #[serde(rename = "[Search] Add recent")]
        AddRecentSearch { payload: AddRecentSearch },
        #[serde(rename = "[Search] Delete recent")]
        DeleteRecentSearch { payload: DeleteRecentSearch },
        #[serde(rename = "[DID] Set preferred method")]
        SetPreferredDidMethod { payload: SetPreferredDidMethod },
        #[serde(rename = "[Keys] Set preferred key type")]
        SetPreferredKeyType { payload: SetPreferredKeyType },
        #[serde(rename = "[Trust List] Add entry")]
        AddTrustListEntry { payload: AddTrustListEntry },
        #[serde(rename = "[Trust List] Edit entry")]
        EditTrustListEntry { payload: EditTrustListEntry },
        #[serde(rename = "[Trust List] Delete entry")]
        DeleteTrustListEntry { payload: DeleteTrustListEntry },
        #[serde(rename = "[Trust List] Toggle entry")]
        ToggleTrustListEntry { payload: ToggleTrustListEntry },
        #[serde(rename = "[Trust Lists] Add")]
        TrustListsAdd { payload: AddTrustList },
        #[serde(rename = "[Trust Lists] Edit")]
        TrustListsEdit { payload: EditTrustList },
        #[serde(rename = "[Trust Lists] Delete")]
        TrustListsDelete { payload: DeleteTrustList },
        #[serde(rename = "[Biometrics] Enable")]
        EnableBiometrics { payload: EnableBiometrics },
        #[serde(rename = "[Storage] Check password")]
        CheckPassword { payload: CheckPassword },
        #[serde(rename = "[Verified Data] Check service health")]
        ServiceHealthCheck { payload: ServiceHealthCheck },
        #[serde(rename = "[Verified Data] Send verification email")]
        SendVerificationEmail { payload: SendVerificationEmail },
        #[serde(rename = "[Verified Data] Redeem code")]
        RedeemCode { payload: RedeemCode },
        #[serde(rename = "[Verified Data] Reset email verification")]
        ResetEmailVerification,
        #[serde(rename = "[Credential] Self Issue")]
        SelfIssueCredential { payload: SelfIssueCredential },
        #[serde(rename = "[Credential] Share to LinkedIn")]
        ShareToLinkedIn { payload: ShareToLinkedIn },
    }
}
