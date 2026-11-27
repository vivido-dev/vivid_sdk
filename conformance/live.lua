local sdk = require("vivid_sdk")
local lease_id="9007199254740993"
local profiles={sdk.PROFILE_CORE,sdk.PROFILE_LIVE_MEDIA,sdk.PROFILE_TERMINAL_SURFACE}
table.sort(profiles)
local required={sdk.PROFILE_CORE,sdk.PROFILE_LIVE_MEDIA,sdk.PROFILE_TERMINAL_SURFACE,sdk.PROFILE_FILE_DROP,sdk.PROFILE_FILE_DROP_WITHDRAW}
table.sort(required)
local root=sdk.connect({required_profiles=required})
local context=root:info().root_context_id
local options={required_profiles=profiles,optional_profiles={}}
local grant=root:create_session_lease({context_id=context,lease_id=lease_id,permitted_profiles=profiles,cleanup_policy=sdk.CLEANUP_SUSPEND_ON_UNCLEAN_LOSS,disconnect_grace_us=12000000})
grant.activation:prepare(options)
local original=grant.activation:connect()
local surface=original:create_surface({logical_width=2,logical_height=2})
local track=original:create_track(surface,{kind="raster",width=2,height=2})
local before=original:info()
local ticket=original:prepare_resume()
local retired=original:prepare_resume()
assert(ticket.session_id==before.session_id and tostring(ticket.lease_id)==lease_id)
ticket:prepare(options)
retired:prepare(options)
original:disconnect()
local resumed
for _=1,100 do
  local connected,value=pcall(ticket.connect,ticket)
  if connected then resumed=value; break end
  os.execute("sleep 0.02")
end
assert(resumed,"resume deadline")
local after=resumed:info()
assert(after.session_id==before.session_id)
assert(resumed:info().resume_generation==before.resume_generation+1)
resumed:adopt_surface(surface)
resumed:adopt_track(track)
assert(resumed:query_track(track).track_id==track.id)
resumed:query_session()
resumed:disconnect()
local stale=not pcall(retired.connect,retired)
root:revoke_session_lease(context,lease_id)

local binding=root:set_file_drop_binding({producer_epoch=1,context_id=context,surface_id=0,surface_generation=0,
  destination=sdk.DESTINATION_SHELL_CWD,maximum_file_bytes=65536,maximum_record_body=4096})
assert(io.open(os.getenv("VIVID_CONFORMANCE_READY"),"w")):close()
local deadline=os.time()+8
local offer
repeat
  offer=root:wait_event(0.5)
until (offer and offer.kind=="file_drop_offered") or os.time()>=deadline
assert(offer and offer.kind=="file_drop_offered","file offer timed out")
local accepted=root:accept_file_drop({drop=offer.binding,transfer_id=17,transfer_generation=1,
  maximum_record_body=4096,initial_maximum_body_bytes=4096,initial_maximum_records=1})
root:withdraw_file_drop_binding({producer_epoch=2,context_id=context,surface_id=0,surface_generation=0})
local after_withdraw=root:query_file_drop(offer.binding.drop_id).state
local request = {transfer_id=17,transfer_generation=1,declared_length=offer.declared_length,
  maximum_record_body=4096,maximum_body_bytes=4096,maximum_records=1}
for key,value in pairs(offer.binding) do request[key]=value end
local transfer=root:open_incoming_file_transfer(request)
transfer:set_read_deadline(4)
local first=transfer:read_event()
assert(first.kind=="data" and first.bytes==string.rep("x",#first.bytes))
transfer:close()
root:cancel_file_drop(offer.binding,1)
local status=root:query_file_drop(offer.binding.drop_id)
root:close()
print(string.format([[{"lease":{"id":"%s","sameSession":%s,"generations":[%d,%d],"staleRejected":%s},]]
  .. [["fileDrop":{"afterWithdraw":%d,"received":%d,"offset":%d,"binding":%d,"transfer":%d,"state":%d,"committedOffset":%d}}]],
  tostring(grant.lease_id), tostring(before.session_id==after.session_id), before.resume_generation, after.resume_generation,
  tostring(stale),after_withdraw,#first.bytes,first.offset,binding.state,accepted.transfer_id,status.state,status.committed_offset))
