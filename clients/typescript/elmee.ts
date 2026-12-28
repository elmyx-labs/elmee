/**
 * Drive elmee or build a custom agent harness from TypeScript over ACP.
 *
 * One 5 MB native process serves every session, so open as many as your
 * application needs. Node's standard library only; copy this file into any project.
 *
 *     const agent = await Elmee.start();
 *     const session = await agent.session("/path/to/project", { systemPromptText: "Be brief." });
 *     for await (const update of session.stream("what does this project do?")) {
 *       if (update.sessionUpdate === "agent_message_chunk") process.stdout.write(update.content.text);
 *     }
 *
 * Functions become tools the model can call, served over the same connection —
 * no MCP server process, no port:
 *
 *     const agent = await Elmee.start({
 *       tools: { selection: { description: "What the user has selected.", inputSchema: { type: "object" }, call: () => editor.selection() } },
 *     });
 */
import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { createInterface } from "node:readline";

export type Update = { sessionUpdate: string; sessionId: string; [field: string]: any };
export type Tool = { description: string; inputSchema: object; call: (args: any) => unknown };
export type Options = {
  binary?: string;
  /** Passed to the binary: `["-m", "ollama/qwen3", "--role", "triage"]`. */
  args?: string[];
  /** The client capabilities to declare. */
  capabilities?: object;
  tools?: Record<string, Tool>;
  /** Answers what the agent asks of the client, such as `elicitation/create`. */
  onRequest?: (method: string, params: any) => unknown;
  /** Updates no stream is listening for: a child session's, or one between turns. */
  onUpdate?: (update: Update) => void;
  /** Connection-level notifications such as `auth/status_update`. */
  onNotification?: (method: string, params: any) => void;
};

export type SessionOptions = {
  mcpServers?: object[];
  /** Ergonomic shorthand for `systemPrompt` (`append` unless `replacePrompt` is true). */
  systemPromptText?: string;
  replacePrompt?: boolean;
  additionalDirs?: string[];
  [option: string]: unknown;
};

export class ElmeeError extends Error {
  code?: number;
  constructor(error: { message?: string; code?: number }) {
    super(error.message ?? "failed");
    this.code = error.code;
  }
}

export class Elmee {
  /** What the agent said it is and can do. */
  info: any;
  listeners = new Map<string, (update: Update) => void>();
  private process: ChildProcessWithoutNullStreams;
  private options: Options;
  private next = 1;
  private waiting = new Map<number, { resolve: (result: any) => void; reject: (error: Error) => void }>();

  private constructor(options: Options) {
    this.options = options;
    this.process = spawn(options.binary ?? "elmee", ["--acp", ...(options.args ?? [])], {
      stdio: ["pipe", "pipe", "inherit"],
    }) as unknown as ChildProcessWithoutNullStreams;
    createInterface({ input: this.process.stdout }).on("line", (line) => {
      let message: any;
      try {
        message = JSON.parse(line);
      } catch {
        return;
      }
      this.receive(message).catch(() => {});
    });
    const failPending = (error: Error) => {
      for (const { reject } of this.waiting.values()) reject(error);
      this.waiting.clear();
    };
    this.process.on("error", failPending);
    this.process.on("exit", () => failPending(new ElmeeError({ message: "the agent exited" })));
  }

  static async start(options: Options = {}): Promise<Elmee> {
    const agent = new Elmee(options);
    const hello = { protocolVersion: 1, clientCapabilities: options.capabilities ?? {} };
    agent.info = await agent.call("initialize", hello);
    return agent;
  }

  /** Inspect available `configOptions` (models, reasoning) before opening a session. */
  async sessionOptions(cwd?: string): Promise<any[]> {
    const reply = await this.call("session/options", cwd ? { cwd } : {});
    return reply.configOptions ?? [];
  }

  /** Ask who is currently signed in. */
  authStatus(): Promise<any> {
    return this.call("auth/status", {});
  }

  /** Open a session in `cwd`. */
  async session(cwd: string, options: SessionOptions = {}): Promise<Session> {
    const { mcpServers, systemPromptText, replacePrompt, additionalDirs, ...rest } = options;
    const servers = [...(mcpServers ?? [])];
    if (this.options.tools && Object.keys(this.options.tools).length > 0) {
      servers.push({ type: "acp", name: "host", serverId: "host" });
    }
    const payload: Record<string, unknown> = { cwd, ...rest, mcpServers: servers };
    if (systemPromptText !== undefined && payload.systemPrompt === undefined) {
      payload.systemPrompt = {
        mode: replacePrompt ? "override" : "append",
        content: [{ type: "text", text: systemPromptText }],
      };
    }
    if (additionalDirs !== undefined && payload.additionalDirectories === undefined) {
      payload.additionalDirectories = additionalDirs;
    }
    const opened = await this.call("session/new", payload);
    return new Session(this, opened.sessionId, opened.configOptions ?? []);
  }

  /** One request, answered. */
  call(method: string, params: object): Promise<any> {
    const id = this.next++;
    this.send({ id, method, params });
    return new Promise((resolve, reject) => this.waiting.set(id, { resolve, reject }));
  }

