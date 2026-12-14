local views = require("./views")
local home = tern.getenv("HOME")
local config = tern.getenv("XDG_CONFIG_HOME") or home .. "/.config"
local fleetPath = config .. "/reveil/fleet.json"
local fleet = tern.fs.exists(fleetPath)
local host = "Local"
local workers = {}
local fleetView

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
			id = entry.id, problem = "Connecting",
			command = if localWorker then localCommand() else remoteCommand(entry),
		})
	end
	tern.chrome.widget("fleet", {
		name = "Reveil Fleet",
		description = "Online workers, execution slots and blocked tasks",
		render = function() return fleetView end,
	})
else
	-- Keep the last slot across a restart while the local daemon is unavailable.
	local saved = tern.kv.get("identity") or {}
	workers[1] = { id = saved.id or "status", name = saved.name, problem = "Connecting", command = localCommand() }
end

local function refresh(worker)
	-- Only the worker's own host may offer its individual widget. Otherwise
	-- Tern switches providers on focus and can hide a disconnected stream.
	if fleet then
		fleetView = views.fleet(workers)
		tern.chrome.refresh()
		return
	end
	worker.view = views.worker(worker, host)
	if worker.slot ~= worker.id or worker.label ~= worker.name then
		if worker.slot and worker.slot ~= worker.id then tern.chrome.widget(worker.slot, nil) end
		worker.slot, worker.label = worker.id, worker.name
		tern.chrome.widget(worker.id, {
			name = worker.name or (if worker.id == "status" then "Reveil" else worker.id),
			description = "Scheduler slots, blocked tasks and recovery on this host",
			render = function() return worker.view end,
		})
	end
	tern.chrome.refresh()
end

local function unavailable(worker, reason)
	if worker.problem == reason then return end
	worker.snapshot, worker.problem, worker.last = nil, reason, nil
	refresh(worker)
end

local function accept(worker, line)
	worker.received = tern.now()
	if worker.last == line then return end
	local ok, s = pcall(tern.json.decode, line)
	if not ok or type(s) ~= "table" or type(s.online) ~= "boolean" then
		return unavailable(worker, "Invalid response")
	end
	if not s.online then return unavailable(worker, "Daemon offline") end
	if fleet and s.worker_id ~= worker.id then return unavailable(worker, "Worker ID mismatch") end
	if (s.worker_id and not validId(s.worker_id)) or (s.worker_name and type(s.worker_name) ~= "string") then
		return unavailable(worker, "Invalid identity")
	end
	for _, key in { "occupied_slots", "max_concurrent", "queued", "blocked", "recovery", "merging" } do
		local value = s[key]
		if type(value) ~= "number" or value < 0 or value % 1 ~= 0 then
			return unavailable(worker, "Invalid counts")
		end
	end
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
	for _, worker in workers do
		if not worker.child then
			start(worker)
		elseif tern.now() - worker.received > 15000 then
			unavailable(worker, "Stale")
			worker.child:kill()
		end
	end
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
