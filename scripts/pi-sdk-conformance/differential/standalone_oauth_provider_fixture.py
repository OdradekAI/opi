"""Allowlisted synthetic OAuth responses for the paired standalone CLI replay."""

from __future__ import annotations

import base64
import hashlib
import json
import time
from urllib.parse import parse_qs, urlsplit

ACCESS = "section131-synthetic-access"
REFRESH = "section131-synthetic-refresh"
AUTHORIZATION_CODE = "section131-authorization-code"
ISSUED_CLIENT_ID = "section131-issued-client"
USER_CODE = "LAB-0131"
DEVICE_VERIFIER = "section131-codex-device-verifier"
ACCOUNT_ID = "section131-synthetic-account"
EXPIRES_IN = 3600
CHATGPT_DIRECT_SCOPE = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"
RADIUS_SCOPE = "gateway offline_access"
DEVICE_GRANT = "urn:ietf:params:oauth:grant-type:device_code"

AUTHORITIES = {
    "api.github.com", "api.individual.githubcopilot.com", "api.meta.ai",
    "auth.meta.com", "auth.openai.com", "auth.x.ai", "claude.ai",
    "github.com", "pi.dev", "platform.claude.com", "radius.pi.dev",
}

CLIENT_IDS = {
    "anthropic": "9d1c250a-e61b-44d9-88ed-5944d1962f5e",
    "openai-codex": "app_EMoamEEZ73f0CkXaXp7hrann",
    "radius": "pi-gateway",
    "github-copilot": "Iv1.b507a08c87ecfe98",
    "meta": "1031625952748946",
    "xai": "b1a00492-073a-47ea-816f-4c329264a828",
}

AUTHORIZATION = {
    "anthropic": ("claude.ai", "/oauth/authorize"),
    "openai": ("auth.openai.com", "/api/accounts/authorize"),
    "openai-codex": ("auth.openai.com", "/oauth/authorize"),
    "radius": ("radius.pi.dev", "/fixture/authorize"),
}

DEVICE = {
    "openai-codex": ("auth.openai.com", "/api/accounts/deviceauth/usercode", "/api/accounts/deviceauth/token"),
    "radius": ("radius.pi.dev", "/v1/oauth/device", "/v1/oauth/token"),
    "github-copilot": ("github.com", "/login/device/code", "/login/oauth/access_token"),
    "meta": ("auth.meta.com", "/oidc/device/authorization/", "/oidc/device/token/"),
    "xai": ("auth.x.ai", "/oauth2/device/code", "/oauth2/token"),
}

EXCHANGE = {
    "anthropic": ("platform.claude.com", "/v1/oauth/token"),
    "openai": ("auth.openai.com", "/api/accounts/oauth/token"),
    "openai-codex": ("auth.openai.com", "/oauth/token"),
    "radius": ("radius.pi.dev", "/v1/oauth/token"),
}


def b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).decode().rstrip("=")


CODEX_ACCESS = ".".join((
    b64url(b'{"alg":"none","typ":"JWT"}'),
    b64url(json.dumps({"https://api.openai.com/auth": {"chatgpt_account_id": ACCOUNT_ID}}).encode()),
    b64url(b"section131-synthetic-signature"),
))


def expect(actual, wanted, name):
    if actual != wanted:
        raise AssertionError(f"Unexpected synthetic {name}: {actual!r} (wanted {wanted!r})")


def header(headers, key):
    return next((value for name, value in headers.items() if name.lower() == key), None)


