local home = tern.getenv("HOME")
local config = tern.getenv("XDG_CONFIG_HOME") or home .. "/.config"
local fleetPath = config .. "/reveil/fleet.json"
local configured = tern.fs.exists(fleetPath)
-- Tern prefers the focused remote host's widget. Keep an implicit local
-- fleet in its own window so it cannot replace another host's aggregate.
if configured ~= (tern.context == "host") then return end

local views = require("./views")
local workers = {}
local fleetView
local announcing = false
local macos = tern.runtime and tern.runtime.os == "macos"
local COUNTS = { "occupied_slots", "max_concurrent", "queued", "blocked", "recovery", "merging" }
local ACTIONS = { "needs_reply", "manual_review", "check_unavailable", "pr_closed", "unclassified" }

local function validId(id)
	return type(id) == "string" and #id <= 32 and id ~= "status" and id ~= "fleet"
		and string.match(id, "^[a-z][a-z0-9-]*$") ~= nil
end

local ICONS = { "server", "monitor", "laptop" }

-- Task names cross the connection only for a worker that fleet.json opts in.
local function watching(command, tasks)
	for _, word in { "--json", "status", "--worker", "--watch" } do table.insert(command, word) end
	if tasks then table.insert(command, "--tasks") end
	return command
end

local function localCommand(tasks)
	local installed = home .. "/.local/bin/reveil"
	return watching({ if tern.fs.exists(installed) then installed else "reveil" }, tasks)
end

local function remoteCommand(entry)
	-- No interactive prompts, implicit host trust, forwarding or shell fragments from config.
	assert(type(entry.ssh) == "string" and string.match(entry.ssh, "^[%w_][%w_.@-]*$"), "Invalid SSH destination")
	local binary = entry.binary
	if binary then
		assert(type(binary) == "string" and string.match(binary, "^/[%w_./-]+$"), "Expected an absolute reveil path")
	end
	return watching({
		"/usr/bin/ssh", "-T", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes", "-oClearAllForwardings=yes",
		"-oForwardAgent=no", "-oConnectTimeout=5", "-oServerAliveInterval=5", "-oServerAliveCountMax=2",
		"--", entry.ssh, "exec", binary or '"$HOME/.local/bin/reveil"',
	}, entry.tasks)
end

