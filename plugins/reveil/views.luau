local views = {}

-- What a run waits for, most urgent first.
local KINDS = {
	{ "recovery", "recovery" }, { "needs_reply", "reply" }, { "manual_review", "manual review" },
	{ "check_unavailable", "check unavailable" }, { "pr_closed", "PR closed" }, { "unclassified", "unclassified" },
}
local SUMS = {
	"needs_action", "merging", "recovery", "needs_reply", "manual_review", "check_unavailable", "pr_closed",
	"unclassified",
}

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
	if s.config_error then return "Config error", "error" end
	if s.suspended then return "Dispatch suspended", "error" end
	if s.backend_uncertain then return "Waiting for Tern", "warn" end
	if s.partial then return "Partially paused", "warn" end
	if s.retrying then return "Notification retry", "warn" end
	return nil, nil
end

-- A run that only waits for its pull request to merge asks nothing of anyone:
-- it is never a warning.
local function urgency(s)
	return if s.recovery > 0 then "error" elseif s.needs_action > 0 then "warn" else "muted"
end

local function oldest(s)
	return if s.oldest_action_secs then ` · oldest {duration(s.oldest_action_secs)}` else ""
end

-- "2 needs action · oldest 1h 5m"; when every one is a recovery, "2 recovery".
-- `brief` leaves the age to the card.
local function waiting(s, brief)
	local what = if s.needs_action == s.recovery then "recovery" else "needs action"
	return `{s.needs_action} {what}{if brief then "" else oldest(s)}`
end

-- "1 recovery · 2 reply". An older worker reports its recovery count alone:
-- the rest is "other", never guessed into a category.
local function kinds(s)
	local parts, rest = {}, s.needs_action
	for _, kind in KINDS do
		local n = s[kind[1]] or 0
		rest -= n
		if n > 0 then table.insert(parts, `{n} {kind[2]}`) end
	end
	if rest > 0 then table.insert(parts, `{rest} other`) end
	return table.concat(parts, " · ")
end

-- What waits for a human comes before everything else in a card.
local function attention(rows, s)
	table.insert(rows, { label = "Needs action", text = `{s.needs_action}{oldest(s)}`, tone = urgency(s) })
	if s.needs_action > 0 then table.insert(rows, { label = "By kind", text = kinds(s) }) end
	table.insert(rows, { label = "Waiting for merge", text = tostring(s.merging), tone = "muted" })
end

local function summary(s, brief)
	local text = `{s.occupied_slots}/{s.max_concurrent}`
	if (s.occupied_preflight_slots or 0) > 0 and (s.max_preflight_concurrent or 0) > 0 then
		text ..= ` · preflight {s.occupied_preflight_slots}/{s.max_preflight_concurrent}`
	end
	local problem, tone = issue(s)
	if problem then text ..= ` · {problem}` end
	if s.needs_action > 0 then
		return `{text} · {waiting(s, brief)}`, if tone == "error" then tone else urgency(s)
	end
	if problem then return text, tone end
	if s.merging > 0 then return `{text} · {s.merging} waiting for merge`, "muted" end
	if s.queued > 0 then return `{text} · {s.queued} queued`, "accent" end
	return text, if s.occupied_slots > 0 or (s.occupied_preflight_slots or 0) > 0 then "accent" else "muted"
end

-- What a machine that lends its runs to `id` says about it, with that machine.
-- Only an online machine's own report counts: it decides where a run goes.
local function lender(workers, id)
	if not id then return nil, nil end
	for _, worker in workers do
		for _, lent in (if worker.snapshot then worker.snapshot.workers or {} else {}) do
			if lent.id == id then return worker, lent end
		end
	end
	return nil, nil
end

-- "takes 1 more", or why the machine takes no runs.
local function room(lent)
	if not lent.online then return "offline" end
	if lent.unavailable then return `takes no runs: {lent.unavailable}` end
	if lent.capacity == 0 then return "takes no more runs" end
	return `takes {lent.capacity} more`
end

-- "1 run · takes 1 more". Tasks whose model provider is low on usage there
-- stay with the lender, however much room there is.
local function delegation(rows, label, lent)
	table.insert(rows, {
		label = label, text = `{lent.runs} {if lent.runs == 1 then "run" else "runs"} · {room(lent)}`,
		tone = if lent.online and not lent.unavailable then nil else "muted",
	})
	if lent.online and lent.low_providers and #lent.low_providers > 0 then
		table.insert(rows, {
			label = `Low usage on {lent.id}`, text = table.concat(lent.low_providers, ", "), tone = "warn",
		})
	end
end

-- Why a worker shows no counts, how old its last good sample is and how often
-- it came back after an outage.
local function offline(worker, now)
	local text = worker.problem
	if worker.sampled then text ..= ` · last sample {duration((now - worker.sampled) / 1000)} ago` end
	if worker.reconnects > 0 then text ..= ` · reconnected {worker.reconnects}×` end
	return text
