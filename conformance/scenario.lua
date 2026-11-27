-- Print this SDK's canonical conformance report.
--
-- Runs the same scenarios every binding runs and prints the same report, so the comparison is
-- between languages rather than between expectations. Run with the staged module on the C path:
--
--   LUA_CPATH="lua/?.so;;" luajit conformance/scenario.lua

local vivid = require("vivid_sdk")

local PIXELS = string.char(255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255)
local PANE = 1

local function constants()
  local values = {}
  for _, entry in ipairs(vivid.constant_table()) do
    values[entry.name] = vivid[entry.name]
  end
  return values
end

local function raster()
  local running = vivid.presenter.start("tcp:127.0.0.1:0")
  local ok, result = pcall(function()
    local capability = running:issue_pane_capability(PANE)
    running:update_metrics(PANE, { columns = 80, rows = 24, cell_width = 8, cell_height = 16 })
    local pane = vivid.PaneSession.connect({
      endpoint_control = running.endpoint,
      root_secret = capability,
      target_profile = vivid.PROFILE_TERMINAL_SURFACE,
    })
    local captured, err = pcall(function()
      pane:show_rgba(2, 2, PIXELS)
      local retained = running:wait_for_media(PANE, 5)
      local capture = running:capture_pane(PANE)
      local layer = capture.layers[1]
      -- The report carries the pixels, so the comparison is over bytes, not a summary of them.
      local kind, pixels = "none", {}
      if layer and layer.content.kind == "raster" then
        kind = "raster"
        pixels = { layer.content.rgba:byte(1, -1) }
      elseif layer then
        kind = "encodedImage"
      end
      return {
        retained = retained,
        layers = #capture.layers,
        skipped = #capture.skipped,
        contentKind = kind,
        pixels = pixels,
      }
    end)
    pane:close()
    if not captured then
      error(err, 0)
    end
    local deadline = os.time() + 3
    err.afterClose = #running:capture_pane(PANE).layers
    if err.afterClose > 0 then
      local idle = vivid.connect({dry_run=true})
      repeat
        idle:wait_event(0.01)
        err.afterClose = #running:capture_pane(PANE).layers
      until err.afterClose == 0 or os.time() >= deadline
      idle:close()
    end
    return err
  end)
  running:close()
  if not ok then
    error(result, 0)
  end
  return result
end

local function validation()
  local session = vivid.connect({ dry_run = true })
  local surface = session:create_surface({ logical_width = 2, logical_height = 2 })
  local result = {}
  for _, case in ipairs({ { "zeroRasterWidth", 0 }, { "oversizedRasterWidth", 8193 } }) do
    local ok, err = pcall(session.create_track, session, surface,
      { kind = "raster", width = case[2], height = 2 })
    result[case[1]] = not ok and vivid.error_info(err) ~= nil
  end
  session:close()
  return result
end

local function input_reset()
  local session = vivid.connect({ desktop = true, endpoint_control = os.getenv("VIVID_CONFORMANCE_INPUT_ENDPOINT"),
    root_secret = os.getenv("VIVID_CONFORMANCE_INPUT_SECRET") })
  local lane = session:open_input_lane(1)
  local enabled = lane:set_binding({producer_epoch=1, context_id=1, surface_id=1, surface_generation=1,
    requested_classes=vivid.INPUT_CLASS_KEYBOARD, reason=0, requested_watchdog_us=2000000})
  local reset = lane:wait_event(2)
  assert(reset and reset.kind == "reset", "expected input reset")
  local disabled = lane:set_binding({producer_epoch=2, context_id=0, surface_id=0, surface_generation=0,
    requested_classes=0, reason=1, requested_watchdog_us=0})
  lane:close()
  session:close()
  return { enabled=enabled.state, classes=enabled.effective_classes,
    reset={reset.producer_epoch, reset.grant_generation, reset.context_id, reset.surface_id, reset.surface_generation, reset.reason},
    disabled=disabled.state, disabledClasses=disabled.effective_classes }
end

local function playback()
  local session = vivid.connect({dry_run=true})
  local surface = session:create_surface({logical_width=2, logical_height=2})
  local track = session:create_track(surface, {kind="audio",sample_rate=48000, channels=1,mode=vivid.TRACK_MODE_TIMED,
    extradata="OpusHead" .. string.char(1,1,0,0,128,187,0,0,0,0,0)})
  local channel = session:open_track_channel(track)
  local packet = string.char(0,0)
  channel:send_audio(packet, {packet_id="9007199254740993", pts_us=-20000, duration_us=20000})
  local before = session:query_track(track)
  session:play(track, {minimum_buffer_us=20000, maximum_latency_us=100000})
  session:pause(track)
  session:flush(track, 1)
  local ok, err = pcall(session.flush, session, track, 1)
  local stale = not ok and vivid.error_info(err) ~= nil
  session:recover_channel(track, packet)
  local after = session:query_track(track)
  session:close()
  return { mode=before.mode, firstId=tostring(before.last_media_id), firstGeneration=before.channel_generation,
    staleEpochRejected=stale, epoch=after.media_epoch, recoveredGeneration=after.channel_generation, recoveredId=tostring(after.last_media_id) }
end

-- JSON with sorted keys. Integers print exactly on every Lua, including those whose numbers are
-- doubles; an empty table is an array, which is what the pixel list is when there are none.
local function encode(value)
  local kind = type(value)
  if kind == "boolean" then
    return tostring(value)
  elseif kind == "number" then
    if math.type and math.type(value) == "integer" then
      return tostring(value)
    end
    return value % 1 == 0 and string.format("%.0f", value) or string.format("%.17g", value)
  elseif kind == "string" then
    return '"' .. value:gsub('[%c"\\]', function(c)
      return string.format("\\u%04x", c:byte())
    end) .. '"'
  end
  if next(value) == nil or #value > 0 then
    local parts = {}
    for index = 1, #value do
      parts[index] = encode(value[index])
    end
    return "[" .. table.concat(parts, ",") .. "]"
  end
  local keys = {}
  for key in pairs(value) do
    keys[#keys + 1] = key
  end
  table.sort(keys)
  local parts = {}
  for index, key in ipairs(keys) do
    parts[index] = encode(key) .. ":" .. encode(value[key])
  end
  return "{" .. table.concat(parts, ",") .. "}"
end

io.write(encode({ constants = constants(), raster = raster(), validation = validation(), input = input_reset(), playback = playback() }), "\n")
