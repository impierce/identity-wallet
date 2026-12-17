use crate::{
    persistence::STRONGHOLD,
    state::credentials::{valid_from, VerifiableCredentialRecord},
};

use identity_kit::{jose::JwsAlgorithm, keys::KeyId};
use iota_stronghold::{
    procedures::{GenerateKey, KeyType, StrongholdProcedure},
    Client, KeyProvider, SnapshotPath, Stronghold,
};
use log::{debug, info};
use stronghold_ext::{
    execute_procedure_ext,
    procs::{self, es256::Es256Procs, ml_dsa_65::MlDsa65Procs},
};
use uuid::Uuid;

mod key_store;

pub use key_store::{ED25519_KEY_ID, ES256_KEY_ID, ML_DSA_65_KEY_ID};

// This file is where we implement the stronghold library for our app, which is used to store sensitive data.
// We have to follow the hard-coded values used in `identity.rs` to make our Stronghold compatible.
static STRONGHOLD_VAULT_PATH: &str = "iota_identity_vault";
static STRONGHOLD_CLIENT_PATH: &[u8] = b"iota_identity_client";

/// This struct is the main point of communication between our appstate and the stronghold library.
#[derive(Debug)]
pub struct StrongholdManager {
    stronghold: Stronghold,
    client: Client,
    key_provider: KeyProvider,
    snapshot_path: SnapshotPath,
}

impl StrongholdManager {
    pub fn create(password: &str) -> anyhow::Result<Self> {
        let stronghold = Stronghold::default();
        let client_path = STRONGHOLD
            .lock()
            .unwrap()
            .to_str()
            .ok_or(anyhow::anyhow!("failed to get stronghold path"))?
            .to_owned();

        let snapshot_path = SnapshotPath::from_path(client_path.clone());
        let key_provider =
            KeyProvider::with_passphrase_hashed_blake2b(password.as_bytes().to_vec()).expect("failed to load key");

        let client: Client = stronghold
            .create_client(STRONGHOLD_CLIENT_PATH)
            .expect("cannot create client");

        let stronghold_manager = Self {
            stronghold,
            client,
            key_provider,
            snapshot_path: snapshot_path.clone(),
        };

        for (key, alg) in key_store::KEYS {
            stronghold_manager.generate_key(key, alg)?;
        }

        stronghold_manager.commit()?;
        Ok(stronghold_manager)
    }

    pub fn load(password: &str) -> anyhow::Result<Self> {
        let stronghold = Stronghold::default();
        let client_path = STRONGHOLD
            .lock()
            .unwrap()
            .to_str()
            .ok_or(anyhow::anyhow!("failed to get stronghold path"))?
            .to_owned();
        let snapshot_path = SnapshotPath::from_path(client_path.clone());
        let key_provider =
            KeyProvider::with_passphrase_hashed_blake2b(password.as_bytes().to_vec()).expect("failed to load key");

        debug!("Loading stronghold snapshot");

        let client = stronghold.load_client_from_snapshot(STRONGHOLD_CLIENT_PATH, &key_provider, &snapshot_path)?;

        Ok(Self {
            stronghold,
            client,
            key_provider,
            snapshot_path,
        })
    }

    /// Generates the keys a wallet created by an earlier version lacks, such as the ML-DSA-65 key, and commits the
    /// snapshot when it generated any. Returns the ids of the generated keys. Existing keys are kept as they are.
    pub fn generate_missing_keys(&self) -> anyhow::Result<Vec<&'static str>> {
        let mut generated = Vec::new();
        for (key, alg) in key_store::KEYS {
            if !self.client.record_exists(&Self::key_location(&KeyId::new(key)))? {
                self.generate_key(key, alg)?;
                generated.push(key);
            }
        }
        if !generated.is_empty() {
            self.commit()?;
        }
        Ok(generated)
    }

    /// Generates a new private key for `alg` in the vault under the id `key`.
    fn generate_key(&self, key: &str, alg: JwsAlgorithm) -> anyhow::Result<()> {
        let output = Self::key_location(&KeyId::new(key));
        match alg {
            JwsAlgorithm::EdDSA => {
                self.client
                    .execute_procedure(StrongholdProcedure::GenerateKey(GenerateKey {
                        ty: KeyType::Ed25519,
                        output,
                    }))?;
            }
            JwsAlgorithm::ES256 => {
                execute_procedure_ext(
                    &self.client,
                    Es256Procs::GenerateKey(procs::es256::GenerateKey { output }),
                )?;
            }
            JwsAlgorithm::MlDsa65 => {
                execute_procedure_ext(
                    &self.client,
                    MlDsa65Procs::GenerateKey(procs::ml_dsa_65::GenerateKey { output }),
                )?;
            }
            unsupported => anyhow::bail!("The wallet has no key type for `{unsupported}`"),
        }
        info!("Generated new private key `{key}` for {alg}");
        Ok(())
    }

    pub fn commit(&self) -> anyhow::Result<()> {
        // Set the work factor to 10 to speed up the commit.
        // TODO: security: weaker encryption?
        engine::snapshot::try_set_encrypt_work_factor(10)?;

        self.stronghold
            .write_client(STRONGHOLD_CLIENT_PATH)
            .expect("store client state into snapshot state failed");

        self.stronghold
            .commit_with_keyprovider(&self.snapshot_path, &self.key_provider)
            .expect("stronghold could not commit");

        Ok(())
    }

    pub fn get(&self, key: Uuid) -> anyhow::Result<Option<Vec<u8>>> {
        let key = key.to_string().as_bytes().to_vec();
        let value = self.client.store().get(&key)?;

        Ok(value)
    }

    pub fn insert(&self, key: Uuid, value: Vec<u8>) -> anyhow::Result<()> {
        self.client
            .store()
            .insert(key.to_string().as_bytes().to_vec(), value, None)?;

        self.commit()
    }

    /// Inserts all `entries`, then commits once: a commit encrypts and writes the whole snapshot, so committing per
    /// entry costs a write of the snapshot each.
    pub fn insert_all(&self, entries: impl IntoIterator<Item = (Uuid, Vec<u8>)>) -> anyhow::Result<()> {
        for (key, value) in entries {
            self.client
                .store()
                .insert(key.to_string().as_bytes().to_vec(), value, None)?;
        }

        self.commit()
    }

    // TODO: fix this function's return type.
    pub fn values(&self) -> anyhow::Result<Option<Vec<VerifiableCredentialRecord>>> {
        let client = self.client.clone();

        let mut keys = self.client.store().keys()?;
        keys.sort();
        keys.iter()
            .map(|key| {
                client
                    .store()
                    .get(key)
                    .map(|value| value.map(|value| serde_json::from_slice(&value)))
            })
            .collect::<Result<Option<serde_json::Result<Vec<VerifiableCredentialRecord>>>, _>>()?
            .transpose()
            .map_err(|e| anyhow::anyhow!(e))
            .map(|records| records.map(|records| records.into_iter().map(with_valid_from).collect()))
    }

    pub fn remove(&self, key: Uuid) -> anyhow::Result<Option<Vec<u8>>> {
        let value = self.client.store().delete(key.to_string().as_bytes())?;
        self.commit()?;

        Ok(value)
    }
}

