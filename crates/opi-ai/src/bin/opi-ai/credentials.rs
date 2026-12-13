use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use opi_ai::auth::OAuthCredential;
use secrecy::ExposeSecret;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const AUTH_FILE: &str = "auth.json";

pub(super) fn save(
    path: &Path,
    id: &str,
    credential: &OAuthCredential,
) -> Result<(), Box<dyn Error>> {
    let entry = encode_credential(id, credential)?;

    // Lock a stable file across the read and rename so another invocation
    // can merge against the new inode. The OS releases it on process exit.
    let lock = private_file()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_file_name(".auth.json.lock"))?;
    lock.lock()?;
    let mut entries = read_entries(path)?;
    entries.insert(id.to_owned(), entry);
    let contents = serde_json::to_vec_pretty(&entries)?;

    let temporary = path.with_file_name(format!(".{AUTH_FILE}.{}.tmp", Uuid::new_v4()));
    let mut file = private_file()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let written = file.write_all(&contents).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result?;
    Ok(())
}

fn private_file() -> OpenOptions {
    let options = OpenOptions::new();
    #[cfg(unix)]
    let options = {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = options;
        options.mode(0o600);
        options
    };
    options
}

fn read_entries(path: &Path) -> Result<Map<String, Value>, Box<dyn Error>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => return Err(error.into()),
        Ok(metadata) if !metadata.is_file() => {
            return Err("auth.json must be a regular file".into());
        }
        Ok(_) => {}
    }
    // Do not discard existing credentials when the file is unreadable or malformed.
    serde_json::from_slice(&fs::read(path)?)
        .map_err(|_| "auth.json must contain a JSON object".into())
}

fn encode_credential(id: &str, credential: &OAuthCredential) -> Result<Value, Box<dyn Error>> {
    let expiry = credential
        .expires_at
        .ok_or("OAuth credential has no expiry")?;
    // Pi records a refresh buffer in its file. The SDK retains service expiry.
    let margin_ms = match id {
        "anthropic" | "github-copilot" | "xai" => 300_000,
        "openai" => 180_000,
        "radius" => 60_000,
        _ => 0,
    };
    let expires = if id == "openrouter" {
        9_007_199_254_740_991_i64
    } else {
        i64::try_from(expiry.unix_timestamp_nanos().div_euclid(1_000_000))? - margin_ms
    };
    let mut entry = Map::from_iter([
        ("type".to_owned(), json!("oauth")),
        (
            "access".to_owned(),
            json!(credential.access.expose_secret()),
        ),
        (
            "refresh".to_owned(),
            json!(credential.refresh.expose_secret()),
        ),
        ("expires".to_owned(), json!(expires)),
    ]);
    if let Some(scopes) = &credential.scopes {
        if id == "radius" {
            entry.insert("scope".to_owned(), json!(scopes.join(" ")));
        } else {
            entry.insert("scopes".to_owned(), json!(scopes));
        }
    }
    for (key, value) in [
        (
            "accountId",
            credential.account_id.as_deref().map(Value::from),
        ),
        ("clientId", credential.client_id.as_deref().map(Value::from)),
        (
            "enterpriseUrl",
            credential.enterprise_domain.as_deref().map(Value::from),
        ),
        (
            "availableModelIds",
            credential
                .available_model_ids
                .as_deref()
                .map(|value| json!(value)),
        ),
        (
            "availableClassifierModelIds",
            credential
                .available_classifier_model_ids
                .as_deref()
                .map(|ids| json!(ids)),
        ),
    ] {
        if let Some(value) = value {
            entry.insert(key.to_owned(), value);
        }
    }
    Ok(Value::Object(entry))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic() -> OAuthCredential {
        OAuthCredential {
            access: "synthetic-access".into(),
            refresh: "synthetic-refresh".into(),
            expires_at: Some(time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap()),
            base_url: None,
            account_id: None,
            client_id: None,
            enterprise_domain: None,
            available_model_ids: None,
            available_classifier_model_ids: None,
            scopes: None,
        }
    }

    #[test]
    fn file_envelope_keeps_pi_milliseconds_and_login_metadata() {
        let mut credential = synthetic();
        credential.client_id = Some("issued-client".into());
        credential.scopes = Some(vec!["api.responses.write".into()]);
        let encoded = encode_credential("openai", &credential).unwrap();
        assert_eq!(
            encoded,
            json!({
                "type": "oauth",
                "access": "synthetic-access",
                "refresh": "synthetic-refresh",
                "expires": 1_799_999_820_000_i64,
                "clientId": "issued-client",
                "scopes": ["api.responses.write"],
            })
        );
        let credential = synthetic();
        assert_eq!(
            encode_credential("openrouter", &credential).unwrap()["expires"],
            9_007_199_254_740_991_i64,
        );
        assert_eq!(
            encode_credential("radius", &credential).unwrap()["expires"],
            1_799_999_940_000_i64,
        );
    }

    #[test]
    fn copilot_login_file_distinguishes_missing_and_empty_classifier_lists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(AUTH_FILE);
        let mut credential = synthetic();
        credential.available_model_ids = Some(vec!["gpt-6-luna".into()]);
        for ids in [
            None,
            Some(vec![]),
            Some(vec!["gpt-6-luna-decisions".into()]),
        ] {
            credential.available_classifier_model_ids = ids.clone().map(Into::into);
            save(&path, "github-copilot", &credential).unwrap();
            let entries = read_entries(&path).unwrap();
            let saved = &entries["github-copilot"];
            assert_eq!(saved["availableModelIds"], json!(["gpt-6-luna"]));
            assert_eq!(
                saved.get("availableClassifierModelIds").cloned(),
                ids.map(|ids| json!(ids))
            );
        }
    }

    #[test]
    fn concurrent_logins_merge_and_bad_local_data_survives() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(AUTH_FILE);
        fs::write(&path, br#"{"other":{"unknown":true}}"#).unwrap();

        std::thread::scope(|scope| {
            scope.spawn(|| save(&path, "kimi-coding", &synthetic()).unwrap());
            scope.spawn(|| save(&path, "meta", &synthetic()).unwrap());
        });
        let entries = read_entries(&path).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries["other"]["unknown"], true);
        assert_eq!(entries["kimi-coding"]["type"], "oauth");
        assert_eq!(entries["meta"]["type"], "oauth");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        for malformed in [b"{bad".as_slice(), b"null", b"[]"] {
            fs::write(&path, malformed).unwrap();
            assert!(save(&path, "radius", &synthetic()).is_err());
            assert_eq!(fs::read(&path).unwrap(), malformed);
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
