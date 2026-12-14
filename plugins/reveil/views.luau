local views = {}

local function issue(s)
	if s.config_error then return "Config error", "error" end
	if s.suspended then return "Dispatch suspended", "error" end
	if s.backend_uncertain then return "Waiting for Tern", "warn" end
	if s.partial then return "Partially paused", "warn" end
	if s.retrying then return "Notification retry", "warn" end
	return nil, nil
end

local function summary(s)
	local problem, tone = issue(s)
	local text = `{s.occupied_slots}/{s.max_concurrent}`
	if problem then return `{text} · {problem}`, tone end
	if s.recovery > 0 then return `{text} · {s.recovery} recovery`, "error" end
	if s.blocked > 0 then
		return `{text} · {s.blocked} blocked`, if s.blocked == s.merging then "muted" else "warn"
	end
	if s.queued > 0 then return `{text} · {s.queued} queued`, "accent" end
	return text, if s.occupied_slots > 0 then "accent" else "muted"
end

function views.worker(worker, host)
	local s = worker.snapshot
	local name = worker.name or "Reveil"
	if not s then
		return { text = `{name} · {worker.problem}`, tone = "error", title = `Host: {host}\n{worker.problem}` }
	end
	local text, tone = summary(s)
	local lines = {
		`Host: {host}`, `Slots: {s.occupied_slots}/{s.max_concurrent}`, `Queued: {s.queued}`,
		`Blocked: {s.blocked}`, `Needs recovery: {s.recovery}`, `Waiting for merge: {s.merging}`,
	}
	local problem = issue(s)
	if problem then table.insert(lines, problem) end
	return { text = `{name} {text}`, tone = tone, title = table.concat(lines, "\n") }
end

function views.fleet(workers)
	local online, used, capacity, queued, blocked, recovery = 0, 0, 0, 0, 0, 0
	local rows = {}
	local tone = "muted"
	for _, worker in workers do
		local s = worker.snapshot
		local text, severity = worker.problem, "warn"
		if s then
			online += 1
			used += s.occupied_slots
			capacity += s.max_concurrent
			queued += s.queued
			blocked += s.blocked
			recovery += s.recovery
			text, severity = summary(s)
		end
		if severity == "error" or (severity == "warn" and tone ~= "error") then tone = severity end
		table.insert(rows, { label = worker.name or worker.id, text = text, tone = severity })
	end
	local count = `{online}/{#workers} online`
	local slots = if online > 0 then `{used}/{capacity}` else "—"
	local text = `Fleet {count} · {slots}`
	if recovery > 0 then
		text ..= ` · {recovery} recovery`
		tone = "error"
	elseif blocked > 0 then
		text ..= ` · {blocked} blocked`
	end
	table.insert(rows, 1, { label = "Online workers", text = count })
	table.insert(rows, 2, { label = "Slots", text = slots })
	table.insert(rows, 3, { label = "Queued", text = tostring(queued) })
	table.insert(rows, 4, { label = "Blocked", text = tostring(blocked) })
	table.insert(rows, 5, { label = "Needs recovery", text = tostring(recovery) })
	return { text = text, tone = tone, card = rows }
end

return views
