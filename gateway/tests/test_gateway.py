import sys
from pathlib import Path

import pytest
from fastmcp import Client
from fastmcp.server.auth.auth import AccessToken
from fastmcp.server.auth.providers.google import GoogleTokenVerifier

from ccfarm_gateway import server as gw

FAKE = str(Path(__file__).with_name("fake_farm.py"))


def fake_command(email: str) -> list[str]:
    return [sys.executable, FAKE, email]


# --- who may come in --------------------------------------------------------


@pytest.mark.parametrize(
    "claims, accepted",
    [
        ({"email": "Ana@Example.com", "email_verified": True}, True),
        ({"email": "ana@example.com", "email_verified": "true"}, True),
        ({"email": "ana@example.com", "email_verified": False}, False),
        ({"email": "otro@example.com", "email_verified": True}, False),
        ({}, False),
    ],
)
async def test_only_verified_allowed_accounts_get_in(monkeypatch, claims, accepted):
    async def google_says(self, token):
        return AccessToken(token=token, client_id="c", scopes=[], claims=claims)

    monkeypatch.setattr(GoogleTokenVerifier, "verify_token", google_says)
    v = gw.AllowlistVerifier(allowed_emails={"ana@example.com"}, audience="c")
    assert (await v.verify_token("t") is not None) is accepted


async def test_a_token_google_refuses_is_refused(monkeypatch):
    async def google_says(self, token):
        return None

    monkeypatch.setattr(GoogleTokenVerifier, "verify_token", google_says)
    v = gw.AllowlistVerifier(allowed_emails={"ana@example.com"}, audience="c")
    assert await v.verify_token("t") is None


# --- how the farm is reached -------------------------------------------------


def test_the_farm_is_reached_over_ssh_with_the_caller_as_who():
    cmd = gw.ssh_command("davefx@10.0.0.7", "/k/id", "/k/known_hosts")("ana@example.com")
    assert cmd[0] == "ssh"
    assert cmd[-4:] == ["ccfarm", "mcp", "--who", "ana@example.com"]
    assert "davefx@10.0.0.7" in cmd
    for opt in ["BatchMode=yes", "StrictHostKeyChecking=yes", "UserKnownHostsFile=/k/known_hosts", "IdentitiesOnly=yes"]:
        assert opt in cmd
    assert cmd[cmd.index("-i") + 1] == "/k/id"


@pytest.mark.parametrize("email", ["", "nadie", "a@b; rm -rf /", "$(id)@b.es", "a@b@c"])
def test_an_odd_email_never_reaches_ssh(email):
    with pytest.raises(ValueError):
        gw.ssh_command("h", "/k/id", "/k/kh")(email)


# --- the proxy -----------------------------------------------------------------


async def test_the_farm_tools_are_served_for_the_logged_in_account():
    mcp = gw.build_server(None, fake_command, caller=lambda: "ana@example.com")
    async with Client(mcp) as c:
        names = sorted(t.name for t in await c.list_tools())
        assert names == ["list_sessions", "whoami"]
        r = await c.call_tool("whoami", {})
        assert r.content[0].text == "ana@example.com"
        r = await c.call_tool("list_sessions", {})
        assert r.content[0].text == "alpha: idle"


async def test_each_call_goes_as_the_account_making_it():
    who = ["ana@example.com"]
    mcp = gw.build_server(None, fake_command, caller=lambda: who[0])
    async with Client(mcp) as c:
        assert (await c.call_tool("whoami", {})).content[0].text == "ana@example.com"
        who[0] = "luis@example.com"
        assert (await c.call_tool("whoami", {})).content[0].text == "luis@example.com"


async def test_without_a_logged_in_account_nothing_reaches_the_farm():
    started = []

    def command(email):
        started.append(email)
        return fake_command(email)

    mcp = gw.build_server(None, command, caller=lambda: None)
    async with Client(mcp) as c:
        assert await c.list_tools() == []
        with pytest.raises(Exception):
            await c.call_tool("list_sessions", {})
    assert started == []


def test_the_caller_is_the_email_of_the_access_token(monkeypatch):
    tok = AccessToken(token="t", client_id="c", scopes=[], claims={"email": "Ana@Example.com"})
    monkeypatch.setattr(gw, "get_access_token", lambda: tok)
    assert gw.current_email() == "ana@example.com"
    monkeypatch.setattr(gw, "get_access_token", lambda: None)
    assert gw.current_email() is None
