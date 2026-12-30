//! Async values shared by plugin callbacks and Carly's coroutine driver.

use std::{
	rc::{Rc, Weak},
	time::{Duration, Instant},
};

use mlua::{
	AnyUserData, Function, Lua, MetaMethod, Table, UserData, UserDataFields, UserDataMethods, Value,
};

use crate::vm::{Ready, State};

/// An async operation's identity, usable by the VM owner or Lua callbacks.
pub struct Awaitable {
	/// The operation kind for diagnostics.
	pub kind: &'static str,
	/// The operation's VM-local id.
	pub id:   u64,
	state:    Weak<State>,
}

/// A pending operation and callbacks awaiting its result.
pub struct Pending {
	result:    Option<Result<Value, String>>,
	callbacks: Vec<(Function, u64)>,
	alive:     bool,
}

impl Awaitable {
	/// Creates an owner-completed awaitable in the VM containing `lua`.
	pub fn hold(lua: &Lua, kind: &'static str) -> mlua::Result<AnyUserData> {
		let state = state(lua)?;
		hold(lua, &state, kind)
	}

	/// Completes an awaitable in the VM containing `lua`.
	pub fn settle(lua: &Lua, id: u64, result: Result<Value, String>) {
		if let Ok(state) = state(lua) {
			settle(lua, &state, id, result);
		}
	}

	/// Runs `work` on a new thread named `thread`, for owner APIs that may
	/// block (a keychain prompt), and returns an awaitable of `kind` in the
	/// VM containing `lua`. It settles with the bytes as a Lua string, `nil`
	/// or the error once the owner collects the VM's ready work
	/// ([`crate::vm::Vm::ready`], after the VM's wake).
	///
	/// # Errors
	/// When the VM is gone or the thread cannot be started.
	pub fn off_thread(
		lua: &Lua,
		kind: &'static str,
		thread: &str,
		work: impl FnOnce() -> Result<Option<Vec<u8>>, String> + Send + 'static,
	) -> mlua::Result<AnyUserData> {
		run(lua, &state(lua)?, kind, super::thread(thread), work)
	}
}

/// Dispatches native work and delivers its bytes or error through the VM's
/// awaitables.
pub(super) fn run(
	lua: &Lua,
	state: &Rc<State>,
	kind: &'static str,
	start: impl FnOnce(super::Job) -> std::io::Result<()>,
	work: impl FnOnce() -> Result<Option<Vec<u8>>, String> + Send + 'static,
) -> mlua::Result<AnyUserData> {
	let value = hold(lua, state, kind)?;
	let id = value.borrow::<Awaitable>()?.id;
	super::off_thread(state, start, id, None, move |_| super::Outcome::Bytes(work()))?;
	Ok(value)
}

fn state(lua: &Lua) -> mlua::Result<Rc<State>> {
	lua.app_data_ref::<Weak<State>>()
		.and_then(|state| state.upgrade())
		.ok_or_else(|| mlua::Error::runtime(stencil_i18n::tr!("async_api.vm_gone")))
}

impl UserData for Awaitable {
	fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
		fields.add_field_method_get("kind", |_, a| Ok(a.kind));
		fields.add_field_method_get("id", |_, a| Ok(a.id));
	}

	fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
		methods
			.add_meta_method(MetaMethod::ToString, |_, a, ()| Ok(format!("<awaitable {}>", a.kind)));
		methods.add_method("next", |lua, a, callback: Function| {
			let state = a
				.state
				.upgrade()
				.ok_or_else(|| mlua::Error::runtime(stencil_i18n::tr!("async_api.vm_gone")))?;
			let mut awaits = state.awaits.borrow_mut();
			let pending = awaits
				.get_mut(&a.id)
				.ok_or_else(|| mlua::Error::runtime(stencil_i18n::tr!("async_api.already_taken")))?;
			if let Some(result) = pending.result.clone() {
				drop(awaits);
				queue(lua, &state, callback, state.callback_scope.get(), &result);
				state.wake.wake();
			} else {
				pending
					.callbacks
					.push((callback, state.callback_scope.get()));
			}
			Ok(())
		});
	}
}

