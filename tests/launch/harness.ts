// Drives the launch extension the way omp does: load the default export,
// then deliver events to the handlers it registered.
//
//   bun harness.ts <extension.ts> '<steps as JSON>'
//
// A step is { event, payload?, session_file?, instance? }. `session_file` is
// what the session manager reports for that step's instance from then on;
// `instance` (default 0) picks one of several loads of the module, as omp
// loads it again for a subagent session. Prints what each handler returned
// and the notifications the extension showed.
const [extension, script] = process.argv.slice(2);

type Handler = (event: unknown, ctx: unknown) => unknown;
type Instance = { handlers: Map<string, Handler>; sessionFile: string | null };

// The module under test is chosen by the caller, so it cannot be a static import.
const factory = (await import(extension)).default;
const instances = new Map<number, Instance>();
const notes: string[] = [];

async function load(id: number): Promise<Instance> {
	let instance = instances.get(id);
	if (!instance) {
		const handlers = new Map<string, Handler>();
		await factory({ on: (name: string, handler: Handler) => handlers.set(name, handler) });
		instance = { handlers, sessionFile: null };
		instances.set(id, instance);
	}
	return instance;
}

const results: unknown[] = [];
for (const step of JSON.parse(script)) {
	const instance = await load(step.instance ?? 0);
	if (step.session_file !== undefined) instance.sessionFile = step.session_file;
	const ctx = {
		hasUI: true,
		ui: { notify: (message: string) => notes.push(message) },
		sessionManager: {
			getSessionFile: () => instance.sessionFile,
			getSessionId: () => "session-id",
		},
	};
	const handler = instance.handlers.get(step.event);
	results.push(handler ? ((await handler(step.payload ?? {}, ctx)) ?? null) : "unhandled");
}
console.log(JSON.stringify({ results, notes }));
