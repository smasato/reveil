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
local function waiting(s)
	local what = if s.needs_action == s.recovery then "recovery" else "needs action"
	return `{s.needs_action} {what}{oldest(s)}`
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

local function summary(s)
	local text = `{s.occupied_slots}/{s.max_concurrent}`
	local problem, tone = issue(s)
	if problem then text ..= ` · {problem}` end
	if s.needs_action > 0 then
		return `{text} · {waiting(s)}`, if tone == "error" then tone else urgency(s)
	end
	if problem then return text, tone end
	if s.merging > 0 then return `{text} · {s.merging} waiting for merge`, "muted" end
	if s.queued > 0 then return `{text} · {s.queued} queued`, "accent" end
	return text, if s.occupied_slots > 0 then "accent" else "muted"
end

-- Why a worker shows no counts, how old its last good sample is and how often
-- it came back after an outage.
local function offline(worker, now)
	local text = worker.problem
	if worker.sampled then text ..= ` · last sample {duration((now - worker.sampled) / 1000)} ago` end
	if worker.reconnects > 0 then text ..= ` · reconnected {worker.reconnects}×` end
	return text
end

function views.worker(worker, host, now)
	local s = worker.snapshot
	local name = worker.name or "Reveil"
	if not s then
		return {
			text = `{name} · {worker.problem}`, tone = "error",
			card = { { label = "Status", text = offline(worker, now), tone = "error" }, { label = "Host", text = host } },
		}
	end
	local text, tone = summary(s)
	local rows = {}
	attention(rows, s)
	table.insert(rows, { label = "Slots", text = `{s.occupied_slots}/{s.max_concurrent}` })
	table.insert(rows, { label = "Queued", text = tostring(s.queued) })
	table.insert(rows, { label = "Host", text = host })
	local problem, severity = issue(s)
	if problem then table.insert(rows, { label = "Status", text = problem, tone = severity }) end
	if worker.reconnects > 0 then
		table.insert(rows, { label = "Reconnects", text = tostring(worker.reconnects) })
	end
	return { text = `{name} {text}`, tone = tone, card = rows }
end

function views.fleet(workers, now)
	local online, used, capacity, queued = 0, 0, 0, 0
	local all = {}
	local entries = {}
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
			queued += s.queued
			for _, key in SUMS do all[key] = (all[key] or 0) + (s[key] or 0) end
			if s.oldest_action_secs then
				wait = s.oldest_action_secs
				all.oldest_action_secs = math.max(all.oldest_action_secs or 0, wait)
			end
			text, severity = summary(s)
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
	else
		text ..= " · —"
		table.insert(rows, { label = "Online workers", text = count })
	end
	for _, entry in entries do table.insert(rows, entry.row) end
	return { text = text, tone = tone, card = rows }
end

return views
