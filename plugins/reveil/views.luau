local t = tern.i18n.t
local views = {}

-- What a run waits for, most urgent first.
local KINDS = { "recovery", "needs_reply", "manual_review", "check_unavailable", "pr_closed", "unclassified" }
local ISSUES = { "config_error", "suspended", "backend_uncertain", "partial", "retrying" }
-- Tern keeps the first 32 rows of a card.
local MAX_ROWS = 32

-- Whole minutes: a wait arrives with every sample and should not redraw each time.
local function duration(secs)
	local minutes = math.floor(secs / 60)
	if minutes < 1 then return "<1m" end
	local hours = math.floor(minutes / 60)
	if hours < 1 then return `{minutes}m` end
	local days = math.floor(hours / 24)
	if days < 1 then
		return if minutes % 60 > 0 then `{hours}h {minutes % 60}m` else `{hours}h`
	end
	return if hours % 24 > 0 then `{days}d {hours % 24}h` else `{days}d`
end

local function issue(s)
	for index, key in ISSUES do
		if s[key] then return t(`issue.{key}`), if index <= 2 then "error" else "warn" end
	end
	return nil, nil
end

-- A run that only waits for its pull request to merge asks nothing of anyone:
-- it is never a warning.
local function severity(s)
	local _, tone = issue(s)
	if tone == "error" or s.recovery > 0 then return "error" end
	if tone or s.needs_action > 0 then return "warn" end
	return if s.occupied_slots > 0 or (s.occupied_preflight_slots or 0) > 0 then "accent" else "muted"
end

local function heading(rows, key, label)
	table.insert(rows, { heading = true, text = t(`section.{key}`), label = label })
end

-- What waits for a human comes before everything else in a card.
local function attention(rows, s)
	local total = tostring(s.needs_action)
	if s.needs_action == 0 then
		total = t("card.none")
	elseif s.oldest_action_secs then
		total = t("card.oldest", { count = s.needs_action, age = duration(s.oldest_action_secs) })
	end
	heading(rows, "attention", total)
	-- An older worker reports its recovery count alone: the rest is "other",
	-- never guessed into a category.
	local rest = s.needs_action
	for _, kind in KINDS do
		local n = s[kind] or 0
		rest -= n
		if n > 0 then
			table.insert(rows, {
				label = t(`kind.{kind}`), text = tostring(n), tone = if kind == "recovery" then "error" else "warn",
			})
		end
	end
	if rest > 0 then table.insert(rows, { label = t("kind.other"), text = tostring(rest), tone = "warn" }) end
	if s.merging > 0 then
		table.insert(rows, { label = t("kind.merging"), text = tostring(s.merging), tone = "muted" })
	end
end

-- One bar per slot: a full one is in use, a stub is free.
local function slots(rows, s)
	heading(rows, "slots", `{s.occupied_slots} / {s.max_concurrent}`)
	local bars = {}
	for index = 1, math.min(s.max_concurrent, 120) do
		bars[index] = if index <= s.occupied_slots then { value = 1, tone = "accent" } else { value = 0.12, tone = "muted" }
	end
	if #bars > 0 then table.insert(rows, { chart = { series = bars, max = 1 } }) end
	if s.queued > 0 then table.insert(rows, { label = t("card.queued"), text = tostring(s.queued) }) end
	if (s.occupied_preflight_slots or 0) > 0 then
		table.insert(rows, {
			label = t("card.preflight"), text = `{s.occupied_preflight_slots} / {s.max_preflight_concurrent}`,
		})
	end
end

