//! An external SDK consumer reads the isolated CLI file and resolves its token.

use std::error::Error;
use std::sync::Arc;

use opi_ai::auth::oauth::builtin_oauth_provider;
use opi_ai::auth::store_oauth::StoreOAuthResolver;
use opi_ai::auth::{
    AuthResolver, AuthScheme, CredentialStore, InMemoryCredentialStore, OAuthCredential,
};
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use time::OffsetDateTime;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let provider = args.next().ok_or("expected provider")?;
    let path = args.next().ok_or("expected isolated profile path")?;
    let profile: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let store = Arc::new(InMemoryCredentialStore::new());
    if let Some(entry) = profile.get(&provider) {
        let access = entry["access"].as_str().ok_or("missing access")?;
        let refresh = entry["refresh"].as_str().ok_or("missing refresh")?;
        let milliseconds = entry["expires"].as_i64().ok_or("missing expiry")?;
        let classifier_ids = entry.get("availableClassifierModelIds").cloned();
        let scopes = entry["scope"]
            .as_str()
            .map(|scope| scope.split_ascii_whitespace().map(str::to_owned).collect());
        let credential = OAuthCredential {
            access: access.to_owned().into(),
            refresh: refresh.to_owned().into(),
            expires_at: Some(OffsetDateTime::from_unix_timestamp_nanos(
                i128::from(milliseconds) * 1_000_000,
            )?),
            account_id: entry["accountId"].as_str().map(str::to_owned),
            client_id: entry["clientId"].as_str().map(str::to_owned),
            base_url: None,
            enterprise_domain: entry["enterpriseUrl"].as_str().map(str::to_owned),
            available_model_ids: entry
                .get("availableModelIds")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?,
            available_classifier_model_ids: classifier_ids
                .map(serde_json::from_value)
                .transpose()?
                .map(Arc::new),
            scopes: scopes.or(entry
                .get("scopes")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?),
        };
        store.write(&provider, &credential.into()).await?;
    }
    let flow = builtin_oauth_provider(&provider).ok_or("unknown fixture provider")?;
    let resolver = StoreOAuthResolver::new(store, &provider, flow);
    match resolver.resolve().await {
        Ok(resolved) => {
            assert_eq!(resolved.scheme, AuthScheme::Bearer);
            let matched =
                profile[&provider]["access"].as_str() == Some(resolved.secret.expose_secret());
            println!("{}", json!({"storedBearer": matched}));
        }
        Err(opi_ai::provider::ProviderError::CredentialNeeded { .. }) => {
            println!("{}", json!({"storedBearer": false}));
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}
