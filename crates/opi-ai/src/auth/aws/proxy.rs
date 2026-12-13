//! Builtin Bedrock uses the model's proxy decision for AWS service exchanges.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use secrecy::{ExposeSecret, SecretString};
use url::Url;

use crate::auth::AuthContext;
use crate::http::{HttpClient, ProxyConfig};
use crate::provider::{ProviderError, ProviderErrorSummary};

pub(crate) struct BedrockProxy {
    context: Arc<dyn AuthContext>,
    client: Arc<HttpClient>,
    selected_client: Mutex<Option<(Option<Url>, reqwest::Client)>>,
}

impl BedrockProxy {
    pub(crate) fn new(context: Arc<dyn AuthContext>, client: Arc<HttpClient>) -> Self {
        Self {
            context,
            client,
            selected_client: Mutex::new(None),
        }
    }

    pub(crate) fn select(
        &self,
        target: &str,
        scoped: &BTreeMap<String, SecretString>,
    ) -> Result<Option<Url>, ProviderError> {
        let Ok(target) = Url::parse(target) else {
            return Ok(None);
        };
        let value = |lower: &str, upper: &str| -> Result<Option<String>, ProviderError> {
            for name in [lower, upper] {
                if let Some(value) = scoped.get(name)
                    && !value.expose_secret().trim().is_empty()
                {
                    return Ok(Some(value.expose_secret().to_owned()));
                }
            }
            for name in [lower, upper] {
                if let Some(value) = self
                    .context
                    .env(name)
                    .map_err(|_| config_error("AWS proxy environment could not be read"))?
                    && !value.trim().is_empty()
                {
                    return Ok(Some(value));
                }
            }
            Ok(None)
        };
        let explicit = self.client.proxy_config();
        let no_proxy = match &explicit.no_proxy {
            Some(rules) => Some(rules.clone()),
            None if explicit.url.is_some() => None,
            None => value("no_proxy", "NO_PROXY")?,
        };
        if no_proxy
            .as_deref()
            .is_some_and(|rules| bypasses(&target, rules, explicit.no_proxy.is_some()))
        {
            return Ok(None);
        }
        let proxy = if let Some(proxy) = &explicit.url {
            Some(proxy.clone())
        } else {
            let by_scheme = match target.scheme() {
                "http" => value("http_proxy", "HTTP_PROXY")?,
                "https" => value("https_proxy", "HTTPS_PROXY")?,
                _ => return Ok(None),
            };
            match by_scheme {
                Some(proxy) => Some(proxy),
                None => value("all_proxy", "ALL_PROXY")?,
            }
        };
        let Some(mut proxy) = proxy else {
            return Ok(None);
        };
        if !proxy.contains("://") {
            let scheme = if explicit.url.is_some() {
                "http"
            } else {
                target.scheme()
            };
            proxy = format!("{scheme}://{proxy}");
        }
        Url::parse(&proxy)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
            .map(Some)
            .ok_or_else(|| config_error("AWS proxy must be a valid HTTP or HTTPS URL"))
    }

    pub(crate) fn model_client(
        &self,
        target: &str,
        scoped: &BTreeMap<String, SecretString>,
    ) -> Result<reqwest::Client, ProviderError> {
        let proxy = self.select(target, scoped)?;
        if proxy.is_none() && self.client.proxy_config().url.is_none() {
            return Ok(self.client.client().clone());
        }
        let mut cached = self.selected_client.lock().expect("Bedrock proxy lock");
        if let Some((url, client)) = &*cached
            && *url == proxy
        {
            return Ok(client.clone());
        }
        let client = self
            .client
            .with_proxy_config(ProxyConfig {
                url: proxy.as_ref().map(Url::to_string),
                no_proxy: None,
            })
            .map_err(|_| config_error("AWS model proxy transport could not be configured"))?
            .client()
            .clone();
        *cached = Some((proxy, client.clone()));
        Ok(client)
    }
}

fn bypasses(target: &Url, rules: &str, explicit: bool) -> bool {
    if rules == "*" {
        return true;
    }
    let host = target
        .host_str()
        .unwrap_or_default()
        .trim_matches(['[', ']']);
    let port = target.port_or_known_default();
    rules
        .split(|c: char| c == ',' || c.is_whitespace())
        .any(|rule| {
            if explicit && (rule == "*" || in_subnet(host, rule)) {
                return true;
            }
            let (domain, scoped_port) = if let Some((domain, rest)) =
                rule.strip_prefix('[').and_then(|rule| rule.split_once(']'))
            {
                (
                    domain,
                    rest.strip_prefix(':').and_then(|port| port.parse().ok()),
                )
            } else if let Some((domain, suffix)) = rule.rsplit_once(':')
                && !domain.contains(':')
                && let Ok(port) = suffix.parse()
            {
                (domain, Some(port))
            } else {
                (rule, None)
            };
            if scoped_port.is_some() && scoped_port != port {
                return false;
            }
            let domain = domain
                .trim_start_matches('*')
                .trim_start_matches('.')
                .to_ascii_lowercase();
            !domain.is_empty()
                && (host.eq_ignore_ascii_case(&domain)
                    || host
                        .strip_suffix(&domain)
                        .is_some_and(|prefix| prefix.ends_with('.')))
        })
}

fn in_subnet(host: &str, rule: &str) -> bool {
    let Some((network, length)) = rule.split_once('/') else {
        return false;
    };
    let Ok(length) = length.parse::<u32>() else {
        return false;
    };
    match (host.parse::<IpAddr>(), network.parse::<IpAddr>()) {
        (Ok(IpAddr::V4(host)), Ok(IpAddr::V4(net))) if length <= 32 => {
            length == 0 || u32::from(host) >> (32 - length) == u32::from(net) >> (32 - length)
        }
        (Ok(IpAddr::V6(host)), Ok(IpAddr::V6(net))) if length <= 128 => {
            length == 0 || u128::from(host) >> (128 - length) == u128::from(net) >> (128 - length)
        }
        _ => false,
    }
}

fn config_error(reason: &'static str) -> ProviderError {
    ProviderError::Config(ProviderErrorSummary::attested_static(reason))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_proxy_retains_subnet_bypass_and_ambient_uses_pi_rules() {
        let ipv4 = Url::parse("http://127.0.0.1:4317").unwrap();
        let ipv6 = Url::parse("https://[fd00::1]").unwrap();
        assert!(bypasses(&ipv4, "127.0.0.0/8", true));
        assert!(bypasses(&ipv6, "fd00::/8", true));
        assert!(!bypasses(&ipv4, "127.0.0.0/8", false));
        assert!(bypasses(&ipv4, "127.0.0.1:4317", false));
        assert!(!bypasses(&ipv4, "127.0.0.1:4318", false));
    }
}