/// Credentials stored before `valid_from` existed get it from their raw credential.
fn with_valid_from(mut record: VerifiableCredentialRecord) -> VerifiableCredentialRecord {
    if record.display_credential.metadata.valid_from.is_none() {
        record.display_credential.metadata.valid_from =
            valid_from(&record.display_credential.format, &record.verifiable_credential);
    }
    record
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[test]
    #[serial_test::serial]
    fn test_stronghold_manager() {
        let path = NamedTempFile::new().unwrap().into_temp_path();
        *STRONGHOLD.lock().unwrap() = path.as_os_str().into();

        let stronghold_manager = StrongholdManager::create("sup3rSecr3t").unwrap();

        let key = Uuid::new_v4();
        let value = "test".as_bytes().to_vec();

        stronghold_manager.insert(key, value).unwrap();

        let value = stronghold_manager.get(key).unwrap().unwrap();
        assert_eq!(value, "test".as_bytes().to_vec());

        stronghold_manager.remove(key).unwrap();

        let value = stronghold_manager.get(key).unwrap();
        assert!(value.is_none());
    }

    /// A wallet created before the ML-DSA-65 key existed gets it at its next unlock, and keeps its other keys.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_wallet_without_the_ml_dsa_key_gets_it_and_keeps_its_other_keys() {
        use identity_kit::keys::KeyStore;

        let path = NamedTempFile::new().unwrap().into_temp_path();
        *STRONGHOLD.lock().unwrap() = path.as_os_str().into();

        let stronghold_manager = StrongholdManager::create("sup3rSecr3t").unwrap();
        stronghold_manager
            .client
            .vault(STRONGHOLD_VAULT_PATH)
            .delete_secret(ML_DSA_65_KEY_ID)
            .unwrap();
        stronghold_manager.commit().unwrap();
        let ed25519 = stronghold_manager
            .public_jwk(&KeyId::new(ED25519_KEY_ID))
            .await
            .unwrap();
        let es256 = stronghold_manager.public_jwk(&KeyId::new(ES256_KEY_ID)).await.unwrap();

        let stronghold_manager = StrongholdManager::load("sup3rSecr3t").unwrap();
        assert!(!stronghold_manager.exists(&KeyId::new(ML_DSA_65_KEY_ID)).await.unwrap());
        assert_eq!(stronghold_manager.generate_missing_keys().unwrap(), [ML_DSA_65_KEY_ID]);

        let stronghold_manager = StrongholdManager::load("sup3rSecr3t").unwrap();
        assert!(stronghold_manager.generate_missing_keys().unwrap().is_empty());
        let ml_dsa = stronghold_manager
            .public_jwk(&KeyId::new(ML_DSA_65_KEY_ID))
            .await
            .unwrap();
        assert_eq!((ml_dsa.kty(), ml_dsa.alg()), ("AKP", Some("ML-DSA-65")));
        assert_eq!(
            stronghold_manager
                .public_jwk(&KeyId::new(ED25519_KEY_ID))
                .await
                .unwrap(),
            ed25519
        );
        assert_eq!(
            stronghold_manager.public_jwk(&KeyId::new(ES256_KEY_ID)).await.unwrap(),
            es256
        );
    }
}