class Fixture:
    def __init__(self, provider, method):
        self.provider = provider
        self.method = method
        self.access = CODEX_ACCESS if provider == "openai-codex" else ACCESS
        self.refresh = REFRESH
        self.verification_uri = {
            "openai-codex": "https://auth.openai.com/codex/device",
            "radius": "https://radius.pi.dev/fixture/verify",
            "github-copilot": "https://github.com/login/device",
            "meta": "https://auth.meta.com/fixture/verify?user_code=" + USER_CODE,
            "xai": "https://auth.x.ai/fixture/verify?user_code=" + USER_CODE,
        }.get(provider)
        self.issued = 0
        self.polls = 0
        self.wire = []
        self.authorize = None

    @property
    def device_code(self):
        return f"section131-{self.provider}-device-{self.issued}"

    @property
    def is_device(self):
        return self.method == "device" or (
            self.method == "alternate" and self.provider in {"openai-codex", "radius"}
        ) or self.provider in {"github-copilot", "meta", "xai"}

    def _device_issue(self, body):
        provider = self.provider
        expect(body.get("client_id"), CLIENT_IDS[provider], "device client")
        if provider == "github-copilot":
            expect(body.get("scope"), "read:user", "Copilot scope")
        elif provider == "radius":
            expect(body.get("scope"), RADIUS_SCOPE, "Radius scope")
        elif provider == "xai":
            expect(body.get("scope"), "openid profile email offline_access grok-cli:access api:access", "xAI scope")
            expect(body.get("referrer"), "pi", "xAI referrer")
        self.issued += 1
        self.polls = 0
        if provider == "openai-codex":
            return 200, {"device_auth_id": self.device_code, "user_code": USER_CODE, "interval": "1"}
        uri = self.verification_uri.partition("?")[0]
        result = {
            "device_code": self.device_code, "user_code": USER_CODE,
            "verification_uri": uri, "interval": 1, "expires_in": 120,
        }
        if provider in {"meta", "xai"}:
            result["verification_uri_complete"] = self.verification_uri
        return 200, result

    def _device_poll(self, body):
        provider = self.provider
        if provider == "openai-codex":
            expect(body, {"device_auth_id": self.device_code, "user_code": USER_CODE}, "Codex poll JSON")
        else:
            expect(body.get("client_id"), CLIENT_IDS[provider], "poll client")
            expect(body.get("device_code"), self.device_code, "poll device code")
            expect(body.get("grant_type"), DEVICE_GRANT, "poll grant")
        self.polls += 1
        if self.polls == 1:
            status = {"openai-codex": 403, "github-copilot": 200}.get(provider, 400)
            return status, {"error": "authorization_pending"}
        if provider == "openai-codex":
            return 200, {"authorization_code": AUTHORIZATION_CODE, "code_verifier": DEVICE_VERIFIER}
        if provider in {"github-copilot", "meta"}:
            return 200, {"access_token": self.refresh}
        return self._tokens()

    def _tokens(self):
        payload = {"access_token": self.access, "refresh_token": self.refresh, "expires_in": EXPIRES_IN}
        if self.provider == "openai":
            payload.update(id_token="section131-synthetic-id", scope=CHATGPT_DIRECT_SCOPE)
        elif self.provider == "radius":
            payload["scope"] = RADIUS_SCOPE
        return 200, payload

    def _exchange(self, body):
        provider = self.provider
        grant = body.get("grant_type")
        expect(body.get("client_id"), ISSUED_CLIENT_ID if provider == "openai" else CLIENT_IDS[provider], "exchange client")
        if provider == "openai":
            expect(body.get("resource"), "https://api.openai.com/v1", "ChatGPT token resource")
        if grant == "refresh_token":
            expect(body.get("refresh_token"), self.refresh, "refresh token")
            return self._tokens()
        expect(grant, "authorization_code", "exchange grant")
        expect(body.get("code"), AUTHORIZATION_CODE, "authorization code")
        verifier = body.get("code_verifier")
        if not verifier:
            raise AssertionError("Missing exchange PKCE verifier")
        if self.is_device:
            expect(verifier, DEVICE_VERIFIER, "Codex device verifier")
            expect(body.get("redirect_uri"), "https://auth.openai.com/deviceauth/callback", "Codex device redirect")
        elif self.authorize:
            expect(b64url(hashlib.sha256(verifier.encode()).digest()), self.authorize.get("code_challenge"), "S256 PKCE")
            expect(body.get("redirect_uri"), self.authorize.get("redirect_uri"), "token redirect")
            if provider == "anthropic":
                expect(body.get("state"), self.authorize.get("state"), "Anthropic token state")
        return self._tokens()

    def respond(self, host, method, path, headers, body):
        """Return status and synthetic body for one received HTTP request."""
        parts = urlsplit(path)
        route = parts.path
        provider = self.provider
        self.wire.append((host, method, route))

        if method == "GET":
            if (host, route) == AUTHORIZATION.get(provider):
                self.authorize = {key: values[-1] for key, values in parse_qs(parts.query).items()}
                return 200, "<!doctype html><title>Synthetic authorization</title>"
            if provider == "radius" and host == "radius.pi.dev":
                if route == "/v1/oauth":
                    return 200, {"authorizationEndpoint": "https://radius.pi.dev/fixture/authorize"}
                if route == "/v1/config":
                    expect(header(headers, "authorization"), "Bearer " + self.access, "Radius catalog bearer")
                    return 200, {"baseUrl": "https://radius.pi.dev", "models": [], "classifiers": []}
            if provider == "github-copilot":
                if (host, route) == ("api.github.com", "/copilot_internal/v2/token"):
                    expect(header(headers, "authorization"), "Bearer " + self.refresh, "GitHub bearer")
                    return 200, {"token": self.access, "expires_at": int(time.time()) + EXPIRES_IN}
                if (host, route) == ("api.individual.githubcopilot.com", "/models"):
                    expect(header(headers, "authorization"), "Bearer " + self.access, "Copilot catalog bearer")
                    return 200, {"data": []}
            if (host, route) == ("pi.dev", f"/api/models/providers/{provider}"):
                return 200, {"models": []}
            if self.verification_uri:
                verify = urlsplit(self.verification_uri)
                if (host, route) == (verify.hostname, verify.path):
                    return 200, "<!doctype html><title>Synthetic device verification</title>"
        if method == "POST":
            device = DEVICE.get(provider)
            if self.is_device and device and host == device[0]:
                if route == device[1]:
                    return self._device_issue(body)
                if route == device[2]:
                    return self._device_poll(body)
            if (host, route) == EXCHANGE.get(provider):
                return self._exchange(body)
            if provider == "meta" and (host, route) == ("api.meta.ai", "/muse-code/key"):
                expect(header(headers, "authorization"), "Bearer " + self.refresh, "Meta identity bearer")
                expect(header(headers, "x-api-version"), "1.0.0", "Meta mint version")
                expect(body, {}, "Meta mint body")
                return 200, {"api_key": self.access}
        raise AssertionError(f"Unexpected synthetic OAuth route {method} {host}{route} for {provider}/{self.method}")
