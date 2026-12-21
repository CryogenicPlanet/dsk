// Installed by `dsk setup`, which overwrites this file. `dsk setup --remove` deletes it.
// Tells dsk when this session runs commands, and the agent how much disk space they added.
import { spawn } from "node:child_process";
import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";

const DSK = "__DSK__";
const TIMEOUT_MS = 3_000;

/** Runs the hook. A missing or failing dsk must never get in the way, so it then says nothing. */
const tell = (event: string, ctx: ExtensionContext, more: Record<string, unknown> = {}): Promise<string> =>
  // A damaged dsk makes spawn throw at once, and Pi blocks a command whose hook fails.
  new Promise<string>((resolve) => {
    const child = spawn(DSK, ["hook", "pi"], { stdio: ["pipe", "pipe", "ignore"], timeout: TIMEOUT_MS });
    const chunks: Buffer[] = [];
    child.stdout.on("data", (chunk: Buffer) => chunks.push(chunk));
    child.on("error", () => resolve(""));
    child.on("close", (code) => resolve(code === 0 ? Buffer.concat(chunks).toString("utf8").trim() : ""));
    child.stdin.on("error", () => resolve(""));
    const session = { session_id: ctx.sessionManager.getSessionId(), cwd: ctx.cwd };
    child.stdin.end(JSON.stringify({ ...session, hook_event_name: event, ...more }));
  }).catch(() => "");

const commandOf = (input: unknown): string | undefined => {
  if (typeof input !== "object" || input === null || !("command" in input)) return undefined;
  return typeof input.command === "string" ? input.command : undefined;
};

export default function dsk(pi: ExtensionAPI): void {
  const introduced = new Set<string>();

  pi.on("before_agent_start", async (_event, ctx) => {
    const id = ctx.sessionManager.getSessionId();
    if (introduced.has(id)) return undefined;
    introduced.add(id);
    const content = await tell("SessionStart", ctx);
    return content ? { message: { customType: "dsk", content, display: false } } : undefined;
  });

  pi.on("tool_call", async (event, ctx) => {
    const command = commandOf(event.input);
    if (command !== undefined) {
      await tell("PreToolUse", ctx, { tool_use_id: event.toolCallId, tool_input: { command } });
    }
    return undefined;
  });

  pi.on("tool_result", async (event, ctx) => {
    if (commandOf(event.input) === undefined) return undefined;
    const text = await tell("PostToolUse", ctx, { tool_use_id: event.toolCallId });
    if (!text) return undefined;
    // Leaving structuredContent out would drop it.
    const kept = event.structuredContent === undefined ? {} : { structuredContent: event.structuredContent };
    return { ...kept, content: [...event.content, { type: "text" as const, text }] };
  });

  pi.on("agent_settled", async (_event, ctx) => {
    await tell("Stop", ctx);
  });
}