  /** One-way JSON-RPC notification (such as `session/cancel`). */
  notify(method: string, params: object = {}): void {
    this.send({ method, params });
  }

  close(): void {
    this.process.stdin.end();
  }

  private async receive(message: any): Promise<void> {
    if (message.method === "session/update") {
      const update = { ...message.params.update, sessionId: message.params.sessionId };
      (this.listeners.get(update.sessionId) ?? this.options.onUpdate)?.(update);
    } else if (message.method && message.id !== undefined) {
      const params = message.params ?? {};
      try {
        const result =
          message.method === "mcp/message" ? await this.tool(params) : await this.options.onRequest?.(message.method, params);
        this.send(result == null ? { id: message.id, error: { code: -32601, message: message.method } } : { id: message.id, result });
      } catch (error) {
        this.send({ id: message.id, error: { code: -32603, message: String(error) } });
      }
    } else if (message.method) {
      this.options.onNotification?.(message.method, message.params ?? {});
    } else if (this.waiting.has(message.id)) {
      const { resolve, reject } = this.waiting.get(message.id)!;
      this.waiting.delete(message.id);
      message.error ? reject(new ElmeeError(message.error)) : resolve(message.result);
    }
  }

  /** This process as an MCP server: the two requests a tool needs. */
  private async tool(params: any): Promise<object> {
    const tools = this.options.tools ?? {};
    const asked = params.params ?? {};
    if (params.method === "tools/list") {
      const listed = Object.entries(tools).map(([name, { description, inputSchema }]) => ({ name, description, inputSchema }));
      return { result: { tools: listed } };
    }
    if (params.method === "tools/call" && tools[asked.name]) {
      // A tool that throws is told to the model, which decides what to do next.
      const [text, isError] = await Promise.resolve(tools[asked.name].call(asked.arguments ?? {})).then(
        (value) => [typeof value === "object" && value !== null ? JSON.stringify(value) : String(value), false],
        (error) => [String(error), true],
      );
      return { result: { content: [{ type: "text", text }], isError } };
    }
    return { error: { code: -32601, message: params.method } };
  }

  private send(message: object): void {
    this.process.stdin.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
  }
}

export class Session {
  agent: Elmee;
  id: string;
  configOptions: any[];

  constructor(agent: Elmee, id: string, configOptions: any[] = []) {
    this.agent = agent;
    this.id = id;
    this.configOptions = configOptions;
  }

  /** Ask, and yield each update of the turn as it arrives. Returns why the turn stopped. */
  async *stream(text: string): AsyncGenerator<Update, string> {
    const queue: Update[] = [];
    const turn: { over: boolean; result?: any; error?: Error } = { over: false };
    let wake = () => {};
    this.agent.listeners.set(this.id, (update) => (queue.push(update), wake()));
    this.call("session/prompt", { prompt: [{ type: "text", text }] })
      .then((result) => (turn.result = result), (error) => (turn.error = error))
      .finally(() => ((turn.over = true), wake()));
    try {
      while (queue.length || !turn.over) {
        if (queue.length) yield queue.shift()!;
        else await new Promise<void>((resolve) => (wake = resolve));
      }
    } finally {
      this.agent.listeners.delete(this.id);
    }
    if (turn.error) throw turn.error;
    return turn.result.stopReason;
  }

  /** Ask, and return what the agent said once the turn ends. */
  async prompt(text: string): Promise<string> {
    let said = "";
    for await (const update of this.stream(text)) {
      if (update.sessionUpdate === "agent_message_chunk") said += update.content.text ?? "";
    }
    return said;
  }

  /** Queue mid-turn steering without cancelling the active turn. */
  steer(text: string, idleBehavior: "promptRequired" | "startTurn" = "promptRequired"): Promise<any> {
    return this.call("_session/steering", {
      prompt: [{ type: "text", text }],
      _meta: { steering: { idleBehavior } },
    });
  }

  /** Cancel the active turn on this session. */
  cancel(): void {
    this.agent.notify("session/cancel", { sessionId: this.id });
  }

  setModel(model: string): Promise<any> {
    return this.call("session/set_config_option", { configId: "model", value: model });
  }

  setReasoning(effort: string): Promise<any> {
    return this.call("session/set_config_option", { configId: "reasoning_effort", value: effort });
  }

  setTitle(title: string): Promise<any> {
    return this.call("session/set_title", { title });
  }

  history(): Promise<any> {
    return this.call("_session/history");
  }

  rewind(promptId: string, restore: "everything" | "conversation" | "files" = "everything"): Promise<any> {
    return this.call("_session/rewind", { promptId, restore });
  }

  checkout(leaf: string): Promise<any> {
    return this.call("_session/checkout", { leaf });
  }

  close(): Promise<any> {
    return this.call("session/close");
  }

  delete(): Promise<any> {
    return this.call("session/delete");
  }

  /** Any other request about this session. */
  call(method: string, params: object = {}): Promise<any> {
    return this.agent.call(method, { sessionId: this.id, ...params });
  }
}
