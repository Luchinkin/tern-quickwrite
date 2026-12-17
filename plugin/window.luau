--!strict
-- Quick Write: supervises the native overlay helper (bin/quickwrite-helper.exe) for as
-- long as this window's plugin VM lives, and serves its requests about Tern panes:
--   {"t":"insert","text":…}  type text into the focused pane (the helper flattened it to one line)
--   {"t":"context","id":n}   reply {"t":"context","id":n,"data":{program,cwd,kind,title,selection,screen}}
-- Settings (the hold-to-talk key and the model) live in tern.kv and become helper arguments;
-- "Quick Write: Settings" changes them and restarts the helper.

local HELPER = tern.plugin.dir .. "/bin/quickwrite-helper.exe"
-- Exit status of a helper that found another one already running (another Tern window).
local ALREADY_RUNNING = 3
local MAX_RESTARTS = 5

-- Ids match the helper's `--trigger` names.
local TRIGGERS: { { id: string, label: string, detail: string } } = {
	{ id = "rctrl", label = "Right Ctrl", detail = "Right Ctrl shortcuts keep working" },
	{ id = "capslock", label = "Caps Lock", detail = "Caps Lock stops toggling capitals" },
	{ id = "scrolllock", label = "Scroll Lock", detail = "Its usual function is disabled" },
	{ id = "pause", label = "Pause/Break", detail = "Its usual function is disabled" },
	{ id = "apps", label = "Menu key", detail = "The context-menu key; it stops opening menus" },
}
for n = 13, 24 do
	table.insert(TRIGGERS, { id = "f" .. n, label = "F" .. n, detail = "For a mouse button or macro key mapped to it" })
end

-- omp model roles offered before concrete models; the model must accept images (screenshots).
local ROLES: { { id: string, detail: string } } = {
	{ id = "smol", detail = "omp's fast role (default)" },
	{ id = "default", detail = "omp's default role" },
	{ id = "slow", detail = "omp's slow, thorough role" },
	{ id = "vision", detail = "omp's vision role" },
	{ id = "tiny", detail = "omp's tiny role" },
}

local function setting(key: string, default: string): string
	local value = tern.kv.get(key)
	return if type(value) == "string" and value ~= "" then value else default
end

local function trigger_label(id: string): string
	for _, t in TRIGGERS do
		if t.id == id then
			return t.label
		end
	end
	return id
end

local child: Child? = nil
local stopping = false
local restarts = 0

local function send(msg: { [string]: any })
	local c = child
	if c then
		pcall(function()
			c:write(tern.json.encode(msg) .. "\n")
		end)
	end
end

local function focused_info(cx: WindowCx, pane: number): PaneInfo?
	for _, p in cx.session:panes() do
		if p.pane == pane then
			return p
		end
	end
	return nil
end

local function context(cx: WindowCx): { [string]: any }
	local data: { [string]: any } = {}
	local pane = cx.session:focused()
	if pane == nil then
		return data
	end
	local info = focused_info(cx, pane)
	if info then
		data.program = info.program
		data.cwd = info.cwd
		data.kind = info.kind
		data.title = info.title
	end
	local sel = cx.session:selection(pane, { max_chars = 8000 })
	if sel and sel.text ~= "" then
		data.selection = sel.text
	end
	local read = cx.session:read(pane, { lines = 40, scrollback = false, max_chars = 6000 })
	if type(read) == "table" then
		local r = read :: any
		if (r.kind == "terminal" or r.kind == "agent") and r.lines then
			data.screen = table.concat(r.lines, "\n")
		end
	end
	return data
end

local function on_line(line: string, cx: WindowCx?)
	local ok, msg = pcall(tern.json.decode, line)
	if not ok or type(msg) ~= "table" or cx == nil then
		return
	end
	if msg.t == "insert" and type(msg.text) == "string" then
		local pane = cx.session:focused()
		if pane then
			cx:run(pane, msg.text)
		end
	elseif msg.t == "context" then
		send({ t = "context", id = msg.id, data = context(cx) })
	end
end

