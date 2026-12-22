// Installed by `dsk setup`, which overwrites this file. `dsk setup --remove` deletes it.
// Tells dsk when a session runs commands, and the agent how much disk space they added.
// OpenCode 1 calls `server`, and OpenCode 2 calls `setup`.
import { spawn } from "node:child_process";
import { resolve as resolvePath } from "node:path";

const DSK = "__DSK__";
const TIMEOUT_MS = 3_000;

type Text = { type: "text"; text: string };
type Registered = Promise<unknown>;
type SessionEvent = { type: string; data?: { sessionID?: string }; properties?: { sessionID?: string } };
type ToolEvent = {
  sessionID: string;
  id: string;
  input: unknown;
  status?: "completed" | "error";
  result?: { content?: string | readonly unknown[] };
};

/** The parts of OpenCode 2's plugin context used here. */
type Context = {
  location: { directory: string };
  tool: { hook(name: "execute.before" | "execute.after", run: (event: ToolEvent) => Promise<void>): Registered };
  session: { hook(name: "context", run: (event: { sessionID: string; system: Text[] }) => Promise<void>): Registered };
  event: { subscribe(options: { types: string[]; signal: AbortSignal }): AsyncIterable<SessionEvent> };
};

/** Runs the hook. A missing or failing dsk must never get in the way, so it then says nothing. */
const tell = (event: string, session: string, cwd: string, more: Record<string, unknown> = {}): Promise<string> =>
  // A damaged dsk makes spawn throw at once, and OpenCode blocks a command whose hook fails.
  new Promise<string>((resolve) => {
    const child = spawn(DSK, ["hook", "opencode"], { stdio: ["pipe", "pipe", "ignore"], timeout: TIMEOUT_MS });
    const chunks: Buffer[] = [];
    child.stdout.on("data", (chunk: Buffer) => chunks.push(chunk));
    child.on("error", () => resolve(""));
    child.on("close", (code) => resolve(code === 0 ? Buffer.concat(chunks).toString("utf8").trim() : ""));
    child.stdin.on("error", () => resolve(""));
    child.stdin.end(JSON.stringify({ session_id: session, cwd, hook_event_name: event, ...more }));
  }).catch(() => "");

const field = (input: unknown, name: string): string | undefined => {
  const value = typeof input === "object" && input !== null ? Reflect.get(input, name) : undefined;
  return typeof value === "string" ? value : undefined;
};

const tracker = (directory: string) => {
  // Asked once per session, so that every request starts with the same text.
  const introductions = new Map<string, Promise<string>>();
  return {
    introduce: (session: string): Promise<string> => {
      const said = introductions.get(session) ?? tell("SessionStart", session, directory);
      introductions.set(session, said);
      return said;
    },
    begin: async (session: string, id: string, input: unknown): Promise<void> => {
      const command = field(input, "command");
      if (command === undefined) return;
      const cwd = resolvePath(directory, field(input, "workdir") ?? ".");
      await tell("PreToolUse", session, cwd, { tool_use_id: id, tool_input: { command } });
    },
    end: async (session: string, id: string, input: unknown): Promise<string> =>
      field(input, "command") === undefined ? "" : tell("PostToolUse", session, directory, { tool_use_id: id }),
    stop: (session: string | undefined): Promise<string> =>
      session === undefined ? Promise.resolve("") : tell("Stop", session, directory),
  };
};

export default {
  id: "dsk",

  async server({ directory }: { directory: string }) {
    const dsk = tracker(directory);
    type Call = { sessionID: string; callID: string };
    return {
      "experimental.chat.system.transform": async (input: { sessionID?: string }, output: { system: string[] }) => {
        const text = input.sessionID === undefined ? "" : await dsk.introduce(input.sessionID);
        if (text) output.system.push(text);
      },
      "tool.execute.before": (input: Call, output: { args: unknown }) =>
        dsk.begin(input.sessionID, input.callID, output.args),
      "tool.execute.after": async (input: Call & { args: unknown }, output?: { output?: string }) => {
        const text = await dsk.end(input.sessionID, input.callID, input.args);
        if (text && output !== undefined) output.output = `${output.output ?? ""}\n\n${text}`;
      },
      // OpenCode 2 does this itself. It lets a command such as `dsk session` tell which one it is in.
      "shell.env": async (input: { sessionID?: string }, output: { env: Record<string, string> }) => {
        if (input.sessionID !== undefined) output.env.OPENCODE_SESSION_ID = input.sessionID;
      },
      event: async ({ event }: { event: SessionEvent }) => {
        if (event.type === "session.idle") await dsk.stop(event.properties?.sessionID);
      },
    };
  },

  async setup(ctx: Context) {
    const dsk = tracker(ctx.location.directory);
    await ctx.session.hook("context", async (event) => {
      const text = await dsk.introduce(event.sessionID);
      if (text) event.system.push({ type: "text", text });
    });
    await ctx.tool.hook("execute.before", (event) => dsk.begin(event.sessionID, event.id, event.input));
    await ctx.tool.hook("execute.after", async (event) => {
      const text = await dsk.end(event.sessionID, event.id, event.input);
      if (!text || event.status !== "completed" || event.result === undefined) return;
      const content = event.result.content ?? [];
      const before = typeof content === "string" ? [{ type: "text" as const, text: content }] : content;
      event.result = { ...event.result, content: [...before, { type: "text" as const, text }] };
    });
    const stopped = new AbortController();
    const types = ["succeeded", "failed", "interrupted"].map((how) => `session.execution.${how}`);
    void (async () => {
      for await (const event of ctx.event.subscribe({ types, signal: stopped.signal })) await dsk.stop(event.data?.sessionID);
    })().catch(() => undefined);
    return () => stopped.abort();
  },
};
