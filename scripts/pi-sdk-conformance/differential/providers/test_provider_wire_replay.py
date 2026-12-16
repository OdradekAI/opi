from copy import deepcopy
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from providers.replay_provider_wire import compare_row


def cache_opt_out_pair():
    side = {
        "requests": [{
            "method": "POST", "path": "/openai/v1/responses", "query": "fixture=proxy&api-version=v1",
            "host_matches_peer": True, "affinity_headers": {}, "body": {"input": []},
        }],
        "call": {
            "hooks": [], "events": [],
            "result": {"stop": "stop", "raw_stop": "completed", "text": "Hello", "id": "resp_fixture",
                       "thinking": [], "bucket_total": 2, "usage": [1, 1, 2], "error": None, "diagnostics": []},
        },
    }
    pi = deepcopy(side)
    pi["requests"][0]["body"]["prompt_cache_key"] = "cache-fixture"
    return {"provider": "azure", "case": "azure_cache_retention_disabled", "rust": side, "pi": pi}


class AzureRequestComparison(unittest.TestCase):
    def test_explicit_cache_opt_out_is_recorded(self):
        self.assertEqual(compare_row(cache_opt_out_pair()), ([], ["request.0.explicit-cache-opt-out"]))

    def test_matching_requests_cannot_hide_a_wrong_target(self):
        pair = cache_opt_out_pair()
        for side in ("pi", "rust"):
            pair[side]["requests"][0]["path"] = "/responses"
        self.assertIn("Pi.request.path", compare_row(pair)[0])

    def test_opt_out_does_not_mask_unexpected_cache_fields_or_headers(self):
        pair = cache_opt_out_pair()
        request = pair["rust"]["requests"][0]
        request["affinity_headers"]["x-session-id"] = "cache-fixture"
        request["body"]["prompt_cache_key"] = "cache-fixture"
        unexpected, retained = compare_row(pair)
        self.assertIn("Rust.request.cache-fields", unexpected)
        self.assertIn("Rust.request.affinity-headers", unexpected)
        self.assertNotIn("request.0.explicit-cache-opt-out", retained)

    def test_missing_affinity_capture_is_reported(self):
        pair = cache_opt_out_pair()
        for side in ("pi", "rust"):
            del pair[side]["requests"][0]["affinity_headers"]
        unexpected, _ = compare_row(pair)
        self.assertIn("Pi.request.affinity-headers", unexpected)
        self.assertIn("Rust.request.affinity-headers", unexpected)


def custom_responses_pair(retention_disabled=False):
    azure = cache_opt_out_pair()
    side = azure["rust"]
    request = side["requests"][0]
    request.update(path="/fixture-responses/v1/responses", query=None)
    if retention_disabled:
        case = "responses_cache_retention_disabled"
    else:
        case = "responses_cache_auto"
        request["affinity_headers"] = {"session-id": "custom-session", "x-client-request-id": "custom-session"}
        request["body"]["prompt_cache_key"] = "custom-session"
    return {"provider": "responses", "case": case, "rust": side, "pi": deepcopy(side)}


class CustomResponsesComparison(unittest.TestCase):
    def test_wire_comparison_checks_header_spelling_and_value(self):
        pair = custom_responses_pair()
        self.assertEqual(compare_row(pair), ([], []))
        request = pair["rust"]["requests"][0]
        request["affinity_headers"] = {"session_id": "custom-session", "x-client-request-id": "wrong"}
        self.assertEqual(compare_row(pair)[0], ["Rust.request.affinity-headers", "request.0"])

    def test_shared_opt_out_cannot_hide_identical_leaks(self):
        pair = custom_responses_pair(retention_disabled=True)
        self.assertEqual(compare_row(pair), ([], []))
        for side in ("pi", "rust"):
            request = pair[side]["requests"][0]
            request["body"]["prompt_cache_key"] = "custom-session"
            request["affinity_headers"]["session-id"] = "custom-session"
        self.assertEqual(compare_row(pair), ([
            "Pi.request.cache-fields", "Pi.request.affinity-headers",
            "Rust.request.cache-fields", "Rust.request.affinity-headers",
        ], []))

    def test_matching_zero_sends_cannot_pass(self):
        pair = custom_responses_pair()
        for side in ("pi", "rust"):
            pair[side]["requests"] = []
        self.assertEqual(compare_row(pair)[0], ["Pi.request.count", "Rust.request.count"])

    def test_no_send_failure_checks_phase_and_redaction_on_each_side(self):
        pair = custom_responses_pair()
        pair["case"] = "responses_headers_unicode_bmp"
        for side in ("pi", "rust"):
            observation = pair[side]
            observation["requests"] = []
            observation["call"].update(hooks=[["payload"]], events=[["error"]])
            observation["call"]["result"].update(
                stop="error", raw_stop=None, text="", id=None, usage=[0, 0, 0], bucket_total=0,
                error="invalid affinity header",
            )
        pair["rust"]["call"]["result"]["request_rejected"] = True
        self.assertEqual(compare_row(pair), ([], []))

        for side in ("pi", "rust"):
            pair[side]["call"]["hooks"] = []
        pair["rust"]["call"]["result"].update(
            error="invalid affinity header private-fixture", request_rejected=False,
        )
        self.assertEqual(compare_row(pair)[0], [
            "Pi.header-error.callbacks", "Rust.header-error.callbacks",
            "Rust.header-error.nonretryable-request", "Rust.header-error.redacted",
        ])