if configured then
	local entries = tern.json.decode(tern.fs.read(fleetPath, 65536))
	assert(type(entries) == "table" and #entries >= 1 and #entries <= 27, "Expected 1–27 machines in fleet.json")
	local ids, destinations = {}, {}
	for _, entry in ipairs(entries) do
		assert(validId(entry.id) and not ids[entry.id], "Invalid or duplicate machine ID")
		local localWorker = entry["local"] == true
		assert(localWorker ~= (entry.ssh ~= nil), "Specify either local or ssh for each machine")
		assert(entry.icon == nil or table.find(ICONS, entry.icon), "Expected icon server, monitor or laptop")
		assert(entry.tasks == nil or type(entry.tasks) == "boolean", "Expected true or false for tasks")
		local destination = entry.ssh or true
		assert(not destinations[destination], "Duplicate machine destination")
		ids[entry.id], destinations[destination] = true, true
		table.insert(workers, {
			id = entry.id, icon = entry.icon or "server", problem = "connecting", reconnects = 0,
			remote = not localWorker,
			command = if localWorker then localCommand(entry.tasks) else remoteCommand(entry),
		})
	end
else
	-- Only explicitly configured workers pin the identity returned by the daemon.
	workers[1] = { name = "Local", problem = "connecting", reconnects = 0, command = localCommand(false) }
end

local STYLES = { "text", "bar", "ring" }
tern.chrome.widget("fleet", {
	name = "Reveil Fleet",
	description = tern.i18n.t("widget.fleet"),
	icon = "server",
	styles = STYLES,
	render = function() return fleetView end,
})
-- Without fleet.json the fleet is this machine alone, so one widget says it all.
if configured then
	for _, worker in workers do
		tern.chrome.widget(worker.id, {
			name = `Reveil {worker.id}`,
			description = tern.i18n.t("widget.worker", { id = worker.id }),
			icon = worker.icon,
			styles = STYLES,
			render = function() return worker.view end,
		})
	end
end

local function refresh()
	local now = tern.now()
	fleetView = views.fleet(workers, now)
	for _, worker in workers do
		if worker.id then worker.view = views.worker(worker, workers, now) end
	end
	tern.chrome.refresh()
end

-- The last good sample's time, the reconnect count and the known action
-- tokens outlive an outage: a stream that comes back is compared with them.
local function unavailable(worker, reason)
	if worker.problem == reason then return end
	worker.snapshot, worker.problem, worker.last = nil, reason, nil
	refresh()
end

local function count(value)
	return type(value) == "number" and value >= 0 and value % 1 == 0
end

-- A worker older than the action breakdown sends blocked, recovery and merging
-- alone: its needs_action is derived and its breakdown stays unknown, not zero.
-- A newer one must agree with itself. False for counts that do not add up.
local function actionable(s)
	local action = s.blocked - s.merging
	if action < s.recovery then return false end
	if s.needs_action == nil then
		s.needs_action, s.oldest_action_secs, s.action_tokens = action, nil, nil
		for _, key in ACTIONS do s[key] = nil end
		return true
	end
	local total = s.recovery
	for _, key in ACTIONS do
		if not count(s[key]) then return false end
		total += s[key]
	end
	local oldest, tokens = s.oldest_action_secs, s.action_tokens
	if s.needs_action ~= action or total ~= action or (oldest ~= nil and not count(oldest)) then return false end
	if tokens == nil then return true end
	if type(tokens) ~= "table" or #tokens ~= action then return false end
	for index = 1, action do
		if type(tokens[index]) ~= "string" then return false end
	end
	return true
end

-- The tasks that hold a slot, when they were asked for.
local function named(s)
	if s.running == nil then return true end
	if type(s.running) ~= "table" then return false end
	for _, run in s.running do
		if type(run) ~= "table" or type(run.task) ~= "string" or not count(run.secs) then
			return false
		end
	end
	return true
end

-- The workers this machine delegates to, and the blocked runs it shares with another
-- machine. An older worker sends none of them.
local function delegated(s)
	if s.workers ~= nil then
		if type(s.workers) ~= "table" then return false end
		for _, lent in s.workers do
			if type(lent) ~= "table" or not validId(lent.id) or type(lent.online) ~= "boolean"
				or not count(lent.runs) or not count(lent.capacity)
				or (lent.unavailable ~= nil and type(lent.unavailable) ~= "string") then
				return false
			end
			if lent.low_providers ~= nil then
				if type(lent.low_providers) ~= "table" then return false end
				for _, provider in lent.low_providers do
					if type(provider) ~= "string" then return false end
				end
			end
		end
	end
	if s.lent ~= nil then
		if type(s.lent) ~= "table" then return false end
		for _, token in s.lent do
			if type(token) ~= "string" then return false end
		end
	end
	if s.oldest_non_borrowed_action_secs ~= nil and not count(s.oldest_non_borrowed_action_secs) then return false end
	if s.borrowed ~= nil then
		if type(s.borrowed) ~= "table" then return false end
		local kinds = {}
		for _, run in s.borrowed do
			if type(run) ~= "table" or type(run.run) ~= "string" then return false end
			if run.age_secs ~= nil and not count(run.age_secs) then return false end
			local kind = run.kind
			if kind ~= "merging" and kind ~= "recovery" and not table.find(ACTIONS, kind) then return false end
			kinds[kind] = (kinds[kind] or 0) + 1
			-- Each one is among the counts, so a total never drops below 0.
			if not count(s[kind]) or kinds[kind] > s[kind] then return false end
		end
	end
	return true
end

-- Whether another machine already showed this wait: a delegated run reports it from
-- its origin and from the machine that executes it.
local function knownElsewhere(worker, token)
	for _, other in workers do
		if other ~= worker and other.known and other.known[token] then return true end
	end
	return false
end

-- A token names one wait of one run, so a run that replaces another at the same
-- count is new. The first sample only sets what is known, and a stream that
-- comes back is compared with what it showed before: neither announces a wait
-- again. A worker without tokens starts over once it sends them.
local function newActions(worker, tokens)
	if not tokens then
		worker.known = nil
		return 0
	end
	local known, seen, new = worker.known, {}, 0
	for index = 1, #tokens do
		local token = tokens[index]
		if known and not known[token] and not seen[token] and not knownElsewhere(worker, token) then new += 1 end
		seen[token] = true
	end
	worker.known = seen
	return new
end

-- Streams that report in the same moment, as after a wake, share one notification.
local function announce(worker, new)
	worker.unannounced = (worker.unannounced or 0) + new
	if announcing then return end
	announcing = true
	tern.timer(2000, function()
		announcing = false
		local total, from, label = 0, 0, nil
		for _, other in workers do
			if other.unannounced then
				total, from, label = total + other.unannounced, from + 1, other.name or other.id
				other.unannounced = nil
			end
		end
		local text = tern.i18n.t("notice.new", { count = total })
		text = if from == 1 then tern.i18n.t("notice.worker", { id = label, text = text })
			else tern.i18n.t("notice.workers", { text = text, count = from })
		-- As the daemon hands over its own notices: the text is an argument, never script source.
		pcall(tern.process.run, {
			"/usr/bin/osascript", "-e", "on run argv",
			"-e", 'display notification (item 1 of argv) with title "Reveil Fleet" sound name "Glass"',
			"-e", "end run", text,
		}, { timeout_ms = 10000 }, function() end)
	end)
end

local function accept(worker, line)
	local now = tern.now()
	worker.received = now
	if worker.last == line then
		worker.sampled = now
		return
	end
	local ok, s = pcall(tern.json.decode, line)
	if not ok or type(s) ~= "table" or type(s.online) ~= "boolean" then
		return unavailable(worker, "invalid_response")
	end
	if not s.online then return unavailable(worker, "daemon_offline") end
	if worker.id and s.worker_id ~= worker.id then return unavailable(worker, "worker_id_mismatch") end
	if (s.worker_id and not validId(s.worker_id)) or (s.worker_name and type(s.worker_name) ~= "string") then
		return unavailable(worker, "invalid_identity")
	end
	for _, key in COUNTS do
		if not count(s[key]) then return unavailable(worker, "invalid_counts") end
	end
	if s.occupied_preflight_slots ~= nil or s.max_preflight_concurrent ~= nil then
		if not count(s.occupied_preflight_slots) or not count(s.max_preflight_concurrent) then
			return unavailable(worker, "invalid_counts")
		end
	end
	if not actionable(s) or not delegated(s) or not named(s) then return unavailable(worker, "invalid_counts") end
	-- A worker's own daemon announces its runs on its machine. Only the runs of
	-- remote workers are unheard of here.
	if worker.remote and macos then
		local new = newActions(worker, s.action_tokens)
		if new > 0 then announce(worker, new) end
	end
	if worker.problem and worker.sampled then worker.reconnects += 1 end
	worker.sampled = now
	worker.name = s.worker_name or s.worker_id or "Local"
	worker.snapshot, worker.problem, worker.last = s, nil, line
	refresh()
end

local function start(worker)
	worker.received = tern.now()
	local ok, child = pcall(tern.process.spawn, worker.command, {
		stdout = function(line) accept(worker, line) end,
		exit = function(result)
			worker.child = nil
			unavailable(worker, if result.status == 255 then "disconnected" else "read_failed")
		end,
	})
	if ok then
		worker.child = child
	else
		unavailable(worker, "cli_unavailable")
	end
end

-- Streams emit a heartbeat every five seconds, even when counts are unchanged.
-- Drop stale counts before reconnecting; never sum two streams for one worker.
local function tick()
	local aging
	for _, worker in workers do
		if not worker.child then
			start(worker)
		elseif tern.now() - worker.received > 15000 then
			unavailable(worker, "stale")
			worker.child:kill()
		end
		-- The age of its last good sample grows while a worker stays unavailable.
		if worker.problem and worker.sampled then aging = worker end
	end
	if aging then refresh() end
	tern.timer(5000, tick)
end

tern.on("unload", function()
	for _, worker in workers do
		if worker.child then worker.child:kill() end
	end
end)
tern.on("locale", refresh)
refresh()
tick()
