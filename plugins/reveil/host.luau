local views = require("./views")
local home = tern.getenv("HOME")
local config = tern.getenv("XDG_CONFIG_HOME") or home .. "/.config"
local fleetPath = config .. "/reveil/fleet.json"
local fleet = tern.fs.exists(fleetPath)
local host = "Local"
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

local function localCommand()
	local installed = home .. "/.local/bin/reveil"
	return { if tern.fs.exists(installed) then installed else "reveil", "--json", "status", "--worker", "--watch" }
end

local function remoteCommand(entry)
	-- No interactive prompts, implicit host trust, forwarding or shell fragments from config.
	assert(type(entry.ssh) == "string" and string.match(entry.ssh, "^[%w_][%w_.@-]*$"), "Invalid SSH destination")
	local binary = entry.binary
	if binary then
		assert(type(binary) == "string" and string.match(binary, "^/[%w_./-]+$"), "Expected an absolute reveil path")
	end
	return {
		"/usr/bin/ssh", "-T", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes", "-oClearAllForwardings=yes",
		"-oForwardAgent=no", "-oConnectTimeout=5", "-oServerAliveInterval=5", "-oServerAliveCountMax=2",
		"--", entry.ssh, "exec", binary or '"$HOME/.local/bin/reveil"', "--json", "status", "--worker", "--watch",
	}
end

if fleet then
	local entries = tern.json.decode(tern.fs.read(fleetPath, 65536))
	-- Five summary rows leave 27 rows in a Tern widget card.
	assert(type(entries) == "table" and #entries >= 1 and #entries <= 27, "Expected 1–27 workers in fleet.json")
	local ids, destinations = {}, {}
	for _, entry in ipairs(entries) do
		assert(validId(entry.id) and not ids[entry.id], "Invalid or duplicate worker id")
		local localWorker = entry["local"] == true
		assert(localWorker ~= (entry.ssh ~= nil), "Specify either local or ssh for each worker")
		local destination = entry.ssh or true
		assert(not destinations[destination], "Duplicate worker destination")
		ids[entry.id], destinations[destination] = true, true
		table.insert(workers, {
			id = entry.id, problem = "Connecting", reconnects = 0, remote = not localWorker,
			command = if localWorker then localCommand() else remoteCommand(entry),
		})
	end
	tern.chrome.widget("fleet", {
		name = "Reveil Fleet",
		description = "Runs that need action, online workers and execution slots",
		render = function() return fleetView end,
	})
else
	-- Keep the last slot across a restart while the local daemon is unavailable.
	local saved = tern.kv.get("identity") or {}
	workers[1] = {
		id = saved.id or "status", name = saved.name, problem = "Connecting", reconnects = 0,
		command = localCommand(),
	}
end

local function refresh(worker)
	-- Only the worker's own host may offer its individual widget. Otherwise
	-- Tern switches providers on focus and can hide a disconnected stream.
	if fleet then
		fleetView = views.fleet(workers, tern.now())
		tern.chrome.refresh()
		return
	end
	worker.view = views.worker(worker, host, tern.now())
	if worker.slot ~= worker.id or worker.label ~= worker.name then
		if worker.slot and worker.slot ~= worker.id then tern.chrome.widget(worker.slot, nil) end
		worker.slot, worker.label = worker.id, worker.name
		tern.chrome.widget(worker.id, {
			name = worker.name or (if worker.id == "status" then "Reveil" else worker.id),
			description = "Runs that need action, scheduler slots and the queue on this host",
			render = function() return worker.view end,
		})
	end
	tern.chrome.refresh()
end

-- The last good sample's time, the reconnect count and the known action
-- tokens outlive an outage: a stream that comes back is compared with them.
local function unavailable(worker, reason)
	if worker.problem == reason then return end
	worker.snapshot, worker.problem, worker.last = nil, reason, nil
	refresh(worker)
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
		if known and not known[token] and not seen[token] then new += 1 end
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
		local text = if total == 1 then "1 new run needs action" else `{total} new runs need action`
		text = if from == 1 then `Worker {label}: {text}` else `{text} on {from} workers`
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
		return unavailable(worker, "Invalid response")
	end
	if not s.online then return unavailable(worker, "Daemon offline") end
	if fleet and s.worker_id ~= worker.id then return unavailable(worker, "Worker ID mismatch") end
	if (s.worker_id and not validId(s.worker_id)) or (s.worker_name and type(s.worker_name) ~= "string") then
		return unavailable(worker, "Invalid identity")
	end
	for _, key in COUNTS do
		if not count(s[key]) then return unavailable(worker, "Invalid counts") end
	end
	if not actionable(s) then return unavailable(worker, "Invalid counts") end
	-- A worker's own daemon announces its runs on its machine. Only the runs of
	-- remote workers are unheard of here.
	if worker.remote and macos then
		local new = newActions(worker, s.action_tokens)
		if new > 0 then announce(worker, new) end
	end
	if worker.problem and worker.sampled then worker.reconnects += 1 end
	worker.sampled = now
	local id, name = s.worker_id or "status", s.worker_name or s.worker_id
	if not fleet and (worker.id ~= id or worker.name ~= name) then
		tern.kv.set("identity", { id = id, name = name })
	end
	worker.id, worker.name = id, name
	worker.snapshot, worker.problem, worker.last = s, nil, line
	refresh(worker)
end

local function start(worker)
	worker.received = tern.now()
	local ok, child = pcall(tern.process.spawn, worker.command, {
		stdout = function(line) accept(worker, line) end,
		exit = function(result)
			worker.child = nil
			unavailable(worker, if result.status == 255 then "Disconnected" else "Read failed")
		end,
	})
	if ok then
		worker.child = child
	else
		unavailable(worker, "CLI unavailable")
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
			unavailable(worker, "Stale")
			worker.child:kill()
		end
		-- The age of its last good sample grows while a worker stays unavailable.
		if worker.problem and worker.sampled then aging = worker end
	end
	if aging then refresh(aging) end
	tern.timer(5000, tick)
end

tern.on("unload", function()
	for _, worker in workers do
		if worker.child then worker.child:kill() end
	end
end)
refresh(workers[1])
if not fleet then
	tern.process.run({ "/bin/hostname", "-s" }, { timeout_ms = 4000 }, function(result)
		host = string.match(result.stdout, "^%S+") or host
		refresh(workers[1])
	end)
end
tick()