-- The tasks that hold a slot, longest first. `named` says on which machine.
local function running(rows, tasks, named)
	if #tasks == 0 then return end
	table.sort(tasks, function(a, b)
		if a.secs ~= b.secs then return a.secs > b.secs end
		return a.task < b.task
	end)
	heading(rows, "running", tostring(#tasks))
	for _, run in tasks do
		local age = duration(run.secs)
		-- Task IDs are ASCII and have no length limit. Only shorten the card text.
		local task = if #run.task > 200 then string.sub(run.task, 1, 197) .. "..." else run.task
		table.insert(rows, { label = if named then `{run.on} · {age}` else age, text = task })
	end
end

local function finish(rows)
	if #rows > MAX_ROWS then
		local more = #rows - MAX_ROWS + 1
		for index = #rows, MAX_ROWS, -1 do rows[index] = nil end
		rows[MAX_ROWS] = { text = t("card.more", { count = more }), tone = "muted" }
	end
	return rows
end

-- Only the online origin decides whether it can delegate to this worker.
local function originFor(workers, id)
	if not id then return nil, nil end
	for _, worker in workers do
		for _, lent in (if worker.snapshot then worker.snapshot.workers or {} else {}) do
			if lent.id == id then return worker, lent end
		end
	end
	return nil, nil
end

-- How many runs the worker can accept, or why it is unavailable.
local function room(lent)
	if not lent.online then return t("room.offline") end
	if lent.unavailable then
		local key = string.gsub(string.lower(lent.unavailable), " ", "_")
		return t("room.paused", { reason = t(`reason.{key}`, { default = lent.unavailable }) })
	end
	if lent.capacity == 0 then return t("room.full") end
	return t("room.more", { count = lent.capacity })
end

local function delegation(rows, label, lent)
	local text = room(lent)
	if lent.online then text = `{t("card.runs", { count = lent.runs })} · {text}` end
	table.insert(rows, {
		label = label, text = text,
		tone = if not lent.online or lent.unavailable then "muted" else nil,
	})
	if lent.online and lent.low_providers and #lent.low_providers > 0 then
		table.insert(rows, {
			label = t("card.low_quota", { id = lent.id }), text = table.concat(lent.low_providers, ", "), tone = "warn",
		})
	end
end

-- Why a worker shows no counts, how old its last good sample is and how often
-- it came back after an outage.
local function offline(worker, now)
	local parts = { t(`problem.{worker.problem}`) }
	if worker.sampled then
		table.insert(parts, t("card.last_sample", { age = duration((now - worker.sampled) / 1000) }))
	end
	if worker.reconnects > 0 then table.insert(parts, t("card.reconnected", { count = worker.reconnects })) end
	return table.concat(parts, " · ")
end

-- The most pressing state replaces the icon of the machine.
local function icon(s, lent, normal)
	if s.needs_action > 0 then return "bell" end
	if issue(s) then return "warn" end
	if lent and (not lent.online or lent.unavailable) then return "pause" end
	return normal
end

local function load(s)
	return if s.max_concurrent > 0 then s.occupied_slots / s.max_concurrent else 0
end

-- One machine: what waits for a person there, its slots and tasks, and the
-- runs it delegates or executes.
function views.worker(worker, workers, now)
	local name = worker.name or worker.id
	local s = worker.snapshot
	if not s then
		return {
			text = `{name} —`, icon = "plug", tone = "warn",
			card = { { label = t("card.status"), text = offline(worker, now), tone = "warn" } },
		}
	end
	local text = `{name} {s.occupied_slots}/{s.max_concurrent}`
	if s.needs_action > 0 then text ..= ` · {s.needs_action}` end
	local rows = {}
	local problem, tone = issue(s)
	if problem then table.insert(rows, { label = t("card.status"), text = problem, tone = tone }) end
	attention(rows, s)
	slots(rows, s)
	running(rows, s.running or {}, false)
	local origin, lent = originFor(workers, worker.id)
	if lent or #(s.workers or {}) > 0 then heading(rows, "delegation") end
	if origin and lent then
		if lent.online and not lent.unavailable and lent.capacity > 0 then text ..= ` · +{lent.capacity}` end
		delegation(rows, t("card.origin", { id = origin.name or origin.id }), lent)
	end
	for _, other in s.workers or {} do delegation(rows, t("card.worker", { id = other.id }), other) end
	return { text = text, icon = icon(s, lent, worker.icon), tone = severity(s), value = load(s), card = finish(rows) }
end

function views.fleet(workers, now)
	-- Unavailable workers stay out of every total until they answer again.
	local all = {
		needs_action = 0, merging = 0, occupied_slots = 0, max_concurrent = 0, queued = 0,
		occupied_preflight_slots = 0, max_preflight_concurrent = 0,
	}
	for _, kind in KINDS do all[kind] = 0 end
	local online, entries, tasks, reported = 0, {}, {}, {}
	for _, worker in workers do
		for _, token in (if worker.snapshot then worker.snapshot.lent or {} else {}) do reported[token] = true end
	end
	local tone = "muted"
	for index, worker in workers do
		local s = worker.snapshot
		local name = worker.name or worker.id
		-- Workers with a run to recover come first, then those with other
		-- actions, then the unavailable and the unhealthy; the longest wait leads.
		local text, level, rank, wait, meter = nil, "warn", 3, 0, nil
		if s then
			online += 1
			for key in all do
				if key ~= "oldest_action_secs" then all[key] += s[key] or 0 end
			end
			-- A run that its origin reports too counts there. Until the origin
			-- has learned of the wait, it counts here.
			local excluded, age = 0, s.oldest_non_borrowed_action_secs
			for _, run in s.borrowed or {} do
				if reported[run.run] then
					all[run.kind] -= 1
					if run.kind ~= "merging" then excluded += 1 end
				elseif run.kind ~= "merging" and run.age_secs then
					age = math.max(age or 0, run.age_secs)
				end
			end
			all.needs_action -= excluded
			-- The machine-wide age (all older snapshots have) may include an excluded wait.
			if excluded == 0 then age = s.oldest_action_secs end
			if s.needs_action > excluded and age then
				all.oldest_action_secs = math.max(all.oldest_action_secs or 0, age)
			end
			wait = s.oldest_action_secs or 0
			for _, run in s.running or {} do table.insert(tasks, { task = run.task, secs = run.secs, on = name }) end
			local parts = { `{s.occupied_slots} / {s.max_concurrent}` }
			local problem = issue(s)
			if problem then table.insert(parts, problem) end
			if s.needs_action > 0 then
				table.insert(parts, t("card.needs_action", { count = s.needs_action }))
			end
			local _, lent = originFor(workers, worker.id)
			if lent then table.insert(parts, room(lent)) end
			text, level, meter = table.concat(parts, " · "), severity(s), load(s)
			rank = if s.recovery > 0 then 1 elseif s.needs_action > 0 then 2 elseif problem then 3 else 4
		else
			text = offline(worker, now)
		end
		if level == "error" or (level == "warn" and tone ~= "error") or (level == "accent" and tone == "muted") then
			tone = level
		end
		table.insert(entries, {
			rank = rank, wait = wait, index = index,
			row = { label = name, text = text, tone = if level == "accent" then nil else level, meter = meter },
		})
	end
	table.sort(entries, function(a, b)
		if a.rank ~= b.rank then return a.rank < b.rank end
		if a.wait ~= b.wait then return a.wait > b.wait end
		return a.index < b.index
	end)
	local text = if online > 0 then `{all.occupied_slots}/{all.max_concurrent}` else "—"
	if online > 0 and all.needs_action > 0 then text ..= ` · {all.needs_action}` end
	local count = t("card.online", { online = online, total = #workers })
	if online < #workers then text ..= ` · {count}` end
	local rows = {}
	if online > 0 then
		attention(rows, all)
		slots(rows, all)
	end
	heading(rows, "workers", count)
	for _, entry in entries do table.insert(rows, entry.row) end
	running(rows, tasks, true)
	local state = if all.needs_action > 0 then "bell"
		elseif online < #workers then "plug"
		elseif tone == "warn" or tone == "error" then "warn"
		else "server"
	return { text = text, icon = state, tone = tone, value = load(all), card = finish(rows) }
end

return views
