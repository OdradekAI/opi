//! Crate-private URL joining helper shared by API adapters.
//!
//! The helper only joins an already-resolved base URL and an absolute API
//! path. Provider profiles remain responsible for endpoint selection; this
//! module owns no provider identity, authentication, catalog or transport
//! policy.

/// Join a provider base URL and endpoint path without duplicating slashes.
///
/// Queries on the base URL and path follow the joined path in that order.
pub(crate) fn join_endpoint(base_url: &str, path: &str) -> String {
    let base_url = base_url.split_once('#').map_or(base_url, |(base, _)| base);
    let path = path.split_once('#').map_or(path, |(path, _)| path);
    let (base, base_query) = base_url.split_once('?').unwrap_or((base_url, ""));
    let (path, path_query) = path.split_once('?').unwrap_or((path, ""));
    let base = base.trim_end_matches('/');
    let path = path.strip_prefix('/').unwrap_or(path);
    let mut endpoint = format!("{base}/{path}");
    let mut separator = '?';
    for query in [base_query, path_query]
        .into_iter()
        .filter(|q| !q.is_empty())
    {
        endpoint.push(separator);
        endpoint.push_str(query);
        separator = '&';
    }
    endpoint
}

#[cfg(test)]
mod tests {
    use super::join_endpoint;

    #[test]
    fn joins_without_double_slashes() {
        assert_eq!(
            join_endpoint("https://api.example.com/", "/v1/chat/completions"),
            "https://api.example.com/v1/chat/completions"
        );
        assert_eq!(
            join_endpoint("https://api.example.com/root", "v1/messages"),
            "https://api.example.com/root/v1/messages"
        );
    }

    #[test]
    fn joins_path_before_query_and_preserves_repeated_parameters() {
        assert_eq!(
            join_endpoint(
                "https://api.example.com/openai/v1/?fixture=first&fixture=second#local",
                "/chat/completions?route=settings",
            ),
            "https://api.example.com/openai/v1/chat/completions?fixture=first&fixture=second&route=settings",
        );
    }
}