class ResponsesHeaderOptionsComparison(unittest.TestCase):
    def test_matching_header_hooks_cannot_hide_running_after_payload(self):
        pair = custom_responses_pair(retention_disabled=True)
        pair["case"] = "header_options_cache_disabled"
        for side in ("pi", "rust"):
            request = pair[side]["requests"][0]
            request.update(affinity_headers={"session-id": "explicit-session"}, options_headers={},
                           auth=[["authorization", "Bearer resolved-provider-key"]])
            pair[side]["call"]["hooks"] = [
                ["resolver"], ["headers", {}], ["headers_return"], ["payload"],
                ["response", 200, "accepted"],
            ]
        self.assertEqual(compare_row(pair), ([], []))
        for side in ("pi", "rust"):
            hooks = pair[side]["call"]["hooks"]
            hooks[2], hooks[3] = hooks[3], hooks[2]
        self.assertEqual(compare_row(pair)[0], ["Pi.transform.hooks", "Rust.transform.hooks"])

    def test_managed_auth_difference_requires_verified_per_side_outcomes(self):
        pair = custom_responses_pair(retention_disabled=True)
        pair["case"] = "header_options_managed_auth"
        sent = pair["pi"]["requests"][0]
        sent.update(auth=[], options_headers={},
                    affinity_headers={"session-id": "options-session", "x-client-request-id": "options-session"})
        sent["body"]["prompt_cache_key"] = "options-session"
        expected = [["resolver"], ["headers", {}], ["headers_return"]]
        pair["pi"]["call"]["hooks"] = [*expected, ["payload"], ["response", 200, "accepted"]]
        pair["rust"]["requests"] = []
        pair["rust"]["call"].update(hooks=expected, events=[["error"]])
        pair["rust"]["call"]["result"].update(stop="error", text="", id=None, callback_rejected=True,
                                               error="header transform output touches the protected header 'authorization'")
        self.assertEqual(compare_row(pair), ([], ["request.managed-auth-transform"]))
        pair["rust"]["call"]["result"]["error"] = "private-fixture-hook"
        pair["pi"]["requests"][0]["options_headers"]["x-fixture-unexpected"] = "leaked"
        self.assertIn("Pi.request.option-headers", compare_row(pair)[0])
        self.assertIn("Rust.transform.redacted", compare_row(pair)[0])


class OpenCodeSessionComparison(unittest.TestCase):
    def test_matching_duplicate_session_fields_fail_expected_wire(self):
        pair = custom_responses_pair(retention_disabled=True)
        pair["case"] = "opencode_session_zen_model"
        for side in ("pi", "rust"):
            sent = pair[side]["requests"][0]
            sent.update(auth=[["authorization", "Bearer resolved-provider-key"]],
                        options_headers={}, opencode_session="model-session")
            pair[side]["call"]["hooks"] = [["resolver"], ["payload"], ["response", 200, "accepted"]]
        self.assertEqual(compare_row(pair), ([], []))
        for side in ("pi", "rust"):
            pair[side]["requests"][0]["opencode_session"] = ["model-session", "model-session"]
        self.assertEqual(compare_row(pair)[0], ["Pi.request.opencode-session", "Rust.request.opencode-session"])

    def test_missing_capture_cannot_pass_for_explicit_removal(self):
        pair = custom_responses_pair(retention_disabled=True)
        pair["case"] = "opencode_session_go_call_null"
        for side in ("pi", "rust"):
            sent = pair[side]["requests"][0]
            sent.update(auth=[["authorization", "Bearer resolved-provider-key"]],
                        options_headers={}, opencode_session=None)
            pair[side]["call"]["hooks"] = [["resolver"], ["payload"], ["response", 200, "accepted"]]
        self.assertEqual(compare_row(pair), ([], []))
        del pair["rust"]["requests"][0]["opencode_session"]
        self.assertIn("Rust.request.opencode-session", compare_row(pair)[0])


