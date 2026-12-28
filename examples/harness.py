#!/usr/bin/env python3
"""Minimal custom domain harness built on elmee in ~45 lines of stdlib Python.

No separate MCP server, no Node runtime, ~5 MB native engine: domain functions
are exposed straight into elmee over ACP, and `agent.events()` lets the harness
react to external `elmee notify`, finished runs, and async MCP tasks.

    python3 examples/harness.py /path/to/repo "check open incidents"
"""

import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "clients", "python"))
from elmee import Elmee  # noqa: E402


def list_incidents(_args):
    return [{"id": "INC-42", "service": "checkout", "status": "degraded"}]


def ack_incident(args):
    return {"acknowledged": args["id"], "by": "oncall-harness"}


TOOLS = {
    "list_incidents": (
        "Return currently open production incidents as JSON.",
        {"type": "object", "properties": {}},
        list_incidents,
    ),
    "ack_incident": (
        "Acknowledge an incident by ID.",
        {"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]},
        ack_incident,
    ),
}


def main():
    cwd = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else ".")
    task = sys.argv[2] if len(sys.argv) > 2 else "List open incidents and suggest next steps."
    with Elmee("--no-session", tools=TOOLS) as agent:
        session = agent.session(
            cwd,
            system_prompt="You are an on-call triage harness. Use host tools first and be concise.",
        )
        print(session.prompt(task))
        session.close()


if __name__ == "__main__":
    main()
