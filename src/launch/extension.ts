// reveil's reporter inside one omp launch. The launch guard (`reveil launch`)
// sets REVEIL_LAUNCH_DIR and REVEIL_LAUNCH_ID; without them this does nothing.
//
// It keeps `state.json` in the launch directory current, so reveil can tell
// what the conversation is doing without reading the terminal, and it cancels
// the commands that would replace the conversation in this process (`/new`,
// `/resume`, `/branch`). A switch it could not cancel is recorded in `moved`.
//
// omp loads this module once more for every subagent session. Only the
// instance that runs the launch's own conversation reports: the first
// conversation seen takes the `owner` file, and other conversations' instances
// stay silent.
//
// `src/launch.rs` reads the file; the field names are shared with its `State`.
import { randomUUID } from "node:crypto";
import { readdirSync, readFileSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { ExtensionAPI, ExtensionContext, ToolApprovalRequestedEvent } from "@oh-my-pi/pi-coding-agent";

type Phase = "idle" | "working" | "shutdown";
type PendingApproval = {
	toolCallId: string;
	report: { tool: string | undefined; target: string | undefined; requested_at: string };
};

// Keep these display allowlists in sync with the untrusted-state reader in launch.rs.
const approvalTools: Readonly<Record<string, true>> = {
	ast_edit: true,
	ast_grep: true,
	bash: true,
	browser: true,
	computer: true,
	debug: true,
	edit: true,
	eval: true,
	find: true,
	github: true,
	gitlab: true,
	glob: true,
	grep: true,
	learn: true,
	lsp: true,
	manage_skill: true,
	memory_edit: true,
	read: true,
	retain: true,
	security_scan: true,
	task: true,
	web_search: true,
	write: true,
};
const bashTargets: ReadonlyArray<readonly [string, string]> = [
	["git commit", "Git commit"],
	["git fetch", "Git fetch"],
	["git pull", "Git pull"],
	["git push", "Git push"],
	["gh pr create", "GitHub PR create"],
	["gh pr edit", "GitHub PR update"],
	["gh pr merge", "GitHub PR merge"],
];
const githubTargets: Readonly<Record<string, string>> = {
	pr_checkout: "GitHub PR checkout",
	pr_create: "GitHub PR create",
	pr_push: "GitHub PR push",
	pr_update: "GitHub PR update",
};

function matchBashTarget(command: string): string | undefined {
	// No shell syntax, quoted arguments, multi-line or truncated previews.
	if (command.length > 2048 || /[^A-Za-z0-9 ._/-]/u.test(command)) return;
	return bashTargets.find(
		([operation]) =>
			command.startsWith(operation) &&
			(command.length === operation.length || command[operation.length] === " "),
	)?.[1];
}

function matchGithubTarget(args: unknown): string | undefined {
	if (
		args !== null &&
		typeof args === "object" &&
		"op" in args &&
		typeof args.op === "string" &&
		Object.hasOwn(githubTargets, args.op)
	) {
		return githubTargets[args.op];
	}
}

function approvalTarget(tool: string | undefined, event: ToolApprovalRequestedEvent): string | undefined {
	if (tool !== "bash" && tool !== "github") return;
	// omp 19.9+ provides structured tool inputs; prefer them over rendered prompts.
	if ("input" in event && event.input !== undefined) {
		const input: unknown = event.input;
		if (tool === "bash") {
			if (input !== null && typeof input === "object" && "command" in input && typeof input.command === "string") {
				return matchBashTarget(input.command);
			}
			return;
		}
		return matchGithubTarget(input);
	}
	// Fallback for omp 19.6-19.8, which provides only a rendered prompt.
	const full: unknown = event.prompt?.full;
	if (typeof full !== "string" || full.length > 2048) return;
	let header = `Allow tool: ${tool}\n`;
	if (event.reason) {
		if (event.reason.length > 256 || /[\r\n]/u.test(event.reason)) return;
		header += `Reason: ${event.reason}\n`;
	}
	if (!full.startsWith(header)) return;
	const detail = full.slice(header.length);
	if (tool === "bash") {
		const prefix = "Command: ";
		if (!detail.startsWith(prefix)) return;
		return matchBashTarget(detail.slice(prefix.length));
	}
	const prefix = "Arguments:\n";
	if (!detail.startsWith(prefix)) return;
	try {
		return matchGithubTarget(JSON.parse(detail.slice(prefix.length)));
	} catch {
		// omp can render arguments that aren't valid JSON (e.g. multi-line strings).
	}
}

export default function reveilLaunch(pi: ExtensionAPI) {
	const dir = process.env.REVEIL_LAUNCH_DIR;
	const launchId = process.env.REVEIL_LAUNCH_ID;
	if (!dir || !launchId) return;

	const file = join(dir, "state.json");
	const owner = join(dir, "owner");
	const state = {
		launch_id: launchId,
		pid: process.pid,
		seq: 0,
		updated_at: "",
		phase: "idle" as Phase,
		session_file: null as string | null,
		session_id: null as string | null,
		turns: 0,
		resume_key: null as string | null,
		stop_reason: null as string | null,
		blocked: 0,
		moved: [] as { event: string; session_file: string | null; at: string }[],
	};
	// Provider tool call IDs can repeat across concurrent loops. omp's
	// approvalId identifies the request; retain tool call IDs on disk.
	const approvals = new Map<string, PendingApproval>();
	let owns: boolean | undefined;
	let warned = false;

	// Decided once, at this instance's first event. Never throws.
	function reports(ctx: ExtensionContext): boolean {
		if (owns !== undefined) return owns;
		let current = "";
		try {
			current = ctx.sessionManager.getSessionFile() ?? "";
			writeFileSync(owner, current, { flag: "wx", mode: 0o600 });
			owns = true;
		} catch {
			try {
				// Taken: report only as the conversation that took it.
				owns = readFileSync(owner, "utf8") === current;
			} catch {
				// No owner could be written. `publish` hits the same failure
				// and shows it to the human.
				owns = true;
			}
		}
		return owns;
	}

	// Never throws: omp drops the result of a handler that throws, and a
	// cancelling handler must still return its cancellation.
	function publish(event: string, ctx: ExtensionContext, change?: (at: string) => void) {
		try {
			const at = new Date().toISOString();
			change?.(at);
			const current = ctx.sessionManager.getSessionFile() ?? null;
			if (state.session_file === null) {
				state.session_file = current;
				state.session_id = ctx.sessionManager.getSessionId() ?? null;
			} else if (current !== state.session_file && state.moved.at(-1)?.session_file !== current) {
				state.moved.push({ event, session_file: current, at });
			}
			state.seq += 1;
			state.updated_at = at;
			const partial = `${file}.tmp`;
			writeFileSync(
				partial,
				JSON.stringify({
					...state,
					approvals: Array.from(approvals.values(), ({ toolCallId }) => toolCallId),
					approval: approvals.values().next().value?.report,
				}),
				{ mode: 0o600 },
			);
			renameSync(partial, file);
		} catch (error) {
			if (warned) return;
			warned = true;
			try {
				ctx.ui.notify(`reveil: cannot write ${file}: ${error}`, "error");
			} catch {}
		}
	}

	function cancel(event: string, ctx: ExtensionContext) {
		if (!reports(ctx)) return;
		state.blocked += 1;
		publish(event, ctx);
		try {
			ctx.ui.notify("reveil: this conversation belongs to a reveil run and cannot be replaced here", "warning");
		} catch {}
		return { cancel: true };
	}

	function report(event: string, ctx: ExtensionContext, change?: (at: string) => void) {
		if (!reports(ctx)) return;
		publish(event, ctx, change);
	}

	// reveil's prompts arrive here, not through the editor: the composer drops
	// input that arrives before it can send, and Esc can return an aborted
	// prompt to it, even across --resume. Each prompt is a new user message,
	// never an edit to that draft. Look only
	// for this instance's one-use file, never replay an earlier request.
	// Poll instead of watching the directory: on macOS a watcher sometimes
	// starts without ever reporting a change, and the prompt would be lost.
	let inbox: { stop: () => void } | undefined;
	let inboxWarned = false;
	function notifyError(ctx: ExtensionContext, message: string) {
		try {
			ctx.ui.notify(message, "error");
		} catch {}
	}
	function startInbox(ctx: ExtensionContext, tick: () => void): { stop: () => void } {
		if (typeof ctx.setInterval === "function" && typeof ctx.clearTimer === "function") {
			const handle = ctx.setInterval(tick, 200);
			return { stop: () => ctx.clearTimer(handle) };
		}
		const handle = setInterval(tick, 200);
		handle.unref();
		return { stop: () => clearInterval(handle) };
	}
	pi.on("session_start", (_event, ctx) => {
		if (!reports(ctx)) return;
		if (ctx.hasUI) {
			inbox?.stop();
			inbox = startInbox(ctx, () => {
				if (!state.resume_key) return;
				const prefix = `resume-${state.resume_key}-`;
				try {
					const name = readdirSync(dir).find((name) => name.startsWith(prefix));
					if (!name) return;
					const expires = Number(name.slice(prefix.length));
					if (!Number.isSafeInteger(expires)) return;
					const path = join(dir, name);
					const prompt = readFileSync(path, "utf8");
					// The daemon withdraws an unclaimed file on cancellation.
					// Check the deadline here too, in case the daemon crashed.
					unlinkSync(path);
					if (Date.now() >= expires || state.phase !== "idle" || !ctx.isIdle()) return;
					if (state.moved.length || approvals.size) return;
					state.resume_key = randomUUID();
					void pi.sendUserMessage(prompt).catch((error) => {
						notifyError(ctx, `reveil: cannot submit the prompt: ${error}`);
					});
				} catch (error) {
					if (error instanceof Error && "code" in error && error.code === "ENOENT") return;
					// Say it once, but keep looking: the failure may pass.
					if (inboxWarned) return;
					inboxWarned = true;
					notifyError(ctx, `reveil: cannot take the prompt request: ${error}`);
				}
			});
			state.resume_key = randomUUID();
		}
		publish("session_start", ctx);
	});
	pi.on("session_before_switch", (_event, ctx) => cancel("session_before_switch", ctx));
	pi.on("session_before_branch", (_event, ctx) => cancel("session_before_branch", ctx));
	pi.on("session_switch", (_event, ctx) => report("session_switch", ctx));
	pi.on("session_branch", (_event, ctx) => report("session_branch", ctx));
	pi.on("session_tree", (_event, ctx) => report("session_tree", ctx));
	pi.on("agent_start", (_event, ctx) =>
		report("agent_start", ctx, () => {
			state.phase = "working";
			state.stop_reason = null;
		}),
	);
	pi.on("agent_end", (event, ctx) =>
		report("agent_end", ctx, () => {
			const last = event.messages?.findLast((message) => message.role === "assistant");
			state.turns += 1;
			state.stop_reason = last && "stopReason" in last && typeof last.stopReason === "string" ? last.stopReason : null;
			approvals.clear();
			// Background work omp is still waiting for starts another loop.
			state.phase = event.willContinue ? "working" : "idle";
		}),
	);
	pi.on("tool_approval_requested", (event, ctx) =>
		report("tool_approval_requested", ctx, (at) => {
			const name: unknown = event.toolName;
			const tool = typeof name === "string" && name.length <= 32 && Object.hasOwn(approvalTools, name)
				? name
				: undefined;
			const id = event.toolCallId;
			approvals.set(event.approvalId, {
				toolCallId: id.length > 0 && id.length <= 128 && !/[^A-Za-z0-9_-]/u.test(id) ? id : randomUUID(),
				report: { tool, target: approvalTarget(tool, event), requested_at: at },
			});
		}),
	);
	pi.on("tool_approval_resolved", (event, ctx) =>
		report("tool_approval_resolved", ctx, () => {
			approvals.delete(event.approvalId);
		}),
	);
	pi.on("session_shutdown", (_event, ctx) => {
		inbox?.stop();
		inbox = undefined;
		report("session_shutdown", ctx, () => {
			state.resume_key = null;
			approvals.clear();
			state.phase = "shutdown";
		});
	});
}