class OpenCodeChatOptionsComparison(unittest.TestCase):
    def test_both_sides_must_finish_the_transform_before_gemini_payload(self):
        pair = cache_opt_out_pair()
        pair["pi"] = deepcopy(pair["rust"])
        pair.update(provider="gemini", case="opencode_default")
        for side in ("pi", "rust"):
            observed = pair[side]
            observed["requests"][0].update(
                path="/v1beta/models/gemini-3.5-flash:streamGenerateContent", query="alt=sse",
                auth=[["x-goog-api-key", "resolved-provider-key"]], opencode_session="conversation",
            )
            observed["call"]["hooks"] = [
                ["resolver"], ["headers", {"x-opencode-session": "conversation"}],
                ["headers_return"], ["payload"], ["raw", "chunk"],
            ]
        self.assertEqual(compare_row(pair), ([], []))
        for side in ("pi", "rust"):
            hooks = pair[side]["call"]["hooks"]
            hooks[2], hooks[3] = hooks[3], hooks[2]
        self.assertEqual(compare_row(pair)[0], ["Pi.hooks.prefix", "Rust.hooks.prefix"])

    def test_factory_removal_requires_a_capture_and_a_send(self):
        pair = cache_opt_out_pair()
        pair["pi"] = deepcopy(pair["rust"])
        pair.update(provider="anthropic", case="opencode_factory_simple")
        for side in ("pi", "rust"):
            observed = pair[side]
            observed["requests"][0].update(
                path="/v1/messages", query="beta=true", opencode_session=None,
                auth=[["x-api-key", "local-provider-key"], ["anthropic-version", "2023-06-01"]],
            )
            observed["call"]["hooks"] = [["payload"], ["response", 200, "accepted"]]
        self.assertEqual(compare_row(pair), ([], []))
        del pair["pi"]["requests"][0]["opencode_session"]
        pair["rust"]["requests"] = []
        self.assertEqual(compare_row(pair)[0], ["request.count", "Pi.request.opencode-session", "Rust.request.count"])


class ResponsesResolverComparison(unittest.TestCase):
    def test_matching_stale_values_fail_on_the_second_call(self):
        pair = custom_responses_pair(retention_disabled=True)
        pair["case"] = "responses_resolver_native_repeat"
        for side in ("pi", "rust"):
            observation = pair[side]
            observation["requests"][0].update(
                auth=[["authorization", "Bearer resolved-provider-key"]],
                options_headers={"x-fixture-dynamic": "first", "x-fixture-transient": "first-only"},
            )
            suffix = [["headers_return"], ["payload"], ["response", 200, "accepted"]]
            observation["call"]["hooks"] = [
                ["resolver"], ["headers", {"X-Fixture-Dynamic": "first", "x-fixture-transient": "first-only"}],
                *suffix,
            ]
            second = deepcopy(observation)
            second["call"]["hooks"] = [
                ["resolver"], ["headers", {"x-fixture-dynamic": "second", "X-Fixture-New": "second-only"}],
                *suffix,
            ]
            second["requests"][0]["options_headers"] = {
                "x-fixture-dynamic": "second", "x-fixture-new": "second-only",
            }
            observation["repeat"] = second
        self.assertEqual(compare_row(pair), ([], []))
        for side in ("pi", "rust"):
            pair[side]["repeat"]["requests"][0]["options_headers"]["x-fixture-dynamic"] = "first"
        self.assertEqual(compare_row(pair)[0], [
            "repeat.Pi.request.option-headers", "repeat.Rust.request.option-headers",
        ])
        del pair["rust"]["repeat"]
        self.assertEqual(compare_row(pair)[0], ["Rust.repeat.capture"])

    def test_resolver_auth_exception_requires_typed_failure_before_callbacks(self):
        pair = custom_responses_pair(retention_disabled=True)
        pair["case"] = "responses_resolver_protected_auth"
        pi, rust = pair["pi"], pair["rust"]
        pi["requests"][0].update(
            auth=[["authorization", "Bearer private-fixture-resolver"]], options_headers={},
        )
        pi["call"]["hooks"] = [
            ["resolver"], ["headers", {"authorization": "Bearer private-fixture-resolver"}],
            ["headers_return"], ["payload"], ["response", 200, "accepted"],
        ]
        rust["requests"] = []
        rust["call"].update(hooks=[["resolver"]], events=[["error"]])
        rust["call"]["result"].update(
            stop="error", text="", id=None, resolver_rejected=True,
            error="resolver header 'authorization' is reserved",
        )
        self.assertEqual(compare_row(pair), ([], ["request.managed-auth-resolver"]))
        rust["call"]["hooks"].append(["payload"])
        rust["call"]["result"].update(resolver_rejected=False, error="private-fixture-resolver")
        self.assertEqual(compare_row(pair)[0], [
            "Rust.resolver.hooks", "Rust.resolver.typed-failure", "Rust.resolver.failure-reason",
            "Rust.resolver.redacted",
        ])