end

-- One machine: what waits for a person there, its slots, and the runs it lends
-- or takes.
function views.worker(worker, workers, now)
	local name = worker.name or worker.id
	local s = worker.snapshot
	if not s then
		return {
			text = `{name} —`, tone = "warn",
			card = { { label = name, text = offline(worker, now), tone = "warn" } },
		}
	end
	local text, tone = summary(s, true)
	local rows = {}
	attention(rows, s)
	local problem, severity = issue(s)
	if problem then table.insert(rows, { label = "Status", text = problem, tone = severity }) end
	local used = if s.max_concurrent > 0 then s.occupied_slots / s.max_concurrent else 0
	table.insert(rows, {
		label = "Slots", text = `{s.occupied_slots}/{s.max_concurrent} · {s.queued} queued`, meter = used,
	})
	if (s.max_preflight_concurrent or 0) > 0 then
		table.insert(rows, {
			label = "Preflight slots", text = `{s.occupied_preflight_slots}/{s.max_preflight_concurrent}`,
		})
	end
	local origin, lent = lender(workers, worker.id)
	if origin and lent then
		text ..= ` · {room(lent)}`
		delegation(rows, `Takes from {origin.name or origin.id}`, lent)
	end
	-- Tern keeps the first 32 rows.
	for _, other in s.workers or {} do delegation(rows, `Lends to {other.id}`, other) end
	return { text = `{name} {text}`, tone = tone, value = used, card = rows }
end

function views.fleet(workers, now)
	local online, used, capacity, preflight_used, preflight_capacity, queued = 0, 0, 0, 0, 0, 0
	local all = {}
	local entries = {}
	local reported = {}
	for _, worker in workers do
		for _, token in (if worker.snapshot then worker.snapshot.lent or {} else {}) do reported[token] = true end
	end
	local tone = "muted"
	for index, worker in workers do
		local s = worker.snapshot
		-- Workers with a run to recover come first, then those with other
		-- actions, then the unavailable and the unhealthy; the longest wait leads.
		local text, severity, rank, wait = nil, "warn", 3, 0
		if s then
			online += 1
			used += s.occupied_slots
			capacity += s.max_concurrent
			preflight_used += s.occupied_preflight_slots or 0
			preflight_capacity += s.max_preflight_concurrent or 0
			queued += s.queued
			local _, lent = lender(workers, worker.id)
			for _, key in SUMS do all[key] = (all[key] or 0) + (s[key] or 0) end
			-- A run that its origin reports too counts there. Until the origin
			-- has learned of the wait, it counts here.
			for _, run in s.borrowed or {} do
				if reported[run.run] then
					all[run.kind] -= 1
					if run.kind ~= "merging" then all.needs_action -= 1 end
				end
			end
			if s.oldest_action_secs then
				wait = s.oldest_action_secs
				all.oldest_action_secs = math.max(all.oldest_action_secs or 0, wait)
			end
			text, severity = summary(s)
			if lent then text ..= ` · {room(lent)}` end
			rank = if s.recovery > 0 then 1 elseif s.needs_action > 0 then 2 elseif issue(s) then 3 else 4
		else
			text = offline(worker, now)
		end
		if severity == "error" or (severity == "warn" and tone ~= "error") then tone = severity end
		table.insert(entries, {
			rank = rank, wait = wait, index = index,
			row = { label = worker.name or worker.id, text = text, tone = severity },
		})
	end
	table.sort(entries, function(a, b)
		if a.rank ~= b.rank then return a.rank < b.rank end
		if a.wait ~= b.wait then return a.wait > b.wait end
		return a.index < b.index
	end)
	local count = `{online}/{#workers} online`
	local text = `Fleet {count}`
	local value = if capacity > 0 then used / capacity else 0
	-- Unavailable workers stay out of every total until they answer again.
	local rows = {}
	if online > 0 then
		local slots = `{used}/{capacity}`
		text ..= ` · {slots}`
		if all.needs_action > 0 then
			text ..= ` · {waiting(all)}`
		elseif all.merging > 0 then
			text ..= ` · {all.merging} waiting for merge`
		end
		attention(rows, all)
		table.insert(rows, { label = "Online workers", text = count })
		table.insert(rows, { label = "Slots", text = `{slots} · {queued} queued` })
		if preflight_capacity > 0 then
			table.insert(rows, { label = "Preflight slots", text = `{preflight_used}/{preflight_capacity}` })
		end
	else
		text ..= " · —"
		table.insert(rows, { label = "Online workers", text = count })
	end
	for _, entry in entries do table.insert(rows, entry.row) end
	return { text = text, tone = tone, value = value, card = rows }
end

return views