impl Drop for Awaitable {
	fn drop(&mut self) {
		if let Some(state) = self.state.upgrade() {
			let mut awaits = state.awaits.borrow_mut();
			if let Some(pending) = awaits.get_mut(&self.id) {
				pending.alive = false;
				if pending.callbacks.is_empty() {
					awaits.remove(&self.id);
				}
			}
		}
	}
}

/// Allocates an awaitable and registers its pending result.
pub fn hold(lua: &Lua, state: &Rc<State>, kind: &'static str) -> mlua::Result<AnyUserData> {
	let id = state.id();
	let value = lua.create_userdata(Awaitable { kind, id, state: Rc::downgrade(state) })?;
	state.awaits.borrow_mut().insert(id, Pending {
		result:    None,
		callbacks: Vec::new(),
		alive:     true,
	});
	Ok(value)
}

fn queue(lua: &Lua, state: &State, func: Function, scope: u64, result: &Result<Value, String>) {
	let args = match result {
		Ok(value) => vec![value.clone(), Value::Nil],
		Err(error) => match lua.create_string(error) {
			Ok(error) => vec![Value::Nil, Value::String(error)],
			Err(error) => {
				tracing::warn!(%error, "cannot hand an await error to Lua");
				return;
			},
		},
	};
	state
		.await_ready
		.borrow_mut()
		.push((state.clock.now(), Ready { hook: "await", scope, func, args }));
}

/// Completes a pending operation once and queues registered callbacks.
pub fn settle(lua: &Lua, state: &State, id: u64, result: Result<Value, String>) {
	let callbacks = {
		let mut awaits = state.awaits.borrow_mut();
		let Some(pending) = awaits.get_mut(&id) else {
			return;
		};
		if pending.result.is_some() {
			return;
		}
		let callbacks = std::mem::take(&mut pending.callbacks);
		if pending.alive {
			pending.result = Some(result.clone());
		} else {
			awaits.remove(&id);
		}
		callbacks
	};
	// Lua allocation can collect other awaitables; never keep the registry
	// borrowed here.
	for (callback, scope) in callbacks {
		queue(lua, state, callback, scope, &result);
	}
	state.wake.wake();
}

/// Takes a settled operation's result, removing its record.
pub fn outcome(state: &State, id: u64) -> Option<Result<Value, String>> {
	let mut awaits = state.awaits.borrow_mut();
	awaits.get(&id)?.result.as_ref()?;
	awaits.remove(&id)?.result
}

/// Installs sleep awaitables, due on the VM's clock.
pub fn install(lua: &Lua, tern: &Table, state: &Rc<State>) -> mlua::Result<()> {
	let weak = Rc::downgrade(state);
	tern.set(
		"sleep",
		lua.create_function(move |lua, ms: f64| {
			if !ms.is_finite() || ms < 0.0 {
				return Err(mlua::Error::runtime(stencil_i18n::tr!("async_api.sleep_invalid")));
			}
			let duration = Duration::try_from_secs_f64(ms / 1000.0)
				.map_err(|_| mlua::Error::runtime(stencil_i18n::tr!("async_api.sleep_too_large")))?;
			let state = weak
				.upgrade()
				.ok_or_else(|| mlua::Error::runtime(stencil_i18n::tr!("async_api.vm_gone")))?;
			let due =
				state.clock.now().checked_add(duration).ok_or_else(|| {
					mlua::Error::runtime(stencil_i18n::tr!("async_api.sleep_too_large"))
				})?;
			let value = hold(lua, &state, "sleep")?;
			let id = value.borrow::<Awaitable>()?.id;
			state.sleeps.borrow_mut().push((id, due));
			Ok(value)
		})?,
	)
}

/// Settles sleeps whose deadlines passed by `now` (on the VM's clock).
pub fn wake_sleepers(lua: &Lua, state: &State, now: Instant) {
	state.sleeps.borrow_mut().retain(|(id, due)| {
		if *due > now {
			return true;
		}
		settle(lua, state, *id, Ok(Value::Nil));
		false
	});
}