class AnthropicAuthComparison(unittest.TestCase):
    def test_output_format_conflict_requires_no_grant_or_generation(self):
        result = {"stop": "error", "text": "", "id": None, "has_error": True, "kind": "request",
                  "beta_in_error": False, "selector_in_error": False, "secret_in_error": False, "grant_id": False,
                  "format_conflict": True, "format_in_error": False}
        side = {"calls": [{"hooks": [["payload", None, {}]], "events": [["error"]], "result": result}],
                "requests": []}
        pair = {"provider": "anthropic-auth", "case": "messages_output_format_federation_conflict",
                "pi": deepcopy(side), "rust": side}
        self.assertEqual(compare_row(pair), ([], []))
        for trace in (pair["pi"], side):
            trace["requests"].append({"path": "/v1/oauth/token", "body": {}, "accept": "*/*"})
        result["format_conflict"] = False
        result["format_in_error"] = True
        self.assertEqual(compare_row(pair), ([
            "Pi.request.count", "Rust.request.count", "Rust.call.0.output-format-conflict",
            "Rust.call.0.output-format-redacted",
        ], []))

    def test_grant_rejection_preserves_status_and_forbids_generation(self):
        result = {"stop": "error", "text": "", "id": None, "has_error": True, "kind": "auth",
                  "beta_in_error": False, "secret_in_error": False, "grant_id": True, "grant_status": 401}
        grant = {"method": "POST", "path": "/v1/oauth/token", "query": None, "host_matches_peer": True,
                 "authorization": "absent", "api_key": "absent", "content_type": "application/json",
                 "beta": "oauth-2025-04-20,oidc-federation-2026-04-01", "beta_count": 1, "user_agent": "Anthropic/JS 0.129.0",
                 "version": None, "app": None, "browser_access": None, "affinity": None, "accept": "*/*",
                 "body": {"grant_type": "urn:ietf:params:oauth:grant-type:jwt-bearer", "assertion": "fixture-assertion",
                          "federation_rule_id": "fixture-rule", "organization_id": "fixture-org"}}
        side = {"calls": [{"hooks": [["payload", None]], "events": [["error"]], "result": result}], "requests": [grant]}
        pair = {"provider": "anthropic-auth", "case": "federation_grant_denied", "pi": deepcopy(side), "rust": side}
        self.assertEqual(compare_row(pair), ([], []))
        side["requests"].append({"path": "/v1/messages"})
        side["calls"][0]["result"]["grant_status"] = None
        side["calls"][0]["hooks"].append(["response", 401, "rejected"])
        self.assertEqual(compare_row(pair)[0], [
            "Rust.request.count", "Rust.call.0.no-raw", "Rust.call.0.grant-status",
        ])

    def test_matching_unsafe_requests_fail_the_endpoint_check(self):
        result = {"stop": "error", "text": "", "id": None, "has_error": True, "kind": "config",
                  "beta_in_error": False, "secret_in_error": False, "grant_id": False, "blocked_endpoint": True}
        side = {"calls": [{"hooks": [["payload", None]], "events": [["error"]], "result": result}], "requests": []}
        pair = {"provider": "anthropic-auth", "case": "federation_unsafe_endpoint", "pi": deepcopy(side), "rust": side}
        self.assertEqual(compare_row(pair), ([], []))
        for trace in (pair["pi"], side):
            trace["requests"].append({"path": "/v1/oauth/token", "body": {}, "accept": "*/*"})
        self.assertEqual(compare_row(pair)[0], ["Pi.request.count", "Rust.request.count"])

    def test_invalid_beta_remains_redacted(self):
        result = {"stop": "error", "text": "", "id": None, "has_error": True, "kind": "request",
                  "beta_in_error": False, "secret_in_error": False, "grant_id": False}
        side = {"calls": [{"hooks": [["payload", ["claude-code-20250219", "oauth-2025-04-20"]]],
                           "events": [["error"]], "result": result}], "requests": []}
        pair = {"provider": "anthropic-auth", "case": "oauth_payload_invalid", "pi": deepcopy(side), "rust": side}
        pair["pi"]["calls"][0]["result"]["beta_in_error"] = True
        self.assertEqual(compare_row(pair), ([], ["call.0.redacted-beta-input"]))
        result["beta_in_error"] = True
        self.assertEqual(compare_row(pair), (["Rust.call.0.beta-redacted"], []))

    def test_beta_options_require_transform_before_payload_and_one_wire_field(self):
        result = {"stop": "stop", "text": "Hello", "id": "msg_fixture", "has_error": False,
                  "beta_in_error": False, "grant_id": False}
        request = {"method": "POST", "path": "/v1/messages", "query": "beta=true", "host_matches_peer": True,
                   "authorization": "subscription", "api_key": "absent", "content_type": "application/json",
                   "beta": "from-transform", "beta_count": 1, "version": "2023-06-01",
                   "app": "cli", "user_agent": "claude-cli/2.1.322", "accept": "application/json",
                   "browser_access": "true", "affinity": None, "body": {}}
        hooks = [["headers", {"anthropic-beta": "model-beta"}], ["payload", ["from-transform"]],
                 ["response", 200, "accepted"]]
        hooks.extend(["raw", event] for event in (
            "message_start", "content_block_start", "content_block_delta", "content_block_stop",
            "message_delta", "message_stop",
        ))
        events = [["start"], ["text_start"], ["text_delta", 0, "Hello"], ["text_end"], ["done"]]
        side = {"calls": [{"hooks": hooks, "events": events, "result": result}], "requests": [request]}
        pair = {"provider": "anthropic-auth", "case": "oauth_beta_transform_add_vs_model",
                "pi": deepcopy(side), "rust": side}
        self.assertEqual(compare_row(pair), ([], []))
        hooks[0], hooks[1] = hooks[1], hooks[0]
        request["beta_count"] = 2
        self.assertEqual(compare_row(pair), (["Rust.call.0.hooks", "Rust.request.0.beta-count"], []))

    def test_managed_key_requires_early_resolver_rejection(self):
        result = {"stop": "stop", "text": "Hello", "id": "msg_fixture", "has_error": False,
                  "beta_in_error": False, "secret_in_error": False, "grant_id": False}
        request = {"method": "POST", "path": "/v1/messages", "query": "beta=true", "host_matches_peer": True,
                   "authorization": "absent", "api_key": "other-fixture-key", "content_type": "application/json",
                   "beta": "auth-beta", "beta_count": 1, "version": "2023-06-01", "app": None,
                   "user_agent": "Anthropic/JS 0.129.0", "affinity": None,
                   "accept": "application/json", "browser_access": "true", "body": {}}
        hooks = [["resolver"], ["payload", ["auth-beta"]], ["response", 200, "accepted"]]
        hooks.extend(["raw", event] for event in (
            "message_start", "content_block_start", "content_block_delta", "content_block_stop",
            "message_delta", "message_stop",
        ))
        events = [["start"], ["text_start"], ["text_delta", 0, "Hello"], ["text_end"], ["done"]]
        pi = {"calls": [{"hooks": hooks, "events": events, "result": result}], "requests": [request]}
        failure = dict(result, stop="error", text="", id=None, has_error=True, kind="request")
        rust = {"calls": [{"hooks": [["resolver"]], "events": [["error"]], "result": failure}], "requests": []}
        pair = {"provider": "anthropic-auth", "case": "beta_sources_resolver_cannot_replace_auth", "pi": pi, "rust": rust}
        self.assertEqual(compare_row(pair), ([], ["credential.resolver-cannot-replace-managed-key"]))
        rust["calls"][0]["hooks"].append(["payload", ["auth-beta"]])
        rust["requests"].append(request)
        self.assertEqual(compare_row(pair)[0], ["Rust.request.count", "Rust.call.0.no-raw"])


    def test_messages_selectors_reject_duplicate_headers_and_body_fields(self):
        result = {"stop": "stop", "text": "Hello", "id": "msg_fixture", "has_error": False,
                  "beta_in_error": False, "secret_in_error": False, "grant_id": False}
        hooks = [["payload", None, {}], ["response", 200, "accepted"]]
        hooks.extend(["raw", event] for event in (
            "message_start", "content_block_start", "content_block_delta", "content_block_stop",
            "message_delta", "message_stop",
        ))
        events = [["start"], ["text_start"], ["text_delta", 0, "Hello"], ["text_end"], ["done"]]
        request = {"method": "POST", "path": "/v1/messages", "query": "beta=true", "host_matches_peer": True,
                   "authorization": "absent", "api_key": "fixture-key", "content_type": "application/json",
                   "beta": None, "beta_count": 0, "version": "2023-06-01", "app": None, "user_agent": "fixture",
                   "affinity": None, "accept": "application/json", "browser_access": None, "body": {},
                   "selectors": ["profile-a", "workspace-a"]}
        side = {"calls": [{"hooks": hooks, "events": events, "result": result}], "requests": [request]}
        pair = {"provider": "anthropic-auth", "case": "messages_selectors_key", "pi": deepcopy(side), "rust": side}
        self.assertEqual(compare_row(pair), ([], []))
        request["selectors"][1] = ["workspace-a", "workspace-a"]
        for trace in (pair["pi"], pair["rust"]):
            trace["requests"][0]["body"]["workspace_id"] = "workspace-a"
        self.assertEqual(compare_row(pair), ([
            "Pi.request.0.body-selectors-absent", "Rust.request.0.selectors", "Rust.request.0.body-selectors-absent",
        ], []))


