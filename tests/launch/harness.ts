// Drives the launch extension the way omp does: load the default export,
// then deliver events to the handlers it registered.
//
//   bun harness.ts <extension.ts> '<steps as JSON>'
//
// A step is { event, payload?, session_file?, instance?, snapshot? }.
// `session_file` is what the session manager reports for that step's
// instance from then on; `instance` (default 0) picks one of several loads
// of the module, as omp loads it again for a subagent session. A snapshot
// records the contents of state.json after that step.
import { existsSync, renameSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const [extension, script] = process.argv.slice(2);

type Handler = (event: unknown, ctx: unknown) => unknown;
type Instance = { handlers: Map<string, Handler>; sessionFile: string | null };

// The module under test is chosen by the caller, so it cannot be a static import.
const factory = (await import(extension)).default;
const instances = new Map<number, Instance>();
const notes: string[] = [];
const messages: string[] = [];
let managedTimers = 0;
let clearedTimers = 0;
const received = Promise.withResolvers<void>();

async function load(id: number): Promise<Instance> {
	let instance = instances.get(id);
	if (!instance) {
		const handlers = new Map<string, Handler>();
		await factory({
			on: (name: string, handler: Handler) => handlers.set(name, handler),
			sendUserMessage: async (text: string) => {
				messages.push(text);
				received.resolve();
			},
		});
		instance = { handlers, sessionFile: null };
		instances.set(id, instance);
	}
	return instance;
}

const results: unknown[] = [];
const snapshots: string[] = [];
for (const step of JSON.parse(script)) {
	const instance = await load(step.instance ?? 0);
	if (step.session_file !== undefined) instance.sessionFile = step.session_file;
	const ctx = {
		hasUI: true,
		isIdle: () => true,
		ui: { notify: (message: string) => notes.push(message) },
		sessionManager: {
			getSessionFile: () => instance.sessionFile,
			getSessionId: () => "session-id",
		},
		setInterval: (fn: () => void, ms: number) => {
			managedTimers += 1;
			const handle = setInterval(fn, ms);
			handle.unref();
			return handle;
		},
		clearTimer: (handle: NodeJS.Timeout) => {
			clearedTimers += 1;
			clearInterval(handle);
		},
	};
	if (step.event === "resume") {
		const dir = process.env.REVEIL_LAUNCH_DIR;
		if (!dir) throw new Error("missing launch directory");
		const { resume_key } = await Bun.file(join(dir, "state.json")).json();
		const expires = step.expired ? Date.now() - 1 : Date.now() + 30000;
		const request = join(dir, `resume-${resume_key}-${expires}`);
		const partial = join(dir, `.resume-${resume_key}.tmp`);
		writeFileSync(partial, step.text);
		renameSync(partial, request);
		// An expired request is unlinked without sending a message.
		if (step.expired) {
			const deadline = Date.now() + 2000;
			while (existsSync(request)) {
				if (Date.now() >= deadline) throw new Error("expired request was not taken");
				await Bun.sleep(5);
			}
		} else {
			const timer = setTimeout(() => received.reject(new Error("resume was not delivered")), 2000);
			await received.promise;
			clearTimeout(timer);
		}
		continue;
	}
	const handler = instance.handlers.get(step.event);
	results.push(handler ? ((await handler(step.payload ?? {}, ctx)) ?? null) : "unhandled");
	if (step.snapshot === true) {
		const dir = process.env.REVEIL_LAUNCH_DIR;
		if (!dir) throw new Error("missing launch directory");
		snapshots.push(await Bun.file(join(dir, "state.json")).text());
	}
}
console.log(JSON.stringify({ results, notes, messages, snapshots, managedTimers, clearedTimers }));
