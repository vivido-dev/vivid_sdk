//! Contexts, bounded session leases, and resumable authentication.
//!
//! A lease hands a bounded piece of this producer's authority to another: a context, a profile
//! set, a resource contract, and a deadline. Its activation secret is the lease's whole capability,
//! so the worker receives an opaque credential.

use mlua::prelude::*;
use vivid_protocol::cbor::Value;
use vivid_protocol::context::ContextDefinition;
use vivid_protocol::lease::CleanupPolicy;
use vivid_protocol::resource::{RESOURCE_COUNT, ResourceContract};
use vivid_sdk::{RequestMetadata, SessionLeaseBuilder};

use crate::convert::{arg, check_keys, exact_u64, get, need, options};
use crate::error::{IoResultExt, invalid};
use crate::session::LuaSession;

fn contract_to_array(lua: &Lua, contract: &ResourceContract) -> LuaResult<Vec<LuaValue>> {
    // The CBOR map's keys are the resource indices, which is exactly the array order.
    let mut values = vec![0_u64; RESOURCE_COUNT];
    if let Value::Map(entries) = contract.to_value() {
        for (key, value) in entries {
            if let (Ok(index), Some(number)) = (usize::try_from(key), value.as_u64())
                && index < RESOURCE_COUNT
            {
                values[index] = number;
            }
        }
    }
    values.into_iter().map(|v| exact_u64(lua, v)).collect()
}

fn contract_from(config: &LuaTable, session: &LuaSession) -> LuaResult<ResourceContract> {
    match get::<Vec<u64>>(config, "contract")? {
        // Omitted, the session's own contract is inherited, which is what a worker wants.
        None => Ok(session.get()?.info().resource_contract.clone()),
        Some(values) => {
            let values: [u64; RESOURCE_COUNT] = values.try_into().map_err(|_| {
                invalid(format!(
                    "a contract must name all {RESOURCE_COUNT} resources"
                ))
            })?;
            Ok(ResourceContract::new(values))
        }
    }
}

