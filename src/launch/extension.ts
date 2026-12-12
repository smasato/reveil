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
import { type FSWatcher, readFileSync, renameSync, unlinkSync, watch, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { ExtensionAPI, ExtensionContext } from "@oh-my-pi/pi-coding-agent";

type Phase = "idle" | "working" | "shutdown";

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
		approvals: [] as string[],
		blocked: 0,
		moved: [] as { event: string; session_file: string | null; at: string }[],
	};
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
	function publish(event: string, ctx: ExtensionContext) {
		try {
			const at = new Date().toISOString();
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
			writeFileSync(partial, JSON.stringify(state), { mode: 0o600 });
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

	function report(event: string, ctx: ExtensionContext, change?: () => void) {
		if (!reports(ctx)) return;
		change?.();
		publish(event, ctx);
	}

	// Esc can return an aborted prompt to the editor, even across --resume.
	// A resume is a new user message, not an edit to that draft. Watch only
	// for this instance's one-use file, never replay an earlier request.
	let inbox: FSWatcher | undefined;
	pi.on("session_start", (_event, ctx) => {
		if (!reports(ctx)) return;
		if (ctx.hasUI) {
			inbox = watch(dir, { persistent: false }, (_event, name) => {
				if (!state.resume_key || !name) return;
				const prefix = `resume-${state.resume_key}-`;
				if (!name.startsWith(prefix)) return;
				const expires = Number(name.slice(prefix.length));
				if (!Number.isSafeInteger(expires)) return;
				const path = join(dir, name);
				try {
					const prompt = readFileSync(path, "utf8");
					// The daemon withdraws an unclaimed file on cancellation.
					// Check the deadline here too, in case the daemon crashed.
					unlinkSync(path);
					if (Date.now() >= expires || state.phase !== "idle" || !ctx.isIdle()) return;
					if (state.moved.length || state.approvals.length) return;
					state.resume_key = randomUUID();
					void pi.sendUserMessage(prompt).catch(error => {
						ctx.ui.notify(`reveil: cannot resume: ${error}`, "error");
					});
				} catch (error) {
					if (error instanceof Error && "code" in error && error.code === "ENOENT") return;
					ctx.ui.notify(`reveil: cannot take resume request: ${error}`, "error");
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
			state.approvals = [];
			// Background work omp is still waiting for starts another loop.
			state.phase = event.willContinue ? "working" : "idle";
		}),
	);
	pi.on("tool_approval_requested", (event, ctx) =>
		report("tool_approval_requested", ctx, () => {
			state.approvals.push(event.toolCallId);
		}),
	);
	pi.on("tool_approval_resolved", (event, ctx) =>
		report("tool_approval_resolved", ctx, () => {
			state.approvals = state.approvals.filter((id) => id !== event.toolCallId);
		}),
	);
	pi.on("session_shutdown", (_event, ctx) => {
		inbox?.close();
		report("session_shutdown", ctx, () => {
			state.resume_key = null;
			state.phase = "shutdown";
		});
	});
}