class AnthropicFederationTransportComparison(unittest.TestCase):
    def test_checks_tls_rejection_reaches_peer_with_the_expected_clienthello(self):
        side = {
            "connections": ["source"], "alpn_offered": [["http/1.1"]], "requests": [],
            "calls": [{"hooks": ["payload"], "events": [["error"]], "stop": "error", "text": "",
                       "id": None, "kind": "auth", "failure": "reach", "grant_id": False,
                       "private_error": False}],
        }
        pair = {"provider": "anthropic-federation-transport", "case": "trusted_h2_only",
                "pi": deepcopy(side), "rust": side}
        self.assertEqual(compare_row(pair), ([], []))
        side["connections"].insert(0, "other")
        side["alpn_offered"][0].insert(0, "h2")
        side["requests"].append({"send": "source:POST:0"})
        self.assertEqual(compare_row(pair)[0], [
            "Rust.connected-peers", "Rust.clienthello-alpn", "Rust.wire-sequence",
        ])


class AnthropicThreadComparison(unittest.TestCase):
    def test_checks_suffix_callback_order_and_provider_error_redaction(self):
        request = {
            "turn": 2,
            "body": {"thread": {"type": "continue", "previous_message_id": "msg_1_1"},
                     "messages": [{"role": "user", "content": "second"}]},
        }
        base_call = {"hooks": [["payload", 3, ["message-threads-2026-08-12"], False],
                               ["response", 404], ["response", 200]],
                     "private_error": False}
        side = {"requests": [request], "calls": [deepcopy(base_call) for _ in range(3)]}
        pair = {"provider": "anthropic-threads", "case": "stale_thread",
                "pi": deepcopy(side), "rust": side}
        pair["pi"]["calls"][1]["private_error"] = True
        self.assertEqual(compare_row(pair), ([], ["call.1.provider-error-redaction"]))
        side["calls"][1]["hooks"].reverse()
        side["calls"][1]["private_error"] = True
        request["body"]["messages"].append({"role": "user", "content": "unexpected"})
        self.assertEqual(compare_row(pair),
                         (["Rust.call.1.redaction", "calls.1.hooks", "requests.0.body"], []))
