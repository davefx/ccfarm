# ccfarm gateway

Puts `ccfarm mcp` on the web, as a custom connector for claude.ai:

1. The user logs in with Google (FastMCP's OAuthProxy). Only verified
   accounts listed in `ALLOWED_EMAILS` get in, and only claude.ai can finish
   the login.
2. Each request starts `ssh <FARM_SSH_TARGET> ccfarm mcp --who <email>` and
   forwards to it. The farm's tasks and rate limits live on the farm, so it
   does not matter that every request is a new `ccfarm mcp`.

## The farm's side

The gateway's key goes in the farm host's `~/.ssh/authorized_keys`,
restricted to one command:

    command="/home/USER/.local/bin/ccfarm mcp --ssh",restrict,from="GATEWAY_IP" ssh-ed25519 AAAA... ccfarm-gateway

`ccfarm mcp --ssh` reads who the gateway logged in from the command it asked
for, refuses anything but `ccfarm mcp --who <email>`, and serves the MCP.

## The gateway's side

    useradd --system --home /var/lib/ccfarm-mcp --shell /usr/sbin/nologin ccfarm-mcp
    python3 -m venv /opt/ccfarm-mcp/venv
    /opt/ccfarm-mcp/venv/bin/pip install ./gateway
    install -m 644 gateway/deploy/ccfarm-mcp.service /etc/systemd/system/
    # /etc/ccfarm-mcp/{ccfarm-mcp,google-oauth}.env: see deploy/ccfarm-mcp.env.example
    # key and known_hosts in /var/lib/ccfarm-mcp/ssh/, owned by ccfarm-mcp
    systemctl enable --now ccfarm-mcp

Then publish `http://127.0.0.1:8001` over HTTPS (a Cloudflare Tunnel, say),
add `https://<host>/auth/callback` to the Google OAuth client's redirect
URIs, and add `https://<host>/mcp` as a custom connector in claude.ai.

## Tests

    python3 -m venv gateway/.venv
    gateway/.venv/bin/pip install -e 'gateway[test]'
    gateway/.venv/bin/python -m pytest gateway