local function start()
	if child ~= nil or stopping then
		return
	end
	local argv = { HELPER, "--trigger", setting("trigger", "rctrl"), "--model", setting("model", "smol") }
	local ok, spawned = pcall(tern.process.spawn, argv, {
		stdout = on_line,
		stderr = function(line: string)
			tern.log.warn("quickwrite helper: " .. line)
		end,
		exit = function(result: SpawnExit)
			child = nil
			if stopping or result.status == 0 or result.status == ALREADY_RUNNING then
				return
			end
			tern.log.warn("quickwrite helper exited with " .. tostring(result.status))
			if restarts < MAX_RESTARTS then
				restarts += 1
				tern.timer(2000, function()
					start()
				end)
			end
		end,
	})
	if ok then
		child = spawned
	else
		tern.log.error("quickwrite: cannot start " .. HELPER .. ": " .. tostring(spawned))
	end
end

local function stop()
	local c = child
	child = nil
	if c then
		-- Closing stdin ends the helper; omp goes with it through its job object.
		pcall(function()
			c:close_stdin()
		end)
	end
end

tern.on("unload", function(_cx)
	stopping = true
	stop()
end)

local function restart()
	stop()
	restarts = 0
	-- The old helper releases the hotkey as it exits; the new one waits up to 3 s for it.
	tern.timer(500, function()
		start()
	end)
end

local function pick_trigger(cx: WindowCx)
	local current = setting("trigger", "rctrl")
	local items: { any } = {}
	for _, t in TRIGGERS do
		table.insert(items, { label = t.label, detail = t.detail, current = t.id == current, id = t.id })
	end
	cx:pick({ items = items, placeholder = "Key to hold while speaking", icon = "mic" }):next(function(item: any, _err, cx2)
		if item == nil or item.id == current then
			return
		end
		tern.kv.set("trigger", item.id)
		restart()
		if cx2 then
			cx2:toast("info", "Quick Write", "Hold " .. item.label .. " to talk")
		end
	end)
end

local function pick_model(cx: WindowCx)
	cx:toast("info", "Quick Write", "Loading models…")
	tern.process.run({ HELPER, "--list-models" }, { timeout_ms = 30000 }, function(result: ProcessResult, cx2: WindowCx?)
		if cx2 == nil then
			return
		end
		local ok, catalog = pcall(tern.json.decode, result.stdout)
		if result.status ~= 0 or not ok or type(catalog) ~= "table" then
			cx2:toast("error", "Quick Write", "Could not list omp models", result.stderr)
			return
		end
		local current = setting("model", "smol")
		local items: { any } = {}
		for _, role in ROLES do
			table.insert(items, {
				label = role.id,
				detail = role.detail,
				group = "omp roles",
				current = role.id == current,
				id = role.id,
			})
		end
		for _, m in catalog.models do
			local provider = string.match(m.s, "^([^/]+)/") or "other"
			table.insert(items, { label = m.n, detail = m.s, group = provider, current = m.s == current, id = m.s })
		end
		cx2:pick({ items = items, placeholder = "Model that writes (must read images)", icon = "mic" }):next(
			function(item: any, _err, cx3)
				if item == nil or item.id == current then
					return
				end
				tern.kv.set("model", item.id)
				restart()
				if cx3 then
					cx3:toast("info", "Quick Write", "Model: " .. item.id)
				end
			end
		)
	end)
end

tern.command({
	id = "settings",
	title = "Quick Write: Settings",
	icon = "mic",
	run = function(cx)
		local items: { any } = {
			{ label = "Shortcut", detail = "Hold " .. trigger_label(setting("trigger", "rctrl")), id = "trigger" },
			{ label = "Model", detail = setting("model", "smol"), id = "model" },
			{ label = "Restart helper", detail = "Start the overlay and its omp again", id = "restart" },
		}
		cx:pick({ items = items, placeholder = "Quick Write settings", icon = "mic" }):next(function(item: any, _err, cx2)
			if item == nil or cx2 == nil then
				return
			end
			if item.id == "trigger" then
				pick_trigger(cx2)
			elseif item.id == "model" then
				pick_model(cx2)
			else
				restart()
				cx2:toast("info", "Quick Write", "Helper restarted")
			end
		end)
	end,
})

tern.command({
	id = "restart",
	title = "Quick Write: Restart helper",
	icon = "mic",
	run = function(cx)
		restart()
		cx:toast("info", "Quick Write", "Helper restarted")
	end,
})

start()
