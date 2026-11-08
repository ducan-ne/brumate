-- Prints one JSON line per change: every terminal block's foreground pid and
-- whether it is the focused block of the active window in a session that the
-- Rex app shows.

local function call(method, args)
  local ok, result = pcall(rex.call, method, args)
  if ok and type(result) == "table" then
    return result
  end
  return {}
end

local function snapshot()
  local shown = {}
  for _, c in ipairs(call("client.list").clients or {}) do
    if c.info and c.info.kind == "app" then
      for _, sid in ipairs(c.session_ids or {}) do
        shown[sid] = true
      end
    end
  end

  local blocks = {}
  for _, s in ipairs(call("session.list").sessions or {}) do
    local view = call("session.view", { session_id = s.session_id })
    for _, w in ipairs(view.windows or {}) do
      local active = shown[s.session_id] == true and w.window_id == view.active_window_id
      for _, layer in ipairs(w.layers or {}) do
        for _, b in ipairs(layer.blocks or {}) do
          if b.creator_name == "com.superlogical.terminal" then
            local p = call("block.method", {
              session_id = s.session_id,
              block_id = b.block_id,
              method = "process",
            })
            if p.foreground and p.foreground.pid then
              blocks[#blocks + 1] = {
                pid = p.foreground.pid,
                focused = active and w.focused_block_id == b.block_id,
              }
            end
          end
        end
      end
    end
  end
  print(rex.json.encode({ blocks = blocks }))
end

rex.on("session_view_changed", snapshot)
rex.on("terminal.process_changed", snapshot)
-- With --all, the script is attached to the sessions only after this file
-- finishes, so take the first snapshot later.
rex.after(0, snapshot)
