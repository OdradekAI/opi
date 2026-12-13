# Connect a provider

[简体中文](provider-auth.zh.md) · [SDK quick start](../README.md#quick-start)

## Choose a provider and credential source

In an existing `Models` collection, use `provider_ids()` to find registered
provider IDs and `get_models(Some(id))` to list that provider's chat models.
For the built-ins, `opi_ai::providers::builtin_profile(id)` exposes the
default endpoint, the usual `api_key_env` name, and whether OAuth is
supported. Use the provider ID from that profile, such as `google-vertex`
or `amazon-bedrock`.

| Provider | How to configure credentials and the endpoint |
| --- | --- |
| `anthropic` | Set `ANTHROPIC_AUTH_TOKEN` (Bearer), `ANTHROPIC_OAUTH_TOKEN` (API key), or `ANTHROPIC_API_KEY`. The SDK tries those variables in that order. For workload identity, supply `ANTHROPIC_FEDERATION_RULE_ID`, `ANTHROPIC_ORGANIZATION_ID` and `ANTHROPIC_IDENTITY_TOKEN_FILE`. |
| `openai` | Set `OPENAI_API_KEY` or use a stored ChatGPT OAuth credential for Responses chat. The Decisions classifier requires an API key. |
| `openai-codex` | Use the legacy Codex OAuth flow with `Models::login`. |
| `github-copilot` | Use `Models::login` or set `COPILOT_GITHUB_TOKEN`. A stored OAuth credential supplies the account endpoint and separate chat and classifier model lists. Built-in classifiers use `/v1/decisions` and `/v1/systemone` on that endpoint. |
| `azure` | Set `AZURE_OPENAI_API_KEY` and `AZURE_OPENAI_BASE_URL` or `AZURE_OPENAI_RESOURCE_NAME`. Set `AZURE_OPENAI_DEPLOYMENT_NAME_MAP` to comma-separated `model-id=deployment` pairs when the names differ. `AZURE_OPENAI_API_VERSION` is optional. |
| `amazon-bedrock` | Use an AWS profile, the standard AWS credential chain, or `AWS_BEARER_TOKEN_BEDROCK`. The selected model's catalog region is the default. You can select a region through the AWS configuration or `AWS_REGION`. Choose a model ID or inference profile available in that region. |
| `google-vertex` | Set `GOOGLE_CLOUD_API_KEY` for Vertex AI Express. For Application Default Credentials, set `GOOGLE_CLOUD_PROJECT` (or `GCLOUD_PROJECT`) and `GOOGLE_CLOUD_LOCATION`. |
| `cloudflare-workers-ai` and `cloudflare-ai-gateway` | Set `CLOUDFLARE_API_KEY` and `CLOUDFLARE_ACCOUNT_ID`. For the gateway, also set `CLOUDFLARE_GATEWAY_ID`. |
| `qwen-token-plan` and `qwen-token-plan-cn` | Set `QWEN_TOKEN_PLAN_TEAM_API_KEY` or `QWEN_TOKEN_PLAN_TEAM_CN_API_KEY` for the corresponding region. The SDK also accepts `QWEN_TOKEN_PLAN_API_KEY` or `QWEN_TOKEN_PLAN_CN_API_KEY`, respectively. |
| `qwen-token-plan-individual` and `qwen-token-plan-individual-cn` | Set `QWEN_TOKEN_PLAN_INDIVIDUAL_API_KEY` or `QWEN_TOKEN_PLAN_INDIVIDUAL_CN_API_KEY` for the corresponding region. The SDK falls back to the same regional legacy variables as the team plans. |
| `radius` | Set `RADIUS_API_KEY` or use `Models::login`. See [Radius gateway catalog](#radius-gateway-catalog) for refresh behavior. |

`register_builtin` takes the `AuthContext` and `HttpClient` your application
chooses. Use `AmbientAuthContext` to read from the process at call time.
If you supply a custom context, also call `Models::set_auth_context` with it
before registration. To change an endpoint, set
`BuiltinOverrides::base_urls` by provider ID or use the dedicated Azure,
Vertex and AWS fields on `BuiltinOverrides`. For a new provider ID or local
endpoint, use [a compatible endpoint](providers.md#connect-a-compatible-endpoint).

Providers with multiple protocols use the selected model's API and base URL.
For example, OpenRouter uses `/api` for Anthropic Messages and `/api/v1` for
OpenAI Completions. Built-in Messages routes add `beta=true` to the HTTP query.

Cloudflare chat routes expand `{CLOUDFLARE_ACCOUNT_ID}` and
`{CLOUDFLARE_GATEWAY_ID}` in the selected model's base URL path from the
resolved scope. Custom paths can use these placeholders more than once. The
Workers AI REST route sends `Authorization: Bearer …`. The AI Gateway
routes send `cf-aig-authorization: Bearer …`.

Azure resource roots, `/openai`, and `/openai/v1/responses` resolve to
`/openai/v1`. If the configured endpoint already uses `/openai/v1`, its
query parameters and port are preserved. Responses appends `/responses` to
the resolved base. For a custom gateway that expects `/gateway/responses`,
configure `/gateway` as the base path. The selected API version overrides
any `api-version` in the URL.

Azure Responses derives `prompt_cache_key` from `Request::session_id`, up to
64 Unicode code points. The generated key is omitted when the model's
`promptCacheKeyMode` is `disabled` or the request uses `CacheRetention::Disabled`.
An explicit `prompt_cache_key` in sampling parameters overrides the generated
value. Azure sends no automatic affinity headers or cache retention fields.

On a failed Bedrock response, the assistant partial can carry a
`bedrock_response_failure` diagnostic with reason `request_id`. Its
`detail` contains the bounded request identifier from the service header.

### Anthropic subscription and workload identity

Anthropic subscription credentials send the Pi 1.6.1 Claude Code identity
(`claude-cli/2.1.322` and `x-app: cli`). `ANTHROPIC_AUTH_TOKEN` supplies a
plain Bearer credential. API keys and that Bearer credential take precedence
over environment-based workload identity.

The federation exchange posts a JWT bearer grant to `/v1/oauth/token` under
the selected Anthropic base. It requires HTTPS or HTTP loopback. Set
`ANTHROPIC_SERVICE_ACCOUNT_ID` and `ANTHROPIC_WORKSPACE_ID` to include those
IDs in the grant. The adapter reuses the access token according to its expiry.
A failed exchange ends the call with a redacted auth error and retains the
service request ID when available. A generation 401 invalidates the token so
the next call exchanges a fresh assertion.

### AWS profile and metadata credentials

The built-in Auto chain accepts a call-scoped key as a Bedrock bearer token.
An explicitly empty key skips the store and continues through the native
chain. Call-scoped values overlay the stored scope when the store is selected.
An explicit `BuiltinAwsConfig::selection` controls the source. When the
native chain resolves scoped values, fields supplied by `BuiltinAwsConfig::scoped`
take precedence over environment values. An incomplete SigV4 pair fails within
its scoped source.

The native Bedrock chain looks for IAM Identity Center tokens in
`~/.aws/sso/cache`, using the home supplied by `AuthContext`. Run AWS SSO
login outside the SDK to populate the cache. A profile with a named
`sso_session` uses that name as the cache key. An inline profile uses its
start URL with its original casing.

Set `AWS_EC2_METADATA_SERVICE_ENDPOINT` or put
`ec2_metadata_service_endpoint` in the shared AWS profile. The environment
override wins. The metadata provider selects its profile through `AWS_PROFILE`
and defaults to `default`. The mode is `IPv4` or `IPv6` when no endpoint is
set. Migrate the old `AWS_METADATA_SERVICE_ENDPOINT` name to
`AWS_EC2_METADATA_SERVICE_ENDPOINT`. `AWS_EC2_METADATA_V1_DISABLED=true`
prevents fallback to IMDSv1.

Built-in Bedrock selects the proxy for the model endpoint and applies the
same route to STS, SSO and SSO OIDC. ECS and IMDS use direct connections.
The credential client verifies TLS independently and refuses redirects.
The host can set `AWS_ENDPOINT_URL_STS`, `AWS_ENDPOINT_URL_SSO` and
`AWS_ENDPOINT_URL_SSO_OIDC` for those services. These overrides require HTTPS
or HTTP loopback. See [proxy and TLS configuration](transport.md#configure-a-proxy-or-custom-ca).

To trust a private CA for AWS credential exchanges, build a
`ReqwestSourceTransport::with_extra_roots_pem(pem, service_proxy)` and pass it
in `BuiltinAwsConfig::transport`. The optional proxy is explicit for these
service requests. ECS and IMDS still connect directly. Configure the model's
trust and client identity on its own client.

Built-in Bedrock uses the selected AWS profile for both model retry settings.
The lookup selects the explicit profile, the
credential-scoped `AWS_PROFILE`, the host `AWS_PROFILE`, or `default`, in
that order. The registered `AuthContext` supplies the shared file paths via
`AWS_CONFIG_FILE` and `AWS_SHARED_CREDENTIALS_FILE`, with defaults under
`~/.aws`. For that profile, each nonempty `max_attempts` or `retry_mode`
entry in `config` wins over the matching entry in `credentials`. A parseable
host `AWS_MAX_ATTEMPTS` or any present host `AWS_RETRY_MODE` overrides its
profile entry. Missing settings use the default budget of three and
`standard` mode. A named profile uses its own settings.
[Retry policy and TLS failure](transport.md#configure-a-proxy-or-custom-ca)

### Vertex Application Default Credentials

The built-in resolver accepts a call-scoped key for Vertex Express. Call
scope can also supply the ADC file, project and location. An explicit key
bypasses the store. Otherwise the saved credential's key field, the
call-scoped `GOOGLE_CLOUD_API_KEY`, and the host key are considered in that
order. An empty key or an ADC marker selects ADC. The normal streaming
endpoint rejects `auth_tokens/` keys for the Live API before sending a
model request.

ADC selects `GOOGLE_APPLICATION_CREDENTIALS` from the call, the selected
saved credential, or the host. With no explicit file, it reads
`application_default_credentials.json` from `CLOUDSDK_CONFIG`, or from
`%APPDATA%\gcloud` on Windows and `$HOME/.config/gcloud` elsewhere.
Errors in the selected file surface on the call. `check_auth` checks
configuration without exchanging a token.

For a custom model endpoint on the SDK built-in, use
`BuiltinOverrides::vertex_auth.base_url` or `base_urls["google-vertex"]`.
The dedicated Vertex field takes precedence. Both Express and ADC use this
base as the collection scope. The route adds `/v1` when the path has no API
version segment and appends `/publishers/google/models/{id}:streamGenerateContent`.
If a gateway needs an ADC project and location in the URL, include
`/v1/projects/{project}/locations/{location}` in the configured base.
Without a custom collection, the SDK uses the host's
`GOOGLE_VERTEX_BASE_URL` as an endpoint prefix and adds `/v1` and the ADC
project and location. With neither setting, Express and ADC `global` use
`aiplatform.googleapis.com`, ADC `us` and `eu` use
`aiplatform.{location}.rep.googleapis.com`, and named regions use
`{location}-aiplatform.googleapis.com`.

A complete model ID such as
`projects/project/locations/global/publishers/google/models/gemini-2.5-flash`
supplies the resource path after the API version. Express keeps its configured
host and key. ADC keeps its configured host and credential scope. For a
gateway, keep any gateway prefix in the base and put the model's project and
location in the ID.

The built-in default ADC owner acquires an access token for each new logical
call before the model payload callback. An injected `BuiltinVertexConfig::adc`
keeps its owner's reuse policy. Cancellation stops ordinary exchanges.
An already started refresh that can rotate the credential can finish and
commit the replacement in memory after the cancelled call returns.
The default credential client reads the host proxy variables independently
of the model client. Proxied HTTP and HTTPS credential requests both use
CONNECT. The client follows same-origin token redirects for up to 20
hops. A different scheme, host or port blocks the token exchange before
credentials reach the redirect target. A cross-origin source GET removes
protected headers such as `Authorization`. Local metadata uses a direct
route, including link-local ADC URL sources. Certificate ADC presents its
client certificate only to STS, using a dedicated TLS configuration.
[Proxy and TLS configuration](transport.md#configure-a-proxy-or-custom-ca)

To trust a private CA for ordinary ADC exchanges, give an `AdcNativeOwner`
a `ReqwestAdcTransport::with_extra_roots_pem(pem, proxy)` and pass the owner
in `BuiltinVertexConfig::adc`. This transport reads its proxy from the
explicit argument and keeps its own trust settings. A model client CA never
grants trust for an ADC exchange.

## Check, store, and resolve credentials

`Models::new` starts with an in-memory `CredentialStore`. For the built-in
key/OAuth providers, a stored credential takes precedence over environment
credentials. Scoped values on `ApiKeyCredential` can supply provider-specific
configuration through that provider's `AuthContext`.

- Call `check_auth(id).await` to check the configured source without refreshing
  it. `Ok(None)` means the provider or its configuration is missing. A source
  failure is returned as an error. An expired OAuth token can still count as
  configured.
- Call `get_available(Some(id)).await` for chat, or `get_available_of_type`
  for one operation. These methods check configuration and account access
  metadata. For chat, a stored empty list of model IDs hides all chat models
  for that account. The provider makes the final access decision.
- Call `get_auth(id, overrides).await` to resolve a credential. An unconfigured
  source returns `Ok(None)`. A live OAuth resolver can refresh it. For an
  explicit source, set exactly one of `AuthResolutionOverrides::api_key`,
  `bearer`, or `aws_sigv4`. For a typed
  chat adapter, pass the returned `ResolvedAuth` to `Models::stream_direct`
  or `complete_direct`. Use `extra_headers` for application headers.
- Call `get_chat_auth(id, model, &env, &cancel).await` to inspect a chat
  credential and its editable header options. Pass `None` for provider-only
  settings or `Some(record.info())` to include the model's headers.
  `auth::AuthEnv` holds call-scoped values for sources that accept them.
  `Request::with_auth_env` supplies those values to the same resolver when
  sending a chat request. The lookup can be cancelled. It sends no chat
  request and runs no request transforms. Treat returned values as sensitive.
  For Bedrock and Vertex this resolves usable native credentials and can
  contact credential services. Use `check_auth` for a configuration check
  of the registered source.
- Use `get_chat_auth_with_options(id, model, options, &cancel).await` with
  `ChatAuthOptions` to pass a candidate key to a supporting API-key method.
  The method can require scoped fields such as `CLOUDFLARE_ACCOUNT_ID`.
  Providing a key skips the store read when that method is available. An
  OAuth-only route uses its stored credential. Built-in key and OAuth
  methods check the stored credential's type before resolving it. The native
  Bedrock and Vertex resolvers report an auth error for a stored OAuth token.
- Use `Request::with_auth_api_key` to supply the candidate for one Models
  chat call. The selected resolver can apply it and still resolve scoped
  fields. The prepared credential is reused across retries. The provider
  controls authentication headers and endpoint selection, and direct calls
  use their injected `ResolvedAuth` binding.
- A store-owned OAuth query returns an access token with sufficient lifetime
  from a read. It refreshes in a serialized mutation when the remaining
  lifetime is at or below five minutes or a larger requested
  `ChatAuthOptions::min_oauth_validity`, plus the flow's `refresh_margin()`.
  GitHub Copilot adds five minutes and keeps the actual service expiry in
  storage. Ordinary requests refresh within ten minutes of that expiry.
  An explicitly requested minimum with that margin also applies to the
  acknowledged refresh result. A short-lived result can fail the lookup
  after the rotated credential has been saved. Cancelling a query stops
  waiting while a refresh that has already started can finish.
  Custom resolvers can implement `AuthResolver::resolve_chat_lookup` to
  support these options.
- Call `set_credential_store` to supply your own shared or persistent store.
  `Models::login(id, presenter)` uses your `LoginPresenter` for the interaction
  and waits for the credential write. For a configured built-in flow, a
  presenter that has already cancelled returns before the first prompt or
  callback bind. `logout(store, id)` deletes the local entry in the supplied
  store. Revoke remote tokens with the provider.

If you drop the waiter for a submitted write, the store can continue the
write. Wait for its result or use the store's `mutation_barrier` to observe
settlement before runtime shutdown.

### Codex OAuth transport

The built-in `openai-codex` flow uses the proxy and TLS trust source from the
`HttpClient` supplied to `register_builtin`. The token exchange and refresh
use HTTP/1.1 with redirects disabled and without the model's mTLS identity.
Embedded applications can configure the same policy for a custom registry
with `CodexOAuthProvider::with_model_transport`. Use `with_http_client`
to supply a separate credential client. The Coding Agent imports saved
Pi OAuth on first use. [Product migration](../../opi-coding-agent/README.md#migrating-a-pi-openai-codex-account)

### Copilot account catalog

All three Copilot chat APIs send tokens as Bearer credentials. Built-in chat
returns a typed `CredentialRevoked` on HTTP 401/403 for a stored OAuth grant
and `AuthFailed` for a static token. Either result ends the request and leaves
credential storage available to the host's account flow.

Copilot OAuth login and token refresh read the account's `/models`.
The SDK records classifier IDs separately from chat picker IDs. It takes
`decisions` entries whose policy is not disabled after excluding entries
that explicitly disable tool calls. A successful refresh saves both lists
with the new token. A failed refresh preserves the previous credential.

`get_available_classifiers(Some("github-copilot"))` and
`get_available_of_type(CatalogOperation::Classifier, ...)` intersect the
account list with registered classifier records. A missing list in a legacy
credential or API key leaves the registered classifiers visible. An empty
list yields zero classifiers. These reads perform no refresh. The aggregate
`get_all_available` uses one built-in credential snapshot per provider across
operations. Direct classifier lookup stays available, and the remote endpoint
authorizes explicit requests.

Rust hosts that construct `OAuthCredential` or `Credential::OAuthToken`
directly can set `available_classifier_model_ids: None` for credentials
without classifier metadata.

## Standalone OAuth CLI

Install the development command from an opi source checkout with the
`oauth-store` feature.

```sh
cargo install --path crates/opi-ai --bin opi-ai --locked --no-default-features --features oauth-store
opi-ai list
opi-ai login
opi-ai login anthropic
opi-ai login anthropic --browser
opi-ai login openai-codex --no-browser
```

`list` lists built-in OAuth providers. `login` accepts a provider ID or
prompts for a choice. Help, the provider list, and login prompts go to stdout.
Invalid commands, invalid selections, and login failures go to stderr with
exit status 1. Closing input before answering a provider or login-method
selection ends the command with status 0.

`login` normally shows the method menu and prints sign-in links. Pass
`--browser` to choose the browser method when available and open the sign-in
or device verification address with the system launcher. The link is still
printed if the launcher fails. `--no-browser` selects the alternative method
when the provider offers one and prints the link for manual use. In either
explicit mode, Ctrl+C exits with status 1 and leaves any previously saved
credential intact. For a private CA, set `NODE_EXTRA_CA_CERTS` to a PEM bundle
for this `opi-ai` process. This adds roots to its OAuth HTTP client.

A successful login saves a Pi-style OAuth entry to `auth.json` in the
current directory. It preserves other entries and reports success after the
file replacement. The command keeps malformed files for recovery. It uses
`.auth.json.lock` to coordinate writes from concurrent `opi-ai` processes.
The file contains access and refresh tokens. On filesystems that honor Unix
permissions, it is created with mode `0600`. On Windows and mounts that use
Windows access controls, put it in a directory restricted to your account.
The Copilot entry writes `availableClassifierModelIds` when the account list
is known, including an empty list.
Radius stores the granted scopes as `scope`, a space-delimited string.

The SDK starts with its own credential store, and the coding agent uses a
product-managed store. To manage an SDK login in code, use `Models::login` with
your store. `auth::oauth::builtin_oauth_provider` also constructs one built-in
flow without a model catalog for hosts managing their own login and storage.
For OpenAI direct login, supply the installation ID to
`OpenAiChatGptOAuthProvider::production`.

The shared OAuth callback serves UTF-8 HTML with `Cache-Control: no-store`.
Hosts can use `auth::oauth::page` to render confirmation or error pages.
The renderers escape the message and optional detail as text. Opi's callback
pages use local status messages and keep provider diagnostics in the login
result.

OpenRouter's PKCE callback decodes the code before sending it to the key
endpoint. The browser response waits for the exchange and reports success or
a redacted failure. Cancellation during the exchange closes the pending
callback and returns without a new credential. The returned OpenRouter access
value is a permanent API key.

For Kimi OAuth, the CLI reads `KIMI_CODE_OAUTH_HOST`, then `KIMI_OAUTH_HOST`
if the first is empty or absent. An override uses HTTPS or loopback HTTP.

## Offline bundled model catalog

Use `Catalog::builtin()` with `catalog-bundled` to read the packaged model data
without constructing a client. `Catalog::model` takes a provider, operation
and bare ID because the same ID can appear in both chat and image catalogs.
Use `Models::get_models_of_type` to see what the current collection has
registered or restored. `providers::builtin_profile` also works without a
transport feature.

`Catalog::from_bytes` verifies opi bundles with bundle schema 2 and model-data
schema 1. Use `catalog.provenance().revision` to identify the verified contents.
[Catalog maintenance in the opi repository](../resources/catalog/README.md)

## Refresh a dynamic catalog

Attach `ModelsStore::open(cache_path)?` via `models.set_models_store(store)`
to persist last-known catalogs. Call `Models::refresh` explicitly. Use
`allow_network: false` to restore cached records without resolving credentials.
The default allows network work for all active providers. Inspect
`RefreshReport::status()` for the round and `entries()` for per-provider
failures. A failed refresh retains the last usable catalog. An authoritative
empty update removes the previous entries.

Selected providers fetch concurrently. With the default instance-local
catalog, each independent provider publishes as it finishes. To share an
in-memory catalog across collections, clone an `InMemoryModelsStore` and
attach it with `models.set_in_memory_models_store(store)`. A clone can read
acknowledged entries through `snapshot()` while a refresh is pending.
Cancelling the refresh preserves acknowledged entries and discards pending work.
Successful native provider refreshes record the local check time in
`ModelsStoreEntry::checked_at`.

A file-backed `ModelsStore` commits one atomic revision. A refresh round
with a selected aggregate `DynamicCatalogSource` also publishes one
snapshot so that the source's overlay is applied to the chosen providers
together.

### OpenRouter account catalog

Call `catalog::personalize_openrouter_catalog` with owned catalog rows, the
OpenRouter `/api/v1` base (or a regional equivalent), and the selected key.
The helper matches chat records against `/models/user`, applies the account
limits and prices, and returns the image and classifier rows unchanged. If
input and output prices are known, omitted cache rates count as zero. Missing
or placeholder input/output prices remain unknown.

Use `CatalogModel::parse` to validate complete source rows before passing them
to the helper. The caller owns scheduling and stores any returned snapshot
under the corresponding key and endpoint.

### Radius gateway catalog

Simple chat calls forward the requested reasoning level and leave an omitted
`maxTokens` to the gateway. Use `Request::with_auth_env` to set
`PI_CACHE_RETENTION=long` for a call. Explicit `Request::cache_retention` takes
precedence over the environment.

Radius OAuth uses the configured gateway's origin for discovery at `/v1/oauth`,
device authorization at `/v1/oauth/device`, and exchange at `/v1/oauth/token`.
Gateways used with `RadiusOAuthProvider::new_with_gateway` serve these paths at
the origin root. A host's login cancellation stops method selection or browser
discovery before those steps can start a later exchange.

The discovered browser endpoint and device verification URI must be absolute
HTTP(S) URLs. Radius normalizes them before presenting either link. Browser
login replaces the endpoint query with the OAuth parameters and keeps its
fragment. An invalid link ends the login before presentation or token exchange.

Radius completes the token exchange before replying to the browser callback.
Success returns HTTP 200. An exchange failure returns HTTP 502 with a fixed
message. The callback response closes its connection so a later login can use
a fresh connection to the same loopback port.

Radius adds 60 seconds to the chat auth reuse window and to an explicit
minimum lifetime after refresh. This also applies to custom Radius provider IDs.
`expires_at` stores the gateway's actual expiry. A default lookup can use a
short-lived refreshed access token while it remains valid after the store
acknowledges the write.

The default Radius gateway starts with bundled models. A custom gateway
starts empty and restores a cache only for the same origin. After registration,
the following function refreshes only Radius. At startup, pass `false` for
offline restore. For a user-requested network refresh, pass `true` to fetch
the gateway configuration with its configured credentials.

Catalog refresh reuses a stored OAuth credential while its actual expiry is
more than 60 seconds away. Once it reaches that margin, the SDK rotates the
credential and waits for the store to acknowledge the write before requesting
`GET /v1/config`. A still-valid short-lived token can serve that request.
Cancelling with `Models::refresh_with` stops waiting and prevents later catalog
publication. A rotation already in progress can still save the new credential.
If the exchange or credential write fails, the previous catalog remains available.
Refreshes on separate Models instances that share a store serialize OAuth
rotation through their shared credential store. A late response cannot
replace a catalog that has already advanced the shared `ModelsStore` revision.

To migrate a catalog cached inside an old Pi Radius OAuth entry, pass the
JSON object stored under `radius` to
`models.import_radius_catalog(&pi_radius_credential_json).await?` after
registering the builtin gateway. With an attached `ModelsStore`, the call
persists the imported chat models before making them available. It skips
unusable rows and accepts only an advertised base at the registered gateway
origin. An existing cache, including an empty one, takes precedence. The
call uses the supplied bytes without reading or writing native credentials
or making a network request. The host configures access to Radius separately.

For an existing Pi `models-store.json`, pass its `radius` entry to
`Models::import_radius_models_store`. It accepts same-origin chat and
classifier rows and preserves an explicitly empty directory. Use
`providers::collection::register_builtin_radius` to register Radius on its
own. The coding agent uses these interfaces during profile migration.
[Product migration](../../opi-coding-agent/README.md#migrating-a-pi-radius-profile)

The refreshed catalog can include both chat and classifier records. Select
classifiers with `Models::classifier_model("radius", id)` or discover them with
`Models::get_available_classifiers(Some("radius"))`. Radius classification
uses the configured credentials and sends `POST /decision` under the
gateway's advertised base URL.

```rust
use opi_ai::{Models, ModelsError, ModelsRefreshOptions, RefreshReport};

pub async fn refresh_radius(
    models: &mut Models,
    allow_network: bool,
) -> Result<RefreshReport, ModelsError> {
    models
        .refresh(ModelsRefreshOptions {
            providers: Some(["radius".to_owned()].into_iter().collect()),
            allow_network,
            ..Default::default()
        })
        .await
}
```
