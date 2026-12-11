"""Puts `ccfarm mcp` on the web for claude.ai.

The gateway logs the user in with Google (FastMCP's OAuthProxy), lets in
only verified accounts of ALLOWED_EMAILS, and serves the farm's tools by
starting, for each request, `ssh <FARM_SSH_TARGET> ccfarm mcp --who <email>`.
The farm's key for it should be restricted to `ccfarm mcp --ssh`, which
runs nothing else.
"""

from __future__ import annotations

import logging
import os
import re
from collections.abc import Callable
from typing import Any

from fastmcp import FastMCP
from fastmcp.client.transports import StdioTransport
from fastmcp.exceptions import ToolError
from fastmcp.server.auth.auth import AccessToken
from fastmcp.server.auth.oauth_proxy import OAuthProxy
from fastmcp.server.auth.providers.google import GoogleTokenVerifier
from fastmcp.server.dependencies import get_access_token
from fastmcp.server.providers.proxy import ProxyClient, ProxyProvider

log = logging.getLogger("ccfarm_gateway")

EMAIL_SCOPE = "https://www.googleapis.com/auth/userinfo.email"

# Only claude.ai can finish the login: another client could register, but
# would never receive an authorization code.
DEFAULT_REDIRECT_URIS = [
    "https://claude.ai/api/mcp/auth_callback",
    "https://claude.com/api/mcp/auth_callback",
]

# What `ccfarm mcp --ssh` accepts as an email, checked here too so nothing
# odd is ever put on an ssh command line.
EMAIL = re.compile(r"^[A-Za-z0-9._%+-]+@[A-Za-z0-9._%+-]+$")

Command = Callable[[str], list[str]]


class AllowlistVerifier(GoogleTokenVerifier):
    """Google's verdict on a token, plus: a verified email in the allowlist."""

    def __init__(self, *, allowed_emails: set[str], **kwargs: Any):
        super().__init__(**kwargs)
        self.allowed_emails = {e.lower() for e in allowed_emails}

    async def verify_token(self, token: str) -> AccessToken | None:
        result = await super().verify_token(token)
        if result is None:
            return None
        email = (result.claims.get("email") or "").lower()
        verified = str(result.claims.get("email_verified")).lower() == "true"
        if not verified or email not in self.allowed_emails:
            log.warning("Refused Google account (unverified or not allowed): %s", email or "<none>")
            return None
        return result


def current_email() -> str | None:
    """The email of the account making the current request, if logged in."""
    token = get_access_token()
    if token is None:
        return None
    email = (token.claims or {}).get("email")
    return email.lower() if email else None


def ssh_command(target: str, key: str, known_hosts: str) -> Command:
    """The command that serves the farm's MCP for `email`, over ssh."""

    def command(email: str) -> list[str]:
        if not EMAIL.match(email):
            raise ValueError(f"not an email: {email!r}")
        return [
            "ssh", "-i", key,
            "-o", "IdentitiesOnly=yes",
            "-o", "BatchMode=yes",
            "-o", "StrictHostKeyChecking=yes",
            "-o", f"UserKnownHostsFile={known_hosts}",
            "-o", "ConnectTimeout=10",
            target,
            "ccfarm", "mcp", "--who", email,
        ]

    return command


def build_server(auth: OAuthProxy | None, command: Command, caller: Callable[[], str | None] = current_email) -> FastMCP:
    def client() -> ProxyClient:
        email = caller()
        if not email:
            raise ToolError("not logged in")
        argv = command(email)
        return ProxyClient(StdioTransport(command=argv[0], args=argv[1:], keep_alive=False))

    mcp = FastMCP(
        "ccfarm",
        auth=auth,
        instructions=(
            "The user's Claude Code sessions (a farm of them, on their own machines). "
            "list_sessions first; send_message types a message into a session as if the user did, "
            "and returns its reply or a task_id to ask for later with get_task. "
            "Never send to a session waiting for an answer on its screen."
        ),
    )
    # Every listing asks the farm again: sessions come and go.
    mcp.add_provider(ProxyProvider(client, cache_ttl=0))
    return mcp


def env(name: str, default: str | None = None) -> str:
    value = os.environ.get(name, default)
    if not value:
        raise SystemExit(f"Missing environment variable {name}")
    return value


def env_list(name: str, default: list[str] | None = None) -> list[str]:
    raw = os.environ.get(name)
    if raw is None:
        return list(default or [])
    return [item.strip() for item in raw.split(",") if item.strip()]


def build_auth() -> OAuthProxy:
    allowed = set(env_list("ALLOWED_EMAILS"))
    if not allowed:
        raise SystemExit("ALLOWED_EMAILS must list at least one Google account")
    client_id = env("GOOGLE_OAUTH_CLIENT_ID")
    verifier = AllowlistVerifier(
        allowed_emails=allowed,
        required_scopes=["openid", EMAIL_SCOPE],
        audience=client_id,
        cache_ttl_seconds=300,
    )
    return OAuthProxy(
        upstream_authorization_endpoint="https://accounts.google.com/o/oauth2/v2/auth",
        upstream_token_endpoint="https://oauth2.googleapis.com/token",
        upstream_client_id=client_id,
        upstream_client_secret=env("GOOGLE_OAUTH_CLIENT_SECRET"),
        token_verifier=verifier,
        base_url=env("PUBLIC_BASE_URL"),
        jwt_signing_key=env("JWT_SIGNING_KEY"),
        allowed_client_redirect_uris=env_list("ALLOWED_REDIRECT_URIS", DEFAULT_REDIRECT_URIS),
        require_authorization_consent=True,
        valid_scopes=["openid", EMAIL_SCOPE],
        extra_authorize_params={"access_type": "offline", "prompt": "consent"},
    )


def main() -> None:
    logging.basicConfig(level=os.environ.get("LOG_LEVEL", "INFO"))
    command = ssh_command(env("FARM_SSH_TARGET"), env("FARM_SSH_KEY"), env("FARM_KNOWN_HOSTS"))
    server = build_server(build_auth(), command)
    public_host = env("PUBLIC_BASE_URL").split("://", 1)[-1].split("/", 1)[0]
    server.run(
        transport="http",
        host=os.environ.get("HOST", "127.0.0.1"),
        port=int(os.environ.get("PORT", "8001")),
        allowed_hosts=[public_host],
        show_banner=False,
    )


if __name__ == "__main__":
    main()
