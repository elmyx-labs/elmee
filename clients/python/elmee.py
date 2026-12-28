"""Drive elmee or build a custom agent harness from Python over ACP.

One 5 MB native process serves every session, so open as many as your
application needs. Standard library only; copy this file into any project.

    from elmee import Elmee

    with Elmee() as agent:
        session = agent.session("/path/to/project", system_prompt="Be brief.")
        for update in session.stream("what does this project do?"):
            if update["sessionUpdate"] == "agent_message_chunk":
                print(update["content"]["text"], end="")

Python functions become tools the model can call, served over the same
connection — no MCP server process, no port:

    def lookup(args):
        return {"owner": "platform", "service": args["name"]}

    agent = Elmee(tools={"lookup": ("Look up service owner.", {"type": "object"}, lookup)})
"""

import itertools
import json
import subprocess


class ElmeeError(Exception):
    """A request the agent refused, with the protocol's own code."""

    def __init__(self, error):
        super().__init__(error.get("message", "failed"))
        self.code = error.get("code")


class Elmee:
    def __init__(self, *args, binary="elmee", capabilities=None, tools=None, on_request=None):
        """`args` go to the binary (`"-m", "ollama/qwen3"`, `"--role", "triage"`);
        `capabilities` are the client capabilities to declare;
        `on_request(method, params)` answers agent requests such as `elicitation/create`."""
        self.tools = tools or {}
        self.on_request = on_request or (lambda method, params: None)
        self.process = subprocess.Popen(
            [binary, "--acp", *args], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True
        )
        self.ids = itertools.count(1)
        try:
            self.info = self.call("initialize", {"protocolVersion": 1, "clientCapabilities": capabilities or {}})
        except BaseException:
            self.close()
            raise

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def close(self):
        for pipe in (self.process.stdin, self.process.stdout):
            if pipe and not pipe.closed:
                pipe.close()
        try:
            self.process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.process.terminate()
            self.process.wait()

    def options(self, cwd=None):
        """Return available `configOptions` (models, reasoning) before opening a session."""
        params = {"cwd": str(cwd)} if cwd is not None else {}
        return self.call("session/options", params)["configOptions"]

    def auth_status(self):
        """Return the current sign-in state reported by the agent."""
        return self.call("auth/status", {})

    def session(
        self,
        cwd,
        *,
        system_prompt=None,
        replace_prompt=False,
        additional_dirs=None,
        **options,
    ):
        """Open a session in `cwd`. Accepts friendly `system_prompt`,
        `replace_prompt`, and `additional_dirs` alongside raw ACP fields
        (`systemPrompt`, `additionalDirectories`, `mcpServers`)."""
        servers = list(options.pop("mcpServers", []))
        if self.tools:
            servers.append({"type": "acp", "name": "host", "serverId": "host"})
        if system_prompt is not None and "systemPrompt" not in options:
            options["systemPrompt"] = {
                "mode": "override" if replace_prompt else "append",
                "content": [{"type": "text", "text": system_prompt}],
            }
        if additional_dirs is not None and "additionalDirectories" not in options:
            options["additionalDirectories"] = [str(d) for d in additional_dirs]
        opened = self.call("session/new", {"cwd": str(cwd), "mcpServers": servers, **options})
        return Session(self, opened["sessionId"], opened.get("configOptions", []))

    def call(self, method, params, on_update=None):
        """One request, answered. Updates that arrive meanwhile go to `on_update`."""
        exchange = self.exchange(method, params)
        while True:
            try:
                update = next(exchange)
            except StopIteration as done:
                return done.value
            if on_update:
                on_update(update)

    def notify(self, method, params=None):
        """Send a one-way JSON-RPC notification (such as `session/cancel`)."""
        self._send({"method": method, "params": params or {}})

    def events(self):
        """Yield unprompted notifications (background `Wake` turns, subagents,
        `auth/status_update`) while continuing to answer client tool calls."""
        for line in self.process.stdout:
            message = json.loads(line)
            if message.get("method") == "session/update":
                yield message["params"]["update"] | {"sessionId": message["params"]["sessionId"]}
            elif "method" in message and "id" in message:
                self._answer(message)
            elif "method" in message:
                yield {"notification": message["method"], **(message.get("params") or {})}

    def exchange(self, method, params):
        """One request as a generator: yields each session update, returns the result."""
        request = next(self.ids)
        self._send({"id": request, "method": method, "params": params})
        for line in self.process.stdout:
            message = json.loads(line)
            if message.get("method") == "session/update":
                yield message["params"]["update"] | {"sessionId": message["params"]["sessionId"]}
            elif "method" in message and "id" in message:
                self._answer(message)
            elif message.get("id") == request:
                if "error" in message:
                    raise ElmeeError(message["error"])
                return message["result"]
        raise ElmeeError({"message": "the agent exited"})

    def _answer(self, message):
        method, params = message["method"], message.get("params") or {}
        try:
            result = self._tool(params) if method == "mcp/message" else self.on_request(method, params)
        except Exception as error:
            self._send({"id": message["id"], "error": {"code": -32603, "message": str(error)}})
            return
        if result is None:
            self._send({"id": message["id"], "error": {"code": -32601, "message": method}})
        else:
            self._send({"id": message["id"], "result": result})

    def _tool(self, params):
        """This process as an MCP server: the two requests a tool needs."""
        asked = params.get("params") or {}
        if params["method"] == "tools/list":
            listed = [
                {"name": name, "description": description, "inputSchema": schema}
                for name, (description, schema, _) in self.tools.items()
            ]
            return {"result": {"tools": listed}}
        if params["method"] == "tools/call" and asked.get("name") in self.tools:
            try:
                raw = self.tools[asked["name"]][2](asked.get("arguments") or {})
                text = json.dumps(raw) if isinstance(raw, (dict, list)) else str(raw)
                failed = False
            except Exception as error:  # the model is told, and decides what to do next
                text, failed = str(error), True
            return {"result": {"content": [{"type": "text", "text": text}], "isError": failed}}
        return {"error": {"code": -32601, "message": params["method"]}}

    def _send(self, message):
        self.process.stdin.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
        self.process.stdin.flush()