pub fn add_session_methods<M: LuaUserDataMethods<LuaSession>>(methods: &mut M) {
    methods.add_method_mut("create_context", |lua, this, config: LuaValue| {
        let config = arg::<LuaTable>(config, "context definition")?;
        check_keys(
            &config,
            &[
                "context_id",
                "parent_context_id",
                "operation_classes",
                "label",
                "lifetime_us",
                "contract",
            ],
            "context definition",
        )?;
        let definition = ContextDefinition {
            context_id: need(&config, "context_id")?,
            parent_context_id: need(&config, "parent_context_id")?,
            operation_classes: need(&config, "operation_classes")?,
            label: get(&config, "label")?.unwrap_or_default(),
            lifetime_us: get(&config, "lifetime_us")?.unwrap_or(0),
            requested_contract: contract_from(&config, this)?,
        };
        let ready = this
            .get_mut()?
            .create_context(&definition, &RequestMetadata::default())
            .lua()?;
        let table = lua.create_table()?;
        table.set("context_id", exact_u64(lua, ready.context_id)?)?;
        table.set(
            "operation_classes",
            exact_u64(lua, ready.operation_classes)?,
        )?;
        table.set("contract", contract_to_array(lua, &ready.contract)?)?;
        table.set("lifetime_us", exact_u64(lua, ready.lifetime_us)?)?;
        table.set("revision", exact_u64(lua, ready.revision)?)?;
        Ok(table)
    });

    // The native credential owns the activation secret.
    methods.add_method_mut("create_session_lease", |lua, this, config: LuaValue| {
        let config = arg::<LuaTable>(config, "session lease")?;
        check_keys(
            &config,
            &[
                "context_id",
                "lease_id",
                "permitted_profiles",
                "activation_timeout_us",
                "disconnect_grace_us",
                "cleanup_policy",
                "contract",
            ],
            "session lease",
        )?;
        let mut profiles = need::<Vec<String>>(&config, "permitted_profiles")?;
        profiles.sort();
        profiles.dedup();
        let cleanup = CleanupPolicy::try_from(
            get::<u64>(&config, "cleanup_policy")?.unwrap_or(CleanupPolicy::Immediate as u64),
        )
        .map_err(|error| invalid(error.to_string()))?;
        let mut builder =
            SessionLeaseBuilder::new(need(&config, "context_id")?, need(&config, "lease_id")?)
                .permitted_profiles(profiles)
                .disconnect_grace_us(get(&config, "disconnect_grace_us")?.unwrap_or(0))
                .cleanup_policy(cleanup)
                .contract(contract_from(&config, this)?);
        if let Some(timeout) = get(&config, "activation_timeout_us")? {
            builder = builder.activation_timeout_us(timeout);
        }
        let (definition, secret) = builder.build().lua()?;
        let ready = this
            .get_mut()?
            .create_session_lease(&definition, &RequestMetadata::default())
            .lua()?;
        let table = lua.create_table()?;
        table.set("context_id", exact_u64(lua, ready.context_id)?)?;
        table.set("lease_id", exact_u64(lua, ready.lease_id)?)?;
        table.set("state", ready.state)?;
        table.set(
            "activation_timeout_us",
            exact_u64(lua, ready.activation_timeout_us)?,
        )?;
        table.set(
            "disconnect_grace_us",
            exact_u64(lua, ready.disconnect_grace_us)?,
        )?;
        table.set("cleanup_policy", ready.cleanup_policy)?;
        table.set("permitted_profiles", ready.permitted_profiles)?;
        table.set("contract", contract_to_array(lua, &ready.contract)?)?;
        table.set("revision", exact_u64(lua, ready.revision)?)?;
        let credential = vivid_sdk::LeaseConnection::activation(ready.context_id, secret).lua()?;
        table.set("activation", LuaLeaseConnection(credential))?;
        Ok(table)
    });

    methods.add_method(
        "revoke_session_lease",
        |_, this, (context_id, lease_id): (LuaValue, LuaValue)| {
            this.get()?
                .revoke_session_lease(
                    arg(context_id, "context_id")?,
                    arg(lease_id, "lease_id")?,
                    &RequestMetadata::default(),
                )
                .lua()
        },
    );
    methods.add_method("set_observation", |_, this, mask: LuaValue| {
        this.get()?.set_observation(arg(mask, "mask")?).lua()
    });
    methods.add_method("prepare_resume", |_, this, ()| {
        vivid_sdk::LeaseConnection::resume(this.get()?)
            .map(LuaLeaseConnection)
            .lua()
    });
}

struct LuaLeaseConnection(vivid_sdk::LeaseConnection);

impl LuaUserData for LuaLeaseConnection {
    fn add_fields<F: LuaUserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("context_id", |lua, this| {
            exact_u64(lua, this.0.identity().0)
        });
        fields.add_field_method_get("lease_id", |lua, this| exact_u64(lua, this.0.identity().1));
        fields.add_field_method_get("session_id", |lua, this| {
            this.0.identity().2.map(|v| exact_u64(lua, v)).transpose()
        });
        fields.add_field_method_get("resume_generation", |lua, this| {
            this.0.identity().3.map(|v| exact_u64(lua, v)).transpose()
        });
    }

    fn add_methods<M: LuaUserDataMethods<Self>>(methods: &mut M) {
        methods.add_method_mut(
            "prepare",
            |lua, this, (config, timeout): (LuaValue, Option<LuaValue>)| {
                let config =
                    crate::session::producer_config(&options(lua, config, "connect options")?)?;
                let timeout = timeout
                    .map(|v| arg(v, "timeout_ms"))
                    .transpose()?
                    .unwrap_or(30_000_u64);
                this.0
                    .prepare(config, std::time::Duration::from_millis(timeout))
                    .lua()
            },
        );
        methods.add_method_mut("connect", |_, this, ()| {
            this.0.connect().map(LuaSession::new).lua()
        });
    }
}
