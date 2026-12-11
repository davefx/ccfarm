"""Stands in for `ssh <host> ccfarm mcp --who <email>`: an MCP server on
stdio that says who it was started for."""

import sys

from fastmcp import FastMCP

mcp = FastMCP("fake farm")


@mcp.tool
def whoami() -> str:
    """Who the gateway started this server for."""
    return sys.argv[1]


@mcp.tool
def list_sessions() -> str:
    """The farm's sessions."""
    return "alpha: idle"


if __name__ == "__main__":
    mcp.run(show_banner=False)
