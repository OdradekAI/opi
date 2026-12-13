//! Per-call credential and header values for configured custom routes.

use std::collections::BTreeMap;

use opi_ai::auth::{
    AuthEnv, AuthProvenance, AuthProvenanceSource, AuthResolver, AuthScheme, BoxAuthFuture,
    ChatAuthOptions, ResolvedAuth, ResolvedChatAuth,
};
use opi_ai::provider::{ModelInfo, ProviderError, ProviderErrorSummary};
use secrecy::ExposeSecret;

use super::{CredentialResolver, CustomProviderConfig};

type HeaderConfig = Vec<(String, String)>;
type HeaderOptions = Vec<(String, Option<String>)>;

pub(super) struct ConfiguredAuthResolver {
    resolver: CredentialResolver,
    id: String,
    env_name: String,
    scheme: AuthScheme,
    headers: HeaderConfig,
    model_headers: BTreeMap<String, (opi_ai::WireApi, HeaderConfig)>,
}

impl ConfiguredAuthResolver {
    pub(super) fn new(
        profile: &CustomProviderConfig,
        resolver: CredentialResolver,
        headers: HeaderConfig,
    ) -> Self {
        let model_headers = profile
            .models
            .iter()
            .filter_map(|model| {
                profile
                    .model_headers
                    .get(&model.id)
                    .map(|headers| (model.id.clone(), (model.wire_api, headers.clone())))
            })
            .collect();
        Self {
            resolver,
            id: profile.id.clone(),
            env_name: profile.api_key_env.clone(),
            scheme: profile.auth_scheme.clone(),
            headers,
            model_headers,
        }
    }

    fn credential_needed(&self) -> ProviderError {
        ProviderError::CredentialNeeded {
            provider_id: self.id.clone(),
        }
    }

    async fn resolve_credential(
        &self,
        options: ChatAuthOptions<'_>,
    ) -> Result<ResolvedAuth, ProviderError> {
        let env = options.env;
        if let Some(key) = options.api_key {
            if key.expose_secret().is_empty() {
                return Err(self.credential_needed());
            }
            return Ok(ResolvedAuth {
                env: env.clone(),
                scheme: self.scheme.clone(),
                provenance: AuthProvenance {
                    source: AuthProvenanceSource::Explicit,
                    ..Default::default()
                },
                secret: key.clone(),
                base_url: None,
                account_id: None,
            });
        }
        let (resolved, stored) = self
            .resolver
            .resolve_api_key_with_env(&self.id, &self.env_name, env)
            .await
            .map_err(|_| {
                ProviderError::Config(ProviderErrorSummary::from_untrusted(
                    "credential store error",
                ))
            })?
            .ok_or_else(|| self.credential_needed())?;
        let selected_env = stored.map_or_else(AuthEnv::new, |credential| {
            let mut combined = credential.env().clone();
            combined.extend(
                env.iter()
                    .map(|(name, value)| (name.clone(), value.clone())),
            );
            combined
        });
        Ok(ResolvedAuth {
            env: selected_env,
            scheme: self.scheme.clone(),
            provenance: resolved.provenance(),
            secret: resolved.value,
            base_url: None,
            account_id: None,
        })
    }
}

impl AuthResolver for ConfiguredAuthResolver {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(self.resolve_credential(ChatAuthOptions::default()))
    }

    fn resolve_scoped_chat<'a>(
        &'a self,
        model: Option<&'a ModelInfo>,
        env: &'a AuthEnv,
    ) -> BoxAuthFuture<'a, Result<ResolvedChatAuth, ProviderError>> {
        self.resolve_chat_lookup(
            model,
            ChatAuthOptions {
                env,
                ..Default::default()
            },
        )
    }

    fn resolve_chat_lookup<'a>(
        &'a self,
        model: Option<&'a ModelInfo>,
        options: ChatAuthOptions<'a>,
    ) -> BoxAuthFuture<'a, Result<ResolvedChatAuth, ProviderError>> {
        Box::pin(async move {
            let auth = self.resolve_credential(options).await?;
            let environment = self.resolver.env_lookup();
            let mut ambient = BTreeMap::new();
            let mut value_for = |name: &str| {
                options
                    .env
                    .get(name)
                    .or_else(|| auth.env.get(name))
                    .map(ExposeSecret::expose_secret)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        ambient
                            .entry(name.to_owned())
                            .or_insert_with(|| environment(name).filter(|value| !value.is_empty()))
                            .clone()
                    })
            };
            let headers = resolve_headers(&self.headers, &mut value_for)?;
            let model_headers = if let Some(model) = model
                && let Some((wire, headers)) = self.model_headers.get(&model.id)
                && *wire == model.wire_api
            {
                resolve_headers(headers, &mut value_for)?
            } else {
                Vec::new()
            };
            Ok(ResolvedChatAuth::new(auth, headers).with_configured_model_headers(model_headers))
        })
    }
}

fn resolve_headers(
    headers: &[(String, String)],
    mut lookup: impl FnMut(&str) -> Option<String>,
) -> Result<HeaderOptions, ProviderError> {
    headers
        .iter()
        .map(|(name, template)| {
            let value = expand_template(template, &mut lookup).map_err(|missing| {
                ProviderError::Config(ProviderErrorSummary::sanitized(format!(
                    "configured header '{name}' requires environment variable '{missing}'"
                )))
            })?;
            Ok((name.clone(), Some(value)))
        })
        .collect()
}

fn is_env_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_env_continuation(byte: u8) -> bool {
    is_env_start(byte) || byte.is_ascii_digit()
}

fn expand_template(
    template: &str,
    mut lookup: impl FnMut(&str) -> Option<String>,
) -> Result<String, &str> {
    // A leading bang is ordinary TOML header text. This parser only expands environment values.
    if template.starts_with('!') {
        return Ok(template.to_owned());
    }
    let mut output = String::with_capacity(template.len());
    let mut remaining = template;
    while let Some((literal, after)) = remaining.split_once('$') {
        output.push_str(literal);
        remaining = after;
        match after.as_bytes().first().copied() {
            Some(b'$' | b'!') => {
                output.push_str(&after[..1]);
                remaining = &after[1..];
            }
            Some(b'{') if let Some(end) = after.find('}') => {
                let name = &after[1..end];
                if name.bytes().next().is_some_and(is_env_start)
                    && name.bytes().all(is_env_continuation)
                {
                    output.push_str(&lookup(name).ok_or(name)?);
                } else {
                    output.push('$');
                    output.push_str(&after[..=end]);
                }
                remaining = &after[end + 1..];
            }
            Some(start) if is_env_start(start) => {
                let length = after
                    .bytes()
                    .take_while(|&byte| is_env_continuation(byte))
                    .count();
                let (name, tail) = after.split_at(length);
                output.push_str(&lookup(name).ok_or(name)?);
                remaining = tail;
            }
            _ => output.push('$'),
        }
    }
    output.push_str(remaining);
    Ok(output)
}
