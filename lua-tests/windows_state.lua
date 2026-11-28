-- A fresh LuaJIT host owns two successive Lua states. Only those states load the SDK.
local ffi = require("ffi")
ffi.cdef[[
  typedef struct lua_State lua_State;
  lua_State *luaL_newstate(void);
  void luaL_openlibs(lua_State *);
  int luaL_loadstring(lua_State *, const char *);
  int lua_pcall(lua_State *, int, int, int);
  const char *lua_tolstring(lua_State *, int, size_t *);
  void lua_close(lua_State *);
  void *__stdcall GetModuleHandleA(const char *);
]]
local lua = ffi.load("lua51")
local kernel = ffi.load("kernel32")
local name = "vivid_sdk.dll"
assert(kernel.GetModuleHandleA(name) == nil, "the host already loaded the SDK")
local first
for _ = 1, 2 do
  local state = lua.luaL_newstate()
  assert(state ~= nil, "could not create a Lua state")
  lua.luaL_openlibs(state)
  local code = "assert(require('vivid_sdk.presenter') == require('vivid_sdk').presenter)"
  if lua.luaL_loadstring(state, code) ~= 0 or lua.lua_pcall(state, 0, 0, 0) ~= 0 then
    error(ffi.string(lua.lua_tolstring(state, -1, nil)))
  end
  local image = kernel.GetModuleHandleA(name)
  assert(image ~= nil and (not first or first == image), "unexpected SDK image")
  first = image
  lua.lua_close(state)
  assert(kernel.GetModuleHandleA(name) == image, "SDK unloaded during lua_close")
end
print("Windows kept the SDK mapped across two Lua state lifetimes")
