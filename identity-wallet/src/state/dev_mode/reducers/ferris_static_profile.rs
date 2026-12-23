use crate::identity::{ConnectionKey, Identity, Proof, ProofMethod};
use crate::{
    error::AppError::{self, *},
    http_client::get_openid4vc_http_client,
    persistence::{hash, ASSETS_DIR},
    state::{
        connections::{Connection, Connections, EcosystemsCheck},
        core_utils::{
            history_event::{EventType, HistoryCredential, HistoryEvent},
            IdentityManager,
        },
        credentials::{CredentialMetadata, DisplayCredential, VerifiableCredentialRecord},
        dev_mode::DevMode,
        did::{
            validate_domain_linkage::{ValidationResult, ValidationStatus},
            validate_linked_verifiable_presentations::LinkedVerifiableCredentialData,
        },
        profile_settings::{AppTheme, CredentialSortMethod, Profile},
        trust_list::TrustList,
        user_prompt::{CurrentUserPrompt, EcosystemProfile, Member},
        AppState, SUPPORTED_DID_METHODS, SUPPORTED_SIGNING_ALGORITHMS,
    },
    stronghold::StrongholdManager,
    subject::subject,
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use identity_kit::jose::JwsAlgorithm;
use lazy_static::lazy_static;
use log::info;
use oid4vc_core::Subject;
use oid4vc_manager::ProviderManager;
use oid4vci::{credential_format_profiles::CredentialFormats, Wallet};
use serde_json::json;
use std::{collections::HashMap, fs::File, io::Write, sync::Arc};

lazy_static! {
    pub static ref PERSONAL_INFORMATION: VerifiableCredentialRecord = {
        let mut record = VerifiableCredentialRecord::try_new(
            CredentialFormats::VcSdJwt(()),
            json!("eyJ0eXAiOiJ2YytzZC1qd3QiLCJhbGciOiJFZERTQSIsImtpZCI6ImRpZDprZXk6ejZNa2lkeHV3NG1tYXlRVXJndTRhbnVoS1A4blR3ZDlLTndrcG5RYUdoMnl5azJDI3o2TWtpZHh1dzRtbWF5UVVyZ3U0YW51aEtQOG5Ud2Q5S053a3BuUWFHaDJ5eWsyQyJ9.eyJAY29udGV4dCI6WyJodHRwczovL3d3dy53My5vcmcvbnMvY3JlZGVudGlhbHMvdjIiLCJodHRwczovL3d3dy53My5vcmcvbnMvY3JlZGVudGlhbHMvZXhhbXBsZXMvdjIiXSwidHlwZSI6WyJWZXJpZmlhYmxlQ3JlZGVudGlhbCIsIlBlcnNvbmFsSW5mb3JtYXRpb24iXSwiaXNzdWVyIjoiaHR0cDovLzE5Mi4xNjguMS4xMjc6OTA5MC8iLCJ2YWxpZEZyb20iOiIyMDIyLTAxLTAxVDAwOjAwOjAwWiIsImNyZWRlbnRpYWxTdWJqZWN0Ijp7ImlkIjoiZGlkOmtleTp6Nk1rZzFYWEdVcWZraEFLVTFrVmQxUG13NlVFajF2eGlMajF4YzkxTUJ6NW93TlkiLCJfc2QiOlsiMXpIU3hNYTVBajdNLXI4UVFaRlhVdWpkQzZjQUM3TkJWZGpnSkJWRS1HOCIsIjVCWHFpY0p2Rk1jTW9ud1N0V1h6R1FtM1BkdTRsY1ZPdThDa3ZLeGJnNWsiLCI5c04zZUpiSjZVUEdicENzaEk3OU9QeUFKTUNWQkZlUkpVc1VhQURWSjIwIiwiSG9QajJmbGxMcUdmZ3ROZHJoMTlfX2F5bVV0Qk1sTGpVajB1VGxWZUVqbyIsIkxFVmtqLVlmalZDOFNudGZ0V2dXcmxJS3lwMkF4RXgtSFZvQUJIMU9XcjAiLCJRSVJfODBhR0tMbjQyZXAtY0lZa0RKTlhuenlGRmtLOWZWck5pVnYwOTRzIiwiamszMURjODV0WV9HWVMyVlRLUXcycHNrcXpHYXQtMFJDdXctOVotUWFBSSJdfSwiX3NkX2FsZyI6InNoYS0yNTYiLCJjbmYiOnsia2lkIjoiZGlkOmtleTp6Nk1rZzFYWEdVcWZraEFLVTFrVmQxUG13NlVFajF2eGlMajF4YzkxTUJ6NW93TlkjejZNa2cxWFhHVXFma2hBS1Uxa1ZkMVBtdzZVRWoxdnhpTGoxeGM5MU1CejVvd05ZIn19.C0KblQqaDxQgZvcNUYwxs5Xx7sYxVPMaTcy3ryeeer5m6PlHTk2xu0fMMN715nqY2jZ6LMxaf8Pc2sl3GZiyAw~WyJ5d0FGWlBUdWdyQUdGalhlTmhaYWpnIiwgImdpdmVuTmFtZSIsICJGZXJyaXMiXQ~WyJxNWJhQjU5Y1dvMk1CaWx2ZnluZzNRIiwgImZhbWlseU5hbWUiLCAiQ3JhYm1hbiJd~WyJLak84LXl5c1RBVkRkNE82aFQxa2pBIiwgImVtYWlsIiwgImZlcnJpcy5jcmFibWFuQGNyYWJtYWlsLmNvbSJd~WyJhNVpreGI2WlFOLTZSYWRnRHpwSVFnIiwgImJpcnRoZGF0ZSIsICIxOTg1LTA1LTIxIl0~WyJMUDFaM2s5LVczS1htUzlLcUc5TnJRIiwgImNvdW50cnkiLCAiTkwiXQ~WyI3ZUUxbGJqNzVUcmRVSE1BREpCQ1lRIiwgImNvdW50cnlPZkJpcnRoIiwgIkRFIl0~WyJ6dWJFZnJUTWF5dGNDUGxsYjNOU2p3IiwgIm1lbWJlclNpbmNlIiwgIjIwMTktMTEtMDVUMTQ6MzA6MDBaIl0~"),
            vec![]
        ).unwrap();
        record.display_credential.id = "62326539-3634-6536-6131-323731373463".to_string();
        record.display_credential.metadata.is_favorite = true;
        record.display_credential.display_name = "PersonalInformation".to_string();
        record
    };
    pub static ref DRIVERS_LICENSE_CREDENTIAL_PAYLOAD: String = URL_SAFE_NO_PAD.encode(include_bytes!("../../../../resources/ferris-drivers-license-payload.json"));
    pub static ref DRIVERS_LICENSE_CREDENTIAL: VerifiableCredentialRecord = {
        let mut record = VerifiableCredentialRecord::try_new(
            CredentialFormats::JwtVcJson(()),
            json!(format!("eyJ0eXAiOiJKV1QiLCJhbGciOiJFZERTQSIsImtpZCI6ImRpZDprZXk6ejZNa2toUDQzTENTWGFqM1NRQm92eTF1RTJuWHZTQm5SUFdaMndoUExxblo4UGdEI3o2TWtraFA0M0xDU1hhajNTUUJvdnkxdUUyblh2U0JuUlBXWjJ3aFBMcW5aOFBnRCJ9.{}.OZCcZt5JTJcBhoLPIyrQuvZuc2dnVN65f8GvKQ3earAzJEgGMA9ZjKRNHEjI73wLwvG5MJBN7Zs_rWiNLEZ5Dg", DRIVERS_LICENSE_CREDENTIAL_PAYLOAD.clone())),
            vec![]
        ).unwrap();
        record.display_credential.connection_id = Some(ROAD_AUTHORITY_CONNECTION_ID.to_string());
        record.display_credential.display_name = "DriverLicenseCredential".to_string();
        record
    };
    // A VCDM 2.0 SD-JWT with Objects, Lists and Tables nested several levels deep, as UniTrust issues them: the field
    // titles are the keys of the credential subject. All claims are plain (no disclosures), and it reuses the header and
    // signature of `PERSONAL_INFORMATION`, since the wallet does not verify a stored credential's signature.
    pub static ref ACADEMIC_TRANSCRIPT_PAYLOAD: String = URL_SAFE_NO_PAD.encode(include_bytes!("../../../../resources/ferris-academic-transcript-payload.json"));
    pub static ref ACADEMIC_TRANSCRIPT: VerifiableCredentialRecord = {
        let mut record = VerifiableCredentialRecord::try_new(
            CredentialFormats::VcSdJwt(()),
            json!(format!("eyJ0eXAiOiJ2YytzZC1qd3QiLCJhbGciOiJFZERTQSIsImtpZCI6ImRpZDprZXk6ejZNa2lkeHV3NG1tYXlRVXJndTRhbnVoS1A4blR3ZDlLTndrcG5RYUdoMnl5azJDI3o2TWtpZHh1dzRtbWF5UVVyZ3U0YW51aEtQOG5Ud2Q5S053a3BuUWFHaDJ5eWsyQyJ9.{}.C0KblQqaDxQgZvcNUYwxs5Xx7sYxVPMaTcy3ryeeer5m6PlHTk2xu0fMMN715nqY2jZ6LMxaf8Pc2sl3GZiyAw~", ACADEMIC_TRANSCRIPT_PAYLOAD.clone())),
            vec![]
        ).unwrap();
        // A fixed ID, as SD-JWT credentials get a random one.
        record.display_credential.id = "61636164-656d-6963-2d74-72616e736372".to_string();
        record.display_credential.connection_id = Some("424313e61e35ca4eeca44aac85dc4764c32d7cf9def83ba15f428c308bf1d181".to_string());
        record.display_credential.display_name = "Academic Transcript".to_string();
        record
    };
    pub static ref OPEN_BADGE: VerifiableCredentialRecord = {
        let mut record = VerifiableCredentialRecord::try_new(
            CredentialFormats::JwtVcJson(()),
            json!("eyJ0eXAiOiJKV1QiLCJhbGciOiJFUzI1NiIsImtpZCI6ImRpZDpleGFtcGxlOjEyMyNrZXktMCJ9.eyJpc3MiOiJkaWQ6ZXhhbXBsZToxMjMiLCJzdWIiOiJkaWQ6ZXhhbXBsZTo0NTYiLCJleHAiOjk5OTk5OTk5OTksImlhdCI6MCwidmMiOnsiQGNvbnRleHQiOlsiaHR0cHM6Ly93d3cudzMub3JnLzIwMTgvY3JlZGVudGlhbHMvdjEiLCJodHRwczovL3d3dy53My5vcmcvMjAxOC9jcmVkZW50aWFscy9leGFtcGxlcy92MSIsImh0dHBzOi8vcHVybC5pbXNnbG9iYWwub3JnL3NwZWMvb2IvdjNwMC9jb250ZXh0LTMuMC4yLmpzb24iXSwiaWQiOiJodHRwOi8vZXhhbXBsZS5lZHUvY3JlZGVudGlhbHMvMzczMiIsInR5cGUiOlsiVmVyaWZpYWJsZUNyZWRlbnRpYWwiLCJPcGVuQmFkZ2VDcmVkZW50aWFsIl0sImlzc3VlciI6eyJpZCI6Imh0dHBzOi8vZXhhbXBsZS5lZHUvaXNzdWVycy81NjUwNDkiLCJ0eXBlIjpbIklzc3VlclByb2ZpbGUiXSwibmFtZSI6IkltcGllcmNlIERlbW8gUG9ydGFsIn0sImlzc3VhbmNlRGF0ZSI6IjIwMTAtMDEtMDFUMDA6MDA6MDBaIiwibmFtZSI6IlRlYW13b3JrIEJhZGdlIiwiY3JlZGVudGlhbFN1YmplY3QiOnsiaWQiOiJkaWQ6ZXhhbXBsZTo0NTYiLCJ0eXBlIjpbIkFjaGlldmVtZW50U3ViamVjdCJdLCJwcm9maWxlIjp7ImdpdmVuTmFtZSI6IkZlcnJpcyIsImZhbWlseU5hbWUiOiJDcmFibWFuIiwiZW1haWwiOiJmZXJyaXMuY3JhYm1hbkBjcmFibWFpbC5jb20iLCJkYXRlT2ZCaXJ0aCI6IjE5ODUtMDUtMjEifSwiYWN0aXZpdHlTdGFydERhdGUiOiIyMDIwLTAxLTAxVDAwOjAwOjAwWiIsImFjdGl2aXR5RW5kRGF0ZSI6IjIwMjAtMDYtMDFUMDA6MDA6MDBaIiwiYWNoaWV2ZW1lbnQiOnsiaWQiOiJodHRwczovL2V4YW1wbGUuY29tL2FjaGlldmVtZW50cy8yMXN0LWNlbnR1cnktc2tpbGxzL3RlYW13b3JrIiwidHlwZSI6WyJBY2hpZXZlbWVudCJdLCJkZXNjcmlwdGlvbiI6IlRoaXMgYmFkZ2UgcmVjb2duaXplcyB0aGUgZGV2ZWxvcG1lbnQgb2YgdGhlIGNhcGFjaXR5IHRvIGNvbGxhYm9yYXRlIHdpdGhpbiBhIGdyb3VwIGVudmlyb25tZW50LiIsIm5hbWUiOiJUZWFtd29yayIsImZpZWxkT2ZTdHVkeSI6IkJ1c2luZXNzIiwic3BlY2lhbGl6YXRpb24iOiJUZWFtIExlYWRlcnNoaXAiLCJjcml0ZXJpYSI6eyJuYXJyYXRpdmUiOiJUZWFtIG1lbWJlcnMgYXJlIG5vbWluYXRlZCBmb3IgdGhpcyBiYWRnZSBieSB0aGVpciBwZWVycyBhbmQgcmVjb2duaXplZCB1cG9uIHJldmlldyBieSBFeGFtcGxlIENvcnAgbWFuYWdlbWVudC4ifSwiYWxpZ25tZW50IjpbeyJ0eXBlIjpbIkFsaWdubWVudCJdLCJ0YXJnZXROYW1lIjoiY29vayBzZWFmb29kIiwidGFyZ2V0VXJsIjoiaHR0cDovL2RhdGEuZXVyb3BhLmV1L2VzY28vc2tpbGwvNGNjYTRjY2YtYjk1Ni00NTYxLWFmOGUtMTUxYjY2YWY5NjMxIiwidGFyZ2V0Q29kZSI6IjRjY2E0Y2NmLWI5NTYtNDU2MS1hZjhlLTE1MWI2NmFmOTYzMSIsInRhcmdldERlc2NyaXB0aW9uIjoiUHJlcGFyZSBzZWFmb29kIGRpc2hlcy4gVGhlIGNvbXBsZXhpdHkgb2YgdGhlIGRpc2hlcyB3aWxsIGRlcGVuZCBvbiB0aGUgcmFuZ2Ugb2Ygc2VhZm9vZCB1c2VkIGFuZCBob3cgdGhleSBhcmUgY29tYmluZWQgd2l0aCBvdGhlciBpbmdyZWRpZW50cyBpbiB0aGVpciBwcmVwYXJhdGlvbiBhbmQgY29va2luZy4iLCJ0YXJnZXRGcmFtZXdvcmsiOiJFc2NvIiwidGFyZ2V0VHlwZSI6ImV4dDpFc2NvU2tpbGwifSx7InR5cGUiOlsiQWxpZ25tZW50Il0sInRhcmdldE5hbWUiOiJtYXJpbmUgYmlvbG9neSIsInRhcmdldFVybCI6Imh0dHA6Ly9kYXRhLmV1cm9wYS5ldS9lc2NvL3NraWxsLzJlNWQ4NDEwLTAwZmQtNGMzZS04N2ZhLTdjNzJjMGQyMzViYSIsInRhcmdldENvZGUiOiIyZTVkODQxMC0wMGZkLTRjM2UtODdmYS03YzcyYzBkMjM1YmEiLCJ0YXJnZXREZXNjcmlwdGlvbiI6IlRoZSBzdHVkeSBvZiBtYXJpbmUgbGl2aW5nIG9yZ2FuaXNtcyBhbmQgZWNvc3lzdGVtcyBhbmQgdGhlaXIgaW50ZXJhY3Rpb24gdW5kZXJ3YXRlci4iLCJ0YXJnZXRGcmFtZXdvcmsiOiJFc2NvIiwidGFyZ2V0VHlwZSI6ImV4dDpFc2NvU2tpbGwifV19LCJyZXN1bHQiOlt7InR5cGUiOlsiUmVzdWx0Il0sImFsaWdubWVudCI6eyJ0eXBlIjoiQWxpZ25tZW50IiwidGFyZ2V0VXJsIjoiaHR0cHM6Ly9leGFtcGxlLm9yZyIsInRhcmdldE5hbWUiOiJMZWFkZXJzaGlwIiwidGFyZ2V0RGVzY3JpcHRpb24iOiJJIGNhbiBkZXZlbG9wIGEgdmlzaW9uIGFuZCBjb21tdW5pY2F0ZSBpdCBjbGVhcmx5IHRvIGluc3BpcmUgb3RoZXJzLiJ9LCJyZXN1bHREZXNjcmlwdGlvbiI6IlRoZSBncmFkZSBpcyBhIG51bWJlciBiZXR3ZWVuIDEgYW5kIDUsIHdoZXJlIDEgaXMgdGhlIGxvd2VzdCBhbmQgNSBpcyB0aGUgaGlnaGVzdC4iLCJ2YWx1ZSI6IjEifV19fX0.uNxCghKfdSVWFDmPME-j_ebmQczxxcHsF2YuqDZ9BOfegGAAJoQpOV-HEJA35afhG_wzdTaiIJ4uVLUGV_u4ig"),
            vec![]
        ).unwrap();
        record.display_credential.connection_id = Some("424313e61e35ca4eeca44aac85dc4764c32d7cf9def83ba15f428c308bf1d181".to_string());
        record.display_credential.display_name = "Teamwork".to_string();
        record
    };
    // An Open Badge for a course certificate. It reuses the header and signature of `OPEN_BADGE`, since the wallet does
    // not verify a stored credential's signature.
    pub static ref MARINE_BIOLOGY_BADGE_PAYLOAD: String = URL_SAFE_NO_PAD.encode(include_bytes!("../../../../resources/ferris-marine-biology-badge-payload.json"));
    pub static ref MARINE_BIOLOGY_BADGE: VerifiableCredentialRecord = {
        let mut record = VerifiableCredentialRecord::try_new(
            CredentialFormats::JwtVcJson(()),
            json!(format!("eyJ0eXAiOiJKV1QiLCJhbGciOiJFUzI1NiIsImtpZCI6ImRpZDpleGFtcGxlOjEyMyNrZXktMCJ9.{}.uNxCghKfdSVWFDmPME-j_ebmQczxxcHsF2YuqDZ9BOfegGAAJoQpOV-HEJA35afhG_wzdTaiIJ4uVLUGV_u4ig", MARINE_BIOLOGY_BADGE_PAYLOAD.clone())),
            vec![]
        ).unwrap();
        record.display_credential.connection_id = Some("424313e61e35ca4eeca44aac85dc4764c32d7cf9def83ba15f428c308bf1d181".to_string());
        record.display_credential.display_name = "Marine Biology 101".to_string();
        record
    };
    pub static ref EDU_BADGE: VerifiableCredentialRecord = {
        let mut record = VerifiableCredentialRecord::try_new(
            CredentialFormats::JwtVcJson(()),
            json!("eyJ0eXAiOiJKV1QiLCJhbGciOiJFZERTQSIsImtpZCI6ImRpZDprZXk6ejZNa3F5WmpEZmhzeVo1YzZOdUpoYm9zV2tTajg2Mmp5V2lDQ0tIRHpOTkttOGtoI3o2TWtxeVpqRGZoc3laNWM2TnVKaGJvc1drU2o4NjJqeVdpQ0NLSER6Tk5LbThraCJ9.eyJpc3MiOiJkaWQ6a2V5Ono2TWtxeVpqRGZoc3laNWM2TnVKaGJvc1drU2o4NjJqeVdpQ0NLSER6Tk5LbThraCIsInN1YiI6ImRpZDprZXk6ejZNa3VpUktxMWZLcnpBWGVTTmlHd3JwSlBQdWdZOEF4SllBNWNwQ3ZaQ1lCRDdCIiwiZXhwIjo5OTk5OTk5OTk5LCJpYXQiOjAsInZjIjp7ImlkIjoiaHR0cDovL2V4YW1wbGUuY29tL2NyZWRlbnRpYWxzLzM1MjciLCJuYW1lIjoiVGVhbXdvcmsgQmFkZ2UiLCJ0eXBlIjpbIlZlcmlmaWFibGVDcmVkZW50aWFsIiwiT3BlbkJhZGdlQ3JlZGVudGlhbCJdLCJpc3N1ZXIiOiJkaWQ6a2V5Ono2TWtxeVpqRGZoc3laNWM2TnVKaGJvc1drU2o4NjJqeVdpQ0NLSER6Tk5LbThraCIsIkBjb250ZXh0IjpbImh0dHBzOi8vd3d3LnczLm9yZy8yMDE4L2NyZWRlbnRpYWxzL3YxIiwiaHR0cHM6Ly9wdXJsLmltc2dsb2JhbC5vcmcvc3BlYy9vYi92M3AwL2NvbnRleHQtMy4wLjIuanNvbiJdLCJpc3N1YW5jZURhdGUiOiIyMDEwLTAxLTAxVDAwOjAwOjAwWiIsImNyZWRlbnRpYWxTdWJqZWN0Ijp7ImlkIjoiZGlkOmtleTp6Nk1rdWlSS3ExZktyekFYZVNOaUd3cnBKUFB1Z1k4QXhKWUE1Y3BDdlpDWUJEN0IiLCJ0eXBlIjpbIkFjaGlldmVtZW50U3ViamVjdCJdLCJhY2hpZXZlbWVudCI6eyJpZCI6Imh0dHBzOi8vZGVtby5lZHViYWRnZXMubmwvcHVibGljL2Fzc2VydGlvbnMvNnBFQi0tbi1Td2laUHRXWE1DQjJqUSIsIm5hbWUiOiJFZHViYWRnZSBhY2NvdW50IGNvbXBsZXRlIiwidHlwZSI6WyJBY2hpZXZlbWVudCJdLCJpbWFnZSI6eyJpZCI6Imh0dHBzOi8vYXBpLWRlbW8uZWR1YmFkZ2VzLm5sL21lZGlhL3VwbG9hZHMvYmFkZ2VzL2lzc3Vlcl9iYWRnZWNsYXNzXzU0ODUxN2FhLWNiYWItNGE3Yi1hOTcxLTU1Y2RjY2UwZTJhNS5wbmcifSwiY3JpdGVyaWEiOnsibmFycmF0aXZlIjoiVG8gcXVhbGlmeSBmb3IgdGhpcyBlZHViYWRnZTpcclxuXHJcbiogIHlvdSBzdWNjZXNzZnVsbHkgY3JlYXRlZCBhbiBlZHVJRCxcclxuKiB5b3Ugc3VjY2Vzc2Z1bGx5IGxpbmtlZCB5b3VyIGluc3RpdHV0aW9uIHRvIHlvdXIgZWR1SUQsXHJcbiogIHlvdSBjYW4gc3RvcmUgYW5kIG1hbmFnZSB0aGVtIHNhZmVseSBpbiB5b3VyIGJhY2twYWNrLiJ9LCJkZXNjcmlwdGlvbiI6IiMjIyBXZWxjb21lIHRvIGVkdWJhZGdlcy4gTGV0IHlvdXIgbGlmZSBsb25nIGxlYXJuaW5nIGJlZ2luISAjIyNcclxuXHJcbllvdSBhcmUgbm93IHJlYWR5IHRvIGNvbGxlY3QgYWxsIHlvdXIgZWR1YmFkZ2VzIGluIHlvdXIgYmFja3BhY2suIEluIHlvdXIgYmFja3BhY2sgeW91IGNhbiBzdG9yZSBhbmQgbWFuYWdlIHRoZW0gc2FmZWx5LlxyXG5cclxuU2hhcmUgdGhlbSBhbnl0aW1lIHlvdSBsaWtlIGFuZCB3aXRoIHdob20geW91IGxpa2UuXHJcblxyXG5FZHViYWRnZXMgYXJlIHZpc3VhbCByZXByZXNlbnRhdGlvbnMgb2YgeW91ciBrbm93bGVkZ2UsIHNraWxscyBhbmQgY29tcGV0ZW5jZXMuIiwiYWxpZ25tZW50IjpbeyJ0eXBlIjoiQWxpZ25tZW50IiwidGFyZ2V0VXJsIjoiaHR0cHM6Ly9kZW1vLmVkdWJhZGdlcy5ubC9wdWJsaWMvZnJhbWV3b3Jrcy9saWZlbG9uZy1sZWFybmluZyIsInRhcmdldE5hbWUiOiJNYW5hZ2luZyB5b3VyIG93biBsZWFybmluZyIsInRhcmdldERlc2NyaXB0aW9uIjoiSSBjYW4gY29sbGVjdCB0aGUgYmFkZ2VzIEkgZWFybiBhbG9uZyB0aGUgd2F5IGFuZCBkZWNpZGUgZm9yIG15c2VsZiB3aG8gSSBzaGFyZSB0aGVtIHdpdGguIn1dfX19fQ.z2rEuafNmbmY9sf5t4alnkZJeuNrNZrXXGovCc0J8NWdLyFU48mZfBffy6qltvtUOODOHSJnow1lAAFQ16W9Bw"),
            vec![]
        ).unwrap();
        // Connection does not exist (simulate deletion)
        record.display_credential.connection_id = Some("c5be6c4b46535a28cfc7edcccc79f9b041d0fedbbee4c1c3aeb234af750c7980".to_string());
        record.display_credential.display_name = "Edubadge account complete".to_string();
        record
    };
}

#[tracing::instrument(skip_all, err)]
pub async fn load_ferris_profile() -> Result<AppState, AppError> {
    let mut state = AppState::default();

    let password = "sup3rSecr3t".to_string();

    let stronghold_manager = Arc::new(StrongholdManager::create(&password).map_err(StrongholdCreationError)?);

    let subject = subject(stronghold_manager.clone())
        .await
        .map_err(StrongholdLoadingError)?;

    let profile = Profile {
        name: "Ferris".to_string(),
        picture: Some("&#129408".to_string()),
        theme: AppTheme::System,
    };
    state.profile_settings.profile.replace(profile);
    // Ferris lists credentials alphabetically, independent of the default sorting preference.
    state.profile_settings.sorting_preferences.credentials.sort_method = CredentialSortMethod::NameAZ;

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
    let identity_manager = IdentityManager {
        subject: subject.clone(),
        provider_manager,
        wallet,
    };
    state.is_unlocked = true;

    state
        .core_utils
        .managers
        .lock()
        .await
        .identity_manager
        .replace(identity_manager);

    // Producing DIDs (`did:jwk`, `did:key`)
    let did_jwk = subject
        // TODO: make distinction between keys using the same DID Method but different algorithms.
        .identifier("did:jwk", JwsAlgorithm::EdDSA)
        .await
        .map_err(|e| Error(e.to_string()))?;
    state.dids.insert("did:jwk".to_string(), did_jwk);

    let did_key = subject
        // TODO: make distinction between keys using the same DID Method but different algorithms.
        .identifier("did:key", JwsAlgorithm::EdDSA)
        .await
        .map_err(|e| Error(e.to_string()))?;
    state.dids.insert("did:key".to_string(), did_key);

    vec![
        PERSONAL_INFORMATION.clone(),
        DRIVERS_LICENSE_CREDENTIAL.clone(),
        ACADEMIC_TRANSCRIPT.clone(),
        OPEN_BADGE.clone(),
        MARINE_BIOLOGY_BADGE.clone(),
        EDU_BADGE.clone(),
    ]
    .into_iter()
    .for_each(|verifiable_credential_record| {
        info!("inserting credential into stronghold");
        stronghold_manager
            .insert(
                verifiable_credential_record.display_credential.id.parse().unwrap(),
                json!(verifiable_credential_record).to_string().as_bytes().to_vec(),
            )
            .unwrap();
    });

    info!("loading credentials from stronghold");
    state.credentials = stronghold_manager
        .values()
        .map_err(StrongholdValuesError)?
        .unwrap()
        .into_iter()
        .map(|verifiable_credential_record| verifiable_credential_record.display_credential)
        .collect();

    load_predefined_images().await?;

    state
        .core_utils
        .managers
        .lock()
        .await
        .stronghold_manager
        .replace(stronghold_manager);

    info!("loading journey from string");
    let journey_definition = r#"
        {
            "title": "NGDIL Demo",
            "description": "Set up your profile and get started with your UniMe app.",
            "description_short": "Complete your first steps",
            "creator": "UniMe",
            "goals": [
                {
                    "id": 0,
                    "label": "Set up your profile",
                    "description": "Make your UniMe app your own by choosing a profile name and profile picture.",
                    "icon": "UserCirclePlus",
                    "faqs": [
                        { "id": 0, "title": "Will this information be shared?", "content": "No. Your profile information will never leave your device." }
                    ],
                    "prerequisites": []
                },
                {
                    "id": 1,
                    "label": "Receive your first credential",
                    "type": "hold-credential",
                    "description": "Receive your first credential from a trusted source.",
                    "icon": "FileArrowDown",
                    "faqs": [
                        { "id": 0, "title": "What is a credential?", "content": "A credential is like a digital proof that verifies something about you, such as your age, education, or memberships." }
                    ],
                    "prerequisites": []
                },
                {
                    "id": 2,
                    "label": "Use a credential to sign in to a website",
                    "type": "login",
                    "icon": "Key",
                    "faqs": [],
                    "prerequisites": []
                }
            ]
        }"#;
    // let journey_definition = std::fs::read_to_string("resources/ngdil.json")?;
    let onboarding_journey: serde_json::Value = serde_json::from_str(journey_definition).unwrap();

    if std::env::var("FEATURE_USER_JOURNEYS_ENABLED")
        .unwrap_or("false".to_string())
        .parse()
        .unwrap_or(false)
    {
        state.user_journey = Some(onboarding_journey);
    }

    let now = chrono::Utc::now();
    let impierce_first_interaction = (now - chrono::Duration::try_days(2).unwrap()).to_rfc3339();
    let impierce_last_interaction = (now - chrono::Duration::try_minutes(5).unwrap()).to_rfc3339();
    let impierce_domain_validation = (
        ValidationStatus::Success,
        (now - chrono::Duration::try_hours(3).unwrap()).to_rfc3339(),
    );

    let iso_27001_certification = DisplayCredential {
        id: "73fcaed2-d5d7-4f92-a71c-4ef7a09e1327".to_string(),
        format: CredentialFormats::JwtVcJson(()),
        issuer_name: "North Sea Certification B.V.".to_string(),
        issuer_logo_uri: None,
        data: json!({
            "@context": ["https://www.w3.org/ns/credentials/v2"],
            "type": ["VerifiableCredential", "OrganizationCertificationCredential"],
            "issuer": "did:web:north-sea-certification.example",
            "validFrom": "2025-01-15T00:00:00Z",
            "validUntil": "2028-01-14T23:59:59Z",
            "credentialSubject": {
                "organization": "Impierce Technologies B.V.",
                "standard": "ISO/IEC 27001:2022",
                "certificateNumber": "NSC-ISMS-2025-0042",
                "scope": "Development and operation of digital identity wallet infrastructure",
                "validFrom": "2025-01-15",
                "validUntil": "2028-01-14",
                "country": "NL"
            }
        }),
        display_claims: vec![],
        metadata: CredentialMetadata {
            is_favorite: false,
            date_added: "2025-01-15T00:00:00Z".to_string(),
            date_issued: "2025-01-15T00:00:00Z".to_string(),
            valid_from: Some("2025-01-15T00:00:00Z".to_string()),
            expiration_date: Some("2028-01-14T23:59:59Z".to_string()),
            icon: None,
        },
        connection_id: None,
        display_name: "ISO/IEC 27001:2022 Certificate".to_string(),
        credential_status: None,
        public_link: None,
    };

    let iso_27701_certification = DisplayCredential {
        id: "62318817-b2bc-4491-a6e1-796e40a5b3ed".to_string(),
        format: CredentialFormats::JwtVcJson(()),
        issuer_name: "North Sea Certification B.V.".to_string(),
        issuer_logo_uri: None,
        data: json!({
            "@context": ["https://www.w3.org/ns/credentials/v2"],
            "type": ["VerifiableCredential", "OrganizationCertificationCredential"],
            "issuer": "did:web:north-sea-certification.example",
            "validFrom": "2025-04-22T00:00:00Z",
            "validUntil": "2028-04-21T23:59:59Z",
            "credentialSubject": {
                "organization": "Impierce Technologies B.V.",
                "standard": "ISO/IEC 27701:2019",
                "certificateNumber": "NSC-PIMS-2025-0018",
                "scope": "Privacy information management for digital identity products and services",
                "validFrom": "2025-04-22",
                "validUntil": "2028-04-21",
                "country": "NL"
            }
        }),
        display_claims: vec![],
        metadata: CredentialMetadata {
            is_favorite: false,
            date_added: "2025-04-22T00:00:00Z".to_string(),
            date_issued: "2025-04-22T00:00:00Z".to_string(),
            valid_from: Some("2025-04-22T00:00:00Z".to_string()),
            expiration_date: Some("2028-04-21T23:59:59Z".to_string()),
            icon: None,
        },
        connection_id: None,
        display_name: "ISO/IEC 27701:2019 Certificate".to_string(),
        credential_status: None,
        public_link: None,
    };

    let impierce_certifications = vec![
        LinkedVerifiableCredentialData {
            credential: iso_27001_certification,
            issuer_domain_validations: vec![ValidationResult {
                status: ValidationStatus::Success,
                url: "https://north-sea-certification.example".parse().unwrap(),
                name: Some("North Sea Certification B.V.".to_string()),
                logo_uri: None,
                issuance_date: Some("2025-01-15T00:00:00Z".to_string()),
                message: None,
            }],
        },
        LinkedVerifiableCredentialData {
            credential: iso_27701_certification,
            issuer_domain_validations: vec![ValidationResult {
                status: ValidationStatus::Success,
                url: "https://north-sea-certification.example".parse().unwrap(),
                name: Some("North Sea Certification B.V.".to_string()),
                logo_uri: None,
                issuance_date: Some("2025-04-22T00:00:00Z".to_string()),
                message: None,
            }],
        },
    ];

    let impierce_ecosystems = vec![
        EcosystemProfile {
            logo_uri: Some(EUROPEAN_DIGITAL_IDENTITY_NETWORK_LOGO.to_string()),
            name: "European Digital Identity Network".to_string(),
            description: Some(
                "A network of organisations building interoperable and trustworthy digital identity services."
                    .to_string(),
            ),
            ecosystem_leader: Member {
                logo_uri: None,
                name: "European Digital Trust Foundation".to_string(),
                description: Some("Ecosystem coordinator".to_string()),
                identifier: Some("https://digital-trust.example".to_string()),
            },
            member_count: 3,
            members: vec![
                Member {
                    logo_uri: None,
                    name: "Impierce Technologies".to_string(),
                    description: Some("Wallet and identity infrastructure".to_string()),
                    identifier: Some("https://impierce.com".to_string()),
                },
                Member {
                    logo_uri: None,
                    name: "Tangle Labs".to_string(),
                    description: Some("Decentralized identity infrastructure".to_string()),
                    identifier: Some("https://tanglelabs.io".to_string()),
                },
            ],
        },
        EcosystemProfile {
            logo_uri: Some(OPEN_SKILLS_ALLIANCE_LOGO.to_string()),
            name: "Open Skills Alliance".to_string(),
            description: Some("Partners making skills and achievements portable across Europe.".to_string()),
            ecosystem_leader: Member {
                logo_uri: None,
                name: "Skills Europe".to_string(),
                description: Some("Alliance owner".to_string()),
                identifier: Some("https://skills.example".to_string()),
            },
            member_count: 2,
            members: vec![Member {
                logo_uri: None,
                name: "Impierce Academy".to_string(),
                description: Some("Digital skills issuer".to_string()),
                identifier: Some("https://academy.impierce.com".to_string()),
            }],
        },
    ];

    // A single ecosystem, to show how a credential from an issuer with just one looks.
    let road_authority = Member {
        logo_uri: None,
        name: "Rustacean Road Authority".to_string(),
        description: Some("Driving licence issuer".to_string()),
        identifier: Some("https://roads.example".to_string()),
    };
    let road_authority_ecosystems = vec![EcosystemProfile {
        logo_uri: Some(EUROPEAN_DIGITAL_IDENTITY_NETWORK_LOGO.to_string()),
        name: "European Digital Identity Network".to_string(),
        description: Some(
            "A network of organisations building interoperable and trustworthy digital identity services.".to_string(),
        ),
        ecosystem_leader: Member {
            logo_uri: None,
            name: "European Digital Trust Foundation".to_string(),
            description: Some("Ecosystem coordinator".to_string()),
            identifier: Some("https://digital-trust.example".to_string()),
        },
        member_count: 1,
        members: vec![road_authority],
    }];
    let road_authority_interaction = "2024-03-04T09:12:00Z".to_string();

    state.connections = Connections(vec![
        Connection {
            id: "352eaaf022a32cc315b4ac46bfa14bcad91e901bdf3aff3925d3a5a4c13bd611".to_string(),
            name: "NGDIL Demo".to_string(),
            url: "api.ngdil-demo.tanglelabs.io".to_string(),
            key: ConnectionKey::Domain("api.ngdil-demo.tanglelabs.io".to_string()),
            proofs: vec![Proof::new(
                Identity::from("did:example:123"),
                ProofMethod::WellKnownDidDocument,
            )],
            verified: false,
            first_interacted: "2023-09-11T19:53:53.937981+00:00".to_string(),
            last_interacted: "2023-09-11T19:53:53.937981+00:00".to_string(),
            linked_verifiable_presentations: None,
            ecosystems: None,
            ecosystems_check: None,
            domain_validation: None,
            last_shared_credentials: HashMap::new(),
            entity_id: None,
        },
        Connection {
            id: "424313e61e35ca4eeca44aac85dc4764c32d7cf9def83ba15f428c308bf1d181".to_string(),
            name: "Impierce Demo Portal".to_string(),
            url: "https://demo.impierce.com".to_string(),
            key: ConnectionKey::Domain("demo.impierce.com".to_string()),
            proofs: vec![Proof::new(
                Identity::from("did:iota:rms:0x42ad588322e58b3c07aa39e4948d021ee17ecb5747915e9e1f35f028d7ecaf90"),
                ProofMethod::WellKnownDidDocument,
            )],
            verified: true,
            first_interacted: impierce_first_interaction,
            last_interacted: impierce_last_interaction.clone(),
            linked_verifiable_presentations: Some(impierce_certifications),
            ecosystems: Some(impierce_ecosystems),
            ecosystems_check: Some(EcosystemsCheck {
                resolved: true,
                last_checked: impierce_last_interaction.clone(),
                last_resolved: Some(impierce_last_interaction.clone()),
            }),
            domain_validation: Some(impierce_domain_validation),
            last_shared_credentials: HashMap::new(),
            entity_id: None,
        },
        Connection {
            id: "e36236d8d7117ed6c6a5d4e99167a2ee1ccb455e75d5b71cee50b08adcf11ba1".to_string(),
            name: "my-webshop.com".to_string(),
            url: "https://shop.example.com".to_string(),
            key: ConnectionKey::Did("did:key:z6Mkk7yqnGF3YwTrLpqrW6PGsKci7dNqh1CjnvMbzrMerSeL".to_string()),
            proofs: vec![Proof::new(
                Identity::from("did:key:z6Mkk7yqnGF3YwTrLpqrW6PGsKci7dNqh1CjnvMbzrMerSeL"),
                ProofMethod::SignedRequest,
            )],
            verified: false,
            first_interacted: "2022-02-03T12:33:54.191824+00:00".to_string(),
            last_interacted: "2023-11-13T19:26:40.049239+00:00".to_string(),
            linked_verifiable_presentations: None,
            ecosystems: None,
            ecosystems_check: None,
            domain_validation: None,
            last_shared_credentials: HashMap::new(),
            entity_id: None,
        },
        Connection {
            id: "a81a51b8ad26bdd333abd791a112bf0e0823d559cadc580218a240238a86c292".to_string(),
            name: "IOTA".to_string(),
            url: "https://www.iota.org".to_string(),
            key: ConnectionKey::Domain("www.iota.org".to_string()),
            proofs: vec![Proof::new(
                Identity::from("did:iota:0xe4edef97da1257e83cbeb49159cfdd2da6ac971ac447f233f8439cf29376ebfe"),
                ProofMethod::WellKnownDidDocument,
            )],
            verified: true,
            first_interacted: "2024-01-09T08:45:44.217Z".to_string(),
            last_interacted: "2024-01-09T08:45:44.217Z".to_string(),
            linked_verifiable_presentations: None,
            ecosystems: None,
            ecosystems_check: None,
            domain_validation: None,
            last_shared_credentials: HashMap::new(),
            entity_id: None,
        },
        Connection {
            id: ROAD_AUTHORITY_CONNECTION_ID.to_string(),
            name: "Rustacean Road Authority".to_string(),
            url: "https://roads.example".to_string(),
            key: ConnectionKey::Domain("roads.example".to_string()),
            proofs: vec![Proof::new(
                Identity::from("did:web:roads.example"),
                ProofMethod::WellKnownDidDocument,
            )],
            verified: true,
            first_interacted: road_authority_interaction.clone(),
            last_interacted: road_authority_interaction.clone(),
            linked_verifiable_presentations: None,
            ecosystems: Some(road_authority_ecosystems),
            ecosystems_check: Some(EcosystemsCheck {
                resolved: true,
                last_checked: road_authority_interaction.clone(),
                last_resolved: Some(road_authority_interaction),
            }),
            domain_validation: None,
            last_shared_credentials: HashMap::new(),
            entity_id: None,
        },
    ]);

    state.history = vec![
        HistoryEvent {
            connection_id: "424313e61e35ca4eeca44aac85dc4764c32d7cf9def83ba15f428c308bf1d181".to_string(),
            connection_name: "Impierce Demo Portal".to_string(),
            event_type: EventType::ConnectionAdded,
            date: (chrono::Utc::now() - chrono::Duration::try_days(2).unwrap()).to_rfc3339(),
            credentials: vec![],
        },
        HistoryEvent {
            connection_id: "424313e61e35ca4eeca44aac85dc4764c32d7cf9def83ba15f428c308bf1d181".to_string(),
            connection_name: "Impierce Demo Portal".to_string(),
            event_type: EventType::CredentialsAdded,
            date: (chrono::Utc::now() - chrono::Duration::try_hours(3).unwrap()).to_rfc3339(),
            credentials: vec![
                HistoryCredential {
                    title: "PersonalInformation".to_string(),
                    issuer_name: "Impierce Demo Portal".to_string(),
                    id: PERSONAL_INFORMATION.display_credential.id.clone(),
                },
                HistoryCredential {
                    title: "Teamwork".to_string(),
                    issuer_name: "Impierce Demo Portal".to_string(),
                    id: OPEN_BADGE.display_credential.id.clone(),
                },
            ],
        },
        HistoryEvent {
            connection_id: "424313e61e35ca4eeca44aac85dc4764c32d7cf9def83ba15f428c308bf1d181".to_string(),
            connection_name: "Impierce Demo Portal".to_string(),
            event_type: EventType::CredentialsShared,
            date: (chrono::Utc::now() - chrono::Duration::try_minutes(5).unwrap()).to_rfc3339(),
            credentials: vec![HistoryCredential {
                title: "Teamwork".to_string(),
                issuer_name: "Impierce Demo Portal".to_string(),
                id: OPEN_BADGE.display_credential.id.clone(),
            }],
        },
    ];

    state.search_results.recent_credentials = vec![
        DRIVERS_LICENSE_CREDENTIAL.display_credential.id.clone(),
        OPEN_BADGE.display_credential.id.clone(),
    ];

    // Import trusted domains
    let default_trust_list: TrustList =
        serde_json::from_str(include_str!("../../../../resources/default_trust_list.json")).unwrap();

    state.trust_lists.insert(default_trust_list);

    state.current_user_prompt = Some(CurrentUserPrompt::Redirect {
        target: "me".to_string(),
    });

    state.show_dev_mode_setting = true;
    state.dev_mode = DevMode::OnWithAutologin;

    Ok(state)
}

/// `sha256(name + url)` of the connection, as for connections the wallet makes.
const ROAD_AUTHORITY_CONNECTION_ID: &str = "a49c7e64d671a8b681cf7202545a9f5e141b6bc86255852a04fa403b52fe861b";
const EUROPEAN_DIGITAL_IDENTITY_NETWORK_LOGO: &str = "https://digital-identity-network.example/logo.png";
const OPEN_SKILLS_ALLIANCE_LOGO: &str = "https://open-skills.example/logo.png";

async fn load_predefined_images() -> Result<(), AppError> {
    // Issuers
    write_bytes_to_file(
        include_bytes!("../../../../resources/images/issuer-university.png"),
        "university.png",
    )?;

    // Connections
    write_bytes_to_file(
        include_bytes!("../../../../resources/images/impierce.png"),
        "424313e61e35ca4eeca44aac85dc4764c32d7cf9def83ba15f428c308bf1d181.png",
    )?;
    write_bytes_to_file(
        include_bytes!("../../../../resources/images/iota-icon-dark.svg"),
        "a81a51b8ad26bdd333abd791a112bf0e0823d559cadc580218a240238a86c292.svg",
    )?;
    write_bytes_to_file(
        include_bytes!("../../../../resources/images/kw1c-white.png"),
        "kw1c.png",
    )?;
    write_bytes_to_file(
        include_bytes!("../../../../resources/images/ngdil.svg"),
        "352eaaf022a32cc315b4ac46bfa14bcad91e901bdf3aff3925d3a5a4c13bd611.svg",
    )?;

    // Ecosystems, named after their logo's URL like the logos the wallet downloads.
    write_bytes_to_file(
        include_bytes!("../../../../resources/images/ecosystem-european-digital-identity-network.png"),
        &format!("{}.png", hash(EUROPEAN_DIGITAL_IDENTITY_NETWORK_LOGO)),
    )?;
    write_bytes_to_file(
        include_bytes!("../../../../resources/images/ecosystem-open-skills-alliance.png"),
        &format!("{}.png", hash(OPEN_SKILLS_ALLIANCE_LOGO)),
    )?;

    // Credentials
    write_bytes_to_file(
        include_bytes!("../../../../resources/images/cuddlyferris.svg"),
        &format!("{}.svg", PERSONAL_INFORMATION.display_credential.id),
    )?;
    write_bytes_to_file(
        include_bytes!("../../../../resources/images/credential-driver-license.png"),
        &format!("{}.png", DRIVERS_LICENSE_CREDENTIAL.display_credential.id),
    )?;
    write_bytes_to_file(
        include_bytes!("../../../../resources/images/credential-academic-transcript.svg"),
        &format!("{}.svg", ACADEMIC_TRANSCRIPT.display_credential.id),
    )?;

    // Badges
    write_bytes_to_file(
        include_bytes!("../../../../resources/images/badge-university-green.png"),
        &format!("{}.png", OPEN_BADGE.display_credential.id),
    )?;
    write_bytes_to_file(
        include_bytes!("../../../../resources/images/badge-marine-biology.jpg"),
        &format!("{}.jpg", MARINE_BIOLOGY_BADGE.display_credential.id),
    )?;
    write_bytes_to_file(
        include_bytes!("../../../../resources/images/edubadge-1.png"),
        &format!("{}.png", EDU_BADGE.display_credential.id),
    )?;

    Ok(())
}

/// Helper function for load_predefined_images()
fn write_bytes_to_file(bytes: &[u8], file_name: &str) -> Result<File, std::io::Error> {
    let mut file = File::create(ASSETS_DIR.lock().unwrap().as_path().to_owned().join(file_name))?;
    file.write_all(bytes)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_academic_transcript_keeps_its_nested_fields() {
        assert!(matches!(
            ACADEMIC_TRANSCRIPT.display_credential.format,
            CredentialFormats::VcSdJwt(())
        ));
        let subject = &ACADEMIC_TRANSCRIPT.display_credential.data["credentialSubject"];

        assert_eq!(subject["Programme"]["Faculty"]["Address"]["City"], "Groningen");
        assert_eq!(subject["Completed courses"].as_array().unwrap().len(), 5);
        assert_eq!(
            subject["Projects"][0]["Results"]["Publication"]["Reviewers"][0]["Affiliation"]["Institute"],
            "Tidal Pool Institute"
        );
        assert_eq!(
            ACADEMIC_TRANSCRIPT.display_credential.display_name,
            "Academic Transcript"
        );
    }
}
