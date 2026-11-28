-- Run once per Lua ABI with LUA_CPATH pointing at the installed binary rock.
local vivid = require("vivid_sdk")
local host = vivid.presenter.start("tcp:127.0.0.1:0")
local ok, err = pcall(function()
  host:update_metrics(1, { columns = 80, rows = 24 })
  local pane = vivid.PaneSession.connect({
    endpoint_control = host.endpoint,
    root_secret = host:issue_pane_capability(1),
  })
  local pixels = string.char(23, 45, 67, 255)
  local accepted, invalid = pcall(pane.show_rgba, pane, 0, 1, "")
  assert(not accepted and vivid.error_info(invalid).kind == "invalid")
  pane:show_rgba(1, 1, pixels)
  assert(host:wait_for_media(1, 5.0))
  assert(host:capture_pane(1).layers[1].content.rgba == pixels)
  pane:close()
end)
host:close()
assert(ok, err)
print("captured RGBA 23,45,67,255")