class Session:
    def __init__(self, agent, id, config_options=None):
        self.agent, self.id = agent, id
        self.config_options = config_options or []

    def stream(self, text):
        """Ask, and yield each update of the turn as it arrives."""
        prompt = [{"type": "text", "text": text}]
        return self.agent.exchange("session/prompt", {"sessionId": self.id, "prompt": prompt})

    def prompt(self, text):
        """Ask, and return what the agent said once the turn ends."""
        said = []
        for update in self.stream(text):
            if update["sessionUpdate"] == "agent_message_chunk" and update["sessionId"] == self.id:
                said.append(update["content"].get("text", ""))
        return "".join(said)

    def steer(self, text, idle_behavior="promptRequired"):
        """Queue mid-turn steering without cancelling the active turn."""
        return self.call(
            "_session/steering",
            prompt=[{"type": "text", "text": text}],
            _meta={"steering": {"idleBehavior": idle_behavior}},
        )

    def cancel(self):
        """Cancel the currently running turn on this session."""
        self.agent.notify("session/cancel", {"sessionId": self.id})

    def set_model(self, model):
        """Switch this session to `model` (`provider/model`)."""
        return self.call("session/set_config_option", configId="model", value=model)

    def set_reasoning(self, effort):
        """Set reasoning effort (`auto`, `none`, `minimal`, `low`, `medium`, `high`, `xhigh`)."""
        return self.call("session/set_config_option", configId="reasoning_effort", value=effort)

    def set_title(self, title):
        """Persist a custom display title for this session."""
        return self.call("session/set_title", title=title)

    def history(self):
        """Return the prompt tree and branches for this session."""
        return self.call("_session/history")

    def rewind(self, prompt_id, restore="everything"):
        """Rewind to before `prompt_id` (`restore`: `everything`, `conversation`, `files`)."""
        return self.call("_session/rewind", promptId=prompt_id, restore=restore)

    def checkout(self, leaf):
        """Switch this session to a saved branch `leaf` from `history()`."""
        return self.call("_session/checkout", leaf=leaf)

    def close(self):
        """Release the session and stop any background runs it started."""
        return self.call("session/close")

    def delete(self):
        """Delete a closed session and its saved state."""
        return self.call("session/delete")

    def call(self, method, **params):
        """Any other request about this session."""
        return self.agent.call(method, {"sessionId": self.id, **params})
